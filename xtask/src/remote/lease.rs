//! Leases: which runs use a builder, and in which working-directory slot.
//!
//! A builder with `n` slots has the objects `leases/<instance-id>/<slot>` in the project bucket.
//! A run owns slot `k` while it holds that object, and works in the directory of slot `k`, so
//! two runs on one builder never share a working directory. Every write is conditional:
//!
//! - **acquire:** create the object only if it does not exist (`If-None-Match: *`); if it exists
//!   and its expiry has passed, replace it only if it is still the expired version
//!   (`If-Match: <etag>`). Of two runs racing for a slot, exactly one write succeeds.
//! - **release:** delete the object only if it is still this run's version (`If-Match`).
//!
//! A lease expires [`TTL_MARGIN_SECS`] after the run's command timeout, so a run whose client
//! died frees its slot by itself. A builder with no unexpired lease is idle; `sweep` terminates
//! idle builders.

use std::ffi::OsStr;

use serde_json::{Value, json};

use super::aws::{ArgFile, Aws, ErrorKind};

/// A lease outlives the command timeout by this much (delivery, result upload, clock skew).
pub const TTL_MARGIN_SECS: u64 = 15 * 60;

/// Conditional object storage, as S3 offers it.
pub trait Store {
    /// Creates `key` if it does not exist: `Some(etag)` on success, `None` if it exists.
    fn create(&self, key: &str, body: &str) -> anyhow::Result<Option<String>>;
    /// Reads `key`: `Some((etag, body))`, or `None` if it does not exist.
    fn get(&self, key: &str) -> anyhow::Result<Option<(String, String)>>;
    /// Replaces `key` if its current version is `etag`: `Some(new etag)`, else `None`.
    fn replace(&self, key: &str, etag: &str, body: &str) -> anyhow::Result<Option<String>>;
    /// Deletes `key` if its current version is `etag`; false if it was not.
    fn delete(&self, key: &str, etag: &str) -> anyhow::Result<bool>;
    /// Keys under `prefix`.
    fn list(&self, prefix: &str) -> anyhow::Result<Vec<String>>;
}

/// A held lease.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lease {
    /// The object key.
    pub key: String,
    /// The version this run wrote.
    pub etag: String,
    /// The working-directory slot.
    pub slot: u32,
}

fn prefix(instance: &str) -> String {
    format!("leases/{instance}/")
}

/// The lease body: the run and the expiry (seconds since the epoch).
pub fn body(run: &str, expires_at: u64) -> String {
    json!({"run": run, "expires_at": expires_at}).to_string()
}

/// The run and expiry in a lease body; `None` when the body is not a lease (treated as
/// expired, so a damaged object cannot block a builder forever).
pub fn parse_body(text: &str) -> Option<(String, u64)> {
    let value: Value = serde_json::from_str(text).ok()?;
    Some((value.get("run")?.as_str()?.to_string(), value.get("expires_at")?.as_u64()?))
}

/// Takes a free (or expired) slot of `instance` for `run` until `now + ttl`.
pub fn acquire(
    store: &dyn Store,
    instance: &str,
    slots: u32,
    run: &str,
    now: u64,
    ttl: u64,
) -> anyhow::Result<Option<Lease>> {
    let text = body(run, now + ttl);
    for slot in 0..slots {
        let key = format!("{}{slot}", prefix(instance));
        if let Some(etag) = store.create(&key, &text)? {
            return Ok(Some(Lease { key, etag, slot }));
        }
        let Some((etag, current)) = store.get(&key)? else {
            continue;
        };
        let expired = parse_body(&current).is_none_or(|(_, expires_at)| expires_at <= now);
        if expired && let Some(etag) = store.replace(&key, &etag, &text)? {
            return Ok(Some(Lease { key, etag, slot }));
        }
    }
    Ok(None)
}

/// Gives a lease back. False when it had expired and another run took the slot over.
pub fn release(store: &dyn Store, lease: &Lease) -> anyhow::Result<bool> {
    store.delete(&lease.key, &lease.etag)
}

/// The runs holding an unexpired lease on `instance`.
pub fn holders(store: &dyn Store, instance: &str, now: u64) -> anyhow::Result<Vec<String>> {
    let mut runs = Vec::new();
    for key in store.list(&prefix(instance))? {
        if let Some((_, text)) = store.get(&key)?
            && let Some((run, expires_at)) = parse_body(&text)
            && expires_at > now
        {
            runs.push(run);
        }
    }
    Ok(runs)
}

