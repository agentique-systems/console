//! The cost guardrail: before any instance is launched, the month-to-date actual spend of the
//! build-farm budget is read (AWS Budgets, not Cost Explorer, which charges per request), and
//! at [`REFUSE_AT`] of the limit or more the launch is refused. There is no override flag.
//!
//! A reading is cached in `.console-dev/remote-budget.json` of the main checkout for at most
//! [`CACHE_SECS`]. When the budget cannot be read, nothing is launched.

use std::path::Path;

use anyhow::{Context as _, bail};
use serde_json::{Value, json};

use super::{Ctx, aws, clock};

/// Launches are refused at this fraction of the budget limit.
pub const REFUSE_AT: f64 = 0.80;

/// A reading is reused for at most this long.
pub const CACHE_SECS: u64 = 3600;

/// One reading of the budget.
#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    /// Budget name.
    pub budget: String,
    /// Account the budget belongs to.
    pub account: String,
    /// When it was read.
    pub read_at: u64,
    /// Month-to-date actual spend.
    pub actual: f64,
    /// Monthly limit.
    pub limit: f64,
    /// Currency.
    pub unit: String,
}

impl Reading {
    /// Spend as a fraction of the limit (infinite when the limit is not positive).
    pub fn fraction(&self) -> f64 {
        if self.limit > 0.0 { self.actual / self.limit } else { f64::INFINITY }
    }

    fn to_json(&self) -> Value {
        json!({
            "budget": self.budget, "account": self.account, "read_at": self.read_at,
            "actual": self.actual, "limit": self.limit, "unit": self.unit,
        })
    }

    fn from_json(value: &Value) -> Option<Reading> {
        Some(Reading {
            budget: value.get("budget")?.as_str()?.to_string(),
            account: value.get("account")?.as_str()?.to_string(),
            read_at: value.get("read_at")?.as_u64()?,
            actual: value.get("actual")?.as_f64()?,
            limit: value.get("limit")?.as_f64()?,
            unit: value.get("unit")?.as_str()?.to_string(),
        })
    }
}

/// `Ok` when a launch is allowed, else the reason it is refused.
pub fn decide(reading: &Reading) -> Result<(), String> {
    if reading.fraction() >= REFUSE_AT {
        return Err(format!(
            "budget `{}` is at {:.1} % ({:.2} of {:.2} {}); launches are refused from {:.0} %. \
             Run `cargo xtask remote sweep` and ask the lead.",
            reading.budget,
            reading.fraction() * 100.0,
            reading.actual,
            reading.limit,
            reading.unit,
            REFUSE_AT * 100.0
        ));
    }
    Ok(())
}

/// True when `cached` may stand in for a fresh reading of `budget` in `account` at `now`.
pub fn usable(cached: &Reading, account: &str, budget: &str, now: u64) -> bool {
    cached.account == account
        && cached.budget == budget
        && cached.read_at <= now
        && now - cached.read_at < CACHE_SECS
}

/// Parses `budgets describe-budget` output.
pub fn parse(value: &Value, account: &str, now: u64) -> Option<Reading> {
    let budget = value.get("Budget")?;
    let amount = |pointer: &str| -> Option<f64> { aws::str_at(budget, pointer)?.parse().ok() };
    Some(Reading {
        budget: aws::str_at(budget, "/BudgetName")?.to_string(),
        account: account.to_string(),
        read_at: now,
        actual: amount("/CalculatedSpend/ActualSpend/Amount").unwrap_or(0.0),
        limit: amount("/BudgetLimit/Amount")?,
        unit: aws::str_at(budget, "/BudgetLimit/Unit").unwrap_or("USD").to_string(),
    })
}