/// [`Store`] on the project bucket through the AWS CLI.
pub struct S3Store<'a> {
    aws: &'a Aws,
    bucket: String,
}

impl<'a> S3Store<'a> {
    /// The store on `bucket`.
    pub fn new(aws: &'a Aws, bucket: String) -> S3Store<'a> {
        S3Store { aws, bucket }
    }

    fn put(&self, key: &str, body: &str, condition: [&str; 2]) -> anyhow::Result<Option<String>> {
        let file = ArgFile::new(body)?;
        let args: [&OsStr; 12] = [
            OsStr::new("s3api"),
            OsStr::new("put-object"),
            OsStr::new("--bucket"),
            OsStr::new(&self.bucket),
            OsStr::new("--key"),
            OsStr::new(key),
            OsStr::new("--body"),
            file.path().as_os_str(),
            OsStr::new("--content-type"),
            OsStr::new("application/json"),
            OsStr::new(condition[0]),
            OsStr::new(condition[1]),
        ];
        let result = self.aws.json(args);
        match result {
            Ok(value) => Ok(value.get("ETag").and_then(Value::as_str).map(str::to_string)),
            Err(error) if error.kind == ErrorKind::PreconditionFailed => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}

impl Store for S3Store<'_> {
    fn create(&self, key: &str, body: &str) -> anyhow::Result<Option<String>> {
        self.put(key, body, ["--if-none-match", "*"])
    }

    fn get(&self, key: &str) -> anyhow::Result<Option<(String, String)>> {
        let out = tempfile::NamedTempFile::new()?.into_temp_path();
        let args: [&OsStr; 7] = [
            OsStr::new("s3api"),
            OsStr::new("get-object"),
            OsStr::new("--bucket"),
            OsStr::new(&self.bucket),
            OsStr::new("--key"),
            OsStr::new(key),
            out.as_os_str(),
        ];
        let result = self.aws.json(args);
        match result {
            Ok(value) => {
                let etag = value.get("ETag").and_then(Value::as_str).unwrap_or("").to_string();
                Ok(Some((etag, std::fs::read_to_string(&out)?)))
            }
            Err(error) if error.kind == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn replace(&self, key: &str, etag: &str, body: &str) -> anyhow::Result<Option<String>> {
        self.put(key, body, ["--if-match", etag])
    }

    fn delete(&self, key: &str, etag: &str) -> anyhow::Result<bool> {
        let result = self.aws.json([
            "s3api",
            "delete-object",
            "--bucket",
            &self.bucket,
            "--key",
            key,
            "--if-match",
            etag,
        ]);
        match result {
            Ok(_) => Ok(true),
            Err(error)
                if matches!(error.kind, ErrorKind::PreconditionFailed | ErrorKind::NotFound) =>
            {
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }

    fn list(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
        let value = self.aws.json([
            "s3api",
            "list-objects-v2",
            "--bucket",
            &self.bucket,
            "--prefix",
            prefix,
        ])?;
        Ok(super::aws::array_at(&value, "/Contents")
            .iter()
            .filter_map(|o| o.get("Key").and_then(Value::as_str).map(str::to_string))
            .collect())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    use super::*;

    /// In-memory [`Store`] with S3's conditional semantics; ETags are a version counter.
    #[derive(Default)]
    pub(crate) struct Fake {
        objects: RefCell<BTreeMap<String, (String, String)>>,
        version: RefCell<u64>,
    }

    impl Fake {
        fn next_etag(&self) -> String {
            let mut version = self.version.borrow_mut();
            *version += 1;
            format!("\"v{version}\"")
        }
    }

    impl Store for Fake {
        fn create(&self, key: &str, body: &str) -> anyhow::Result<Option<String>> {
            if self.objects.borrow().contains_key(key) {
                return Ok(None);
            }
            let etag = self.next_etag();
            self.objects.borrow_mut().insert(key.into(), (etag.clone(), body.into()));
            Ok(Some(etag))
        }
        fn get(&self, key: &str) -> anyhow::Result<Option<(String, String)>> {
            Ok(self.objects.borrow().get(key).cloned())
        }
        fn replace(&self, key: &str, etag: &str, body: &str) -> anyhow::Result<Option<String>> {
            let current = self.objects.borrow().get(key).map(|(e, _)| e.clone());
            if current.as_deref() != Some(etag) {
                return Ok(None);
            }
            let new = self.next_etag();
            self.objects.borrow_mut().insert(key.into(), (new.clone(), body.into()));
            Ok(Some(new))
        }
        fn delete(&self, key: &str, etag: &str) -> anyhow::Result<bool> {
            let current = self.objects.borrow().get(key).map(|(e, _)| e.clone());
            if current.as_deref() != Some(etag) {
                return Ok(false);
            }
            self.objects.borrow_mut().remove(key);
            Ok(true)
        }
        fn list(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
            Ok(self.objects.borrow().keys().filter(|k| k.starts_with(prefix)).cloned().collect())
        }
    }

    #[test]
    fn runs_get_distinct_slots_until_the_builder_is_full() {
        let store = Fake::default();
        let a = acquire(&store, "i-1", 2, "run-a", 100, 60).unwrap().unwrap();
        let b = acquire(&store, "i-1", 2, "run-b", 100, 60).unwrap().unwrap();
        assert_eq!((a.slot, b.slot), (0, 1));
        assert_eq!(a.key, "leases/i-1/0");
        assert_eq!(acquire(&store, "i-1", 2, "run-c", 100, 60).unwrap(), None);
        assert_eq!(holders(&store, "i-1", 100).unwrap(), vec!["run-a", "run-b"]);
        assert!(acquire(&store, "i-2", 2, "run-c", 100, 60).unwrap().is_some());
    }

    #[test]
    fn a_released_slot_is_free_again() {
        let store = Fake::default();
        let a = acquire(&store, "i-1", 1, "run-a", 100, 60).unwrap().unwrap();
        assert!(release(&store, &a).unwrap());
        assert!(holders(&store, "i-1", 100).unwrap().is_empty());
        let b = acquire(&store, "i-1", 1, "run-b", 100, 60).unwrap().unwrap();
        assert_eq!(b.slot, 0);
    }

    #[test]
    fn an_expired_lease_is_taken_over_and_its_old_holder_cannot_release_it() {
        let store = Fake::default();
        let old = acquire(&store, "i-1", 1, "run-a", 100, 60).unwrap().unwrap();
        assert_eq!(acquire(&store, "i-1", 1, "run-b", 159, 60).unwrap(), None, "not yet expired");
        let new = acquire(&store, "i-1", 1, "run-b", 160, 60).unwrap().unwrap();
        assert_eq!(new.slot, 0);
        assert!(!release(&store, &old).unwrap(), "the old holder must not free the new lease");
        assert_eq!(holders(&store, "i-1", 160).unwrap(), vec!["run-b"]);
        assert!(release(&store, &new).unwrap());
    }

    #[test]
    fn a_damaged_lease_counts_as_expired() {
        let store = Fake::default();
        store.create("leases/i-1/0", "not json").unwrap();
        assert!(holders(&store, "i-1", 0).unwrap().is_empty());
        let lease = acquire(&store, "i-1", 1, "run-a", 0, 60).unwrap().unwrap();
        assert_eq!(lease.slot, 0);
    }

    #[test]
    fn a_racing_writer_between_read_and_replace_wins_and_we_move_on() {
        /// A store where another run replaces the expired lease right after we read it.
        struct Racing(Fake);
        impl Store for Racing {
            fn create(&self, k: &str, b: &str) -> anyhow::Result<Option<String>> {
                self.0.create(k, b)
            }
            fn get(&self, k: &str) -> anyhow::Result<Option<(String, String)>> {
                let seen = self.0.get(k)?;
                if let Some((etag, _)) = &seen {
                    self.0.replace(k, etag, &body("rival", 10_000))?;
                }
                Ok(seen)
            }
            fn replace(&self, k: &str, e: &str, b: &str) -> anyhow::Result<Option<String>> {
                self.0.replace(k, e, b)
            }
            fn delete(&self, k: &str, e: &str) -> anyhow::Result<bool> {
                self.0.delete(k, e)
            }
            fn list(&self, p: &str) -> anyhow::Result<Vec<String>> {
                self.0.list(p)
            }
        }
        let store = Racing(Fake::default());
        store.0.create("leases/i-1/0", &body("stale", 1)).unwrap();
        assert_eq!(acquire(&store, "i-1", 1, "run-a", 100, 60).unwrap(), None);
        assert_eq!(holders(&store.0, "i-1", 100).unwrap(), vec!["rival"]);
    }
}