/// Reads the budget, from the cache when `allow_cache` and the cached reading is usable.
pub fn read(ctx: &Ctx, allow_cache: bool) -> anyhow::Result<Reading> {
    let cache = ctx.dev_dir.join("remote-budget.json");
    let now = clock::now();
    if allow_cache
        && let Some(cached) = load(&cache)
        && usable(&cached, &ctx.account, &ctx.budget, now)
    {
        return Ok(cached);
    }
    let value = ctx.aws.json([
        "budgets",
        "describe-budget",
        "--account-id",
        &ctx.account,
        "--budget-name",
        &ctx.budget,
    ])?;
    let reading = parse(&value, &ctx.account, now)
        .with_context(|| format!("budget `{}` has no limit", ctx.budget))?;
    if let Err(error) = std::fs::create_dir_all(&ctx.dev_dir)
        .and_then(|()| std::fs::write(&cache, reading.to_json().to_string()))
    {
        eprintln!("warning: cannot cache the budget reading in {}: {error}", cache.display());
    }
    Ok(reading)
}

fn load(path: &Path) -> Option<Reading> {
    let text = std::fs::read_to_string(path).ok()?;
    Reading::from_json(&serde_json::from_str(&text).ok()?)
}

/// The launch guard: errors when the budget cannot be read or is at the threshold.
pub fn guard(ctx: &Ctx) -> anyhow::Result<()> {
    let reading = read(ctx, true).with_context(|| {
        format!("cannot read budget `{}`; refusing to launch an instance", ctx.budget)
    })?;
    if let Err(reason) = decide(&reading) {
        bail!("{reason}");
    }
    Ok(())
}

/// Runs `cargo xtask remote cost` (always a fresh reading).
pub fn cost_command(ctx: &Ctx) -> anyhow::Result<()> {
    let reading = read(ctx, false)?;
    println!(
        "{}: {:.2} of {:.2} {} month to date ({:.1} %); launches are refused from {:.0} %",
        reading.budget,
        reading.actual,
        reading.limit,
        reading.unit,
        reading.fraction() * 100.0,
        REFUSE_AT * 100.0
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(actual: f64, limit: f64) -> Reading {
        Reading {
            budget: "b".into(),
            account: "a".into(),
            read_at: 1000,
            actual,
            limit,
            unit: "USD".into(),
        }
    }

    #[test]
    fn launches_are_refused_from_eighty_percent() {
        assert!(decide(&reading(0.0, 150.0)).is_ok());
        assert!(decide(&reading(119.99, 150.0)).is_ok());
        assert!(decide(&reading(120.0, 150.0)).is_err());
        assert!(decide(&reading(200.0, 150.0)).is_err());
        assert!(decide(&reading(0.0, 0.0)).is_err(), "no limit means no launch");
    }

    #[test]
    fn a_cached_reading_is_used_for_less_than_an_hour_and_only_for_its_budget() {
        let cached = reading(1.0, 150.0);
        assert!(usable(&cached, "a", "b", 1000));
        assert!(usable(&cached, "a", "b", 1000 + CACHE_SECS - 1));
        assert!(!usable(&cached, "a", "b", 1000 + CACHE_SECS));
        assert!(!usable(&cached, "other", "b", 1000));
        assert!(!usable(&cached, "a", "other", 1000));
        assert!(!usable(&cached, "a", "b", 999), "a reading from the future is not trusted");
    }

    #[test]
    fn readings_round_trip_through_the_cache_format() {
        let r = reading(12.5, 150.0);
        assert_eq!(Reading::from_json(&r.to_json()), Some(r));
    }

    #[test]
    fn describe_budget_output_is_parsed() {
        let value = json!({"Budget": {
            "BudgetName": "console-build-farm",
            "BudgetLimit": {"Amount": "150.0", "Unit": "USD"},
            "CalculatedSpend": {"ActualSpend": {"Amount": "3.21", "Unit": "USD"}}
        }});
        let r = parse(&value, "acct", 7).unwrap();
        assert_eq!((r.actual, r.limit, r.read_at), (3.21, 150.0, 7));
        let no_spend = json!({"Budget": {"BudgetName": "x", "BudgetLimit": {"Amount": "5"}}});
        assert_eq!(parse(&no_spend, "acct", 7).unwrap().actual, 0.0);
        assert!(parse(&json!({}), "acct", 7).is_none());
    }
}
