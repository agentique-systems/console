//! The tags on every resource of the build farm: `Project=console`,
//! `Owner=console-orchestrator`, `Purpose=<wp-id|cache|ami|builder>`, and `ExpiresAt=<UTC>`.
//!
//! Resources that live until they are deliberately removed (the bucket, the IAM role, the
//! security group, the log group, the current image) carry `ExpiresAt=never`. Destructive
//! actions in this module's callers act only on resources that carry [`PROJECT`].

use serde_json::{Value, json};

use super::clock;

/// The `Project` tag value; also the cost allocation tag of the build-farm budget.
pub const PROJECT: &str = "console";

/// The `Owner` tag value.
pub const OWNER: &str = "console-orchestrator";

/// The tag that names a builder's OS ([`super::Os::name`]).
pub const OS_KEY: &str = "ConsoleOs";

/// The tag that records a builder's memory in GiB (a reused builder must meet a run's floor).
pub const MEMORY_KEY: &str = "ConsoleMemGiB";

/// The tag that says which runs may use a builder after the one it was launched for: `serial`,
/// a warm Windows builder any later Windows run may take, one run at a time; `desktop`, a
/// Windows desktop builder (its standard user is logged on to the console session) that only
/// `remote run --desktop` runs take, one at a time; `no`, a builder that serves one run (Linux
/// builders, image bakes, `--as-system` runs). Older versions of this tool shared builders
/// tagged `yes` between two runs at once; this version never takes one of those, and those
/// versions never take a `serial` or `desktop` builder.
pub const REUSE_KEY: &str = "ConsoleReuse";

/// The tag that names what a builder needs beyond its OS (`prices::Hardware`: `standard`,
/// `nested`, `metal`, `gpu`); a run takes a warm builder only of its own hardware.
pub const HARDWARE_KEY: &str = "ConsoleHardware";

/// An ordered list of tags.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tags(Vec<(String, String)>);

impl Tags {
    /// The four required tags. `expires_at` is `None` for resources without an end of life.
    pub fn new(purpose: &str, expires_at: Option<u64>) -> Tags {
        let expires = expires_at.map_or_else(|| "never".to_string(), clock::format_utc);
        Tags(vec![
            ("Project".into(), PROJECT.into()),
            ("Owner".into(), OWNER.into()),
            ("Purpose".into(), purpose.into()),
            ("ExpiresAt".into(), expires),
        ])
    }

    /// Adds one more tag.
    pub fn with(mut self, key: &str, value: &str) -> Tags {
        self.0.push((key.into(), value.into()));
        self
    }

    /// The pairs, in order.
    pub fn pairs(&self) -> &[(String, String)] {
        &self.0
    }

    /// `[{"Key": .., "Value": ..}]` (EC2, IAM, S3 tag sets).
    pub fn list(&self) -> Value {
        Value::Array(self.0.iter().map(|(k, v)| json!({"Key": k, "Value": v})).collect())
    }

    /// `{"key": "value"}` (CloudWatch Logs).
    pub fn map(&self) -> Value {
        Value::Object(self.0.iter().map(|(k, v)| (k.clone(), Value::from(v.clone()))).collect())
    }

    /// EC2 `TagSpecifications` that apply these tags to each resource type at creation.
    pub fn specifications(&self, resource_types: &[&str]) -> Value {
        let list = self.list();
        Value::Array(
            resource_types
                .iter()
                .map(|t| json!({"ResourceType": t, "Tags": list.clone()}))
                .collect(),
        )
    }
}

/// True when an EC2-style resource description carries `Project=console`.
pub fn is_project(resource: &Value) -> bool {
    super::aws::tag(resource, "Project") == Some(PROJECT)
}

/// A `Purpose` value given on the command line: letters, digits, and `-`, at most 32
/// characters (work-package IDs such as `M1-02`).
pub fn valid_purpose(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 32
        && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_resource_gets_the_four_required_tags() {
        let tags = Tags::new("builder", Some(1_794_769_445)).with(OS_KEY, "windows");
        assert_eq!(
            tags.list(),
            json!([
                {"Key": "Project", "Value": "console"},
                {"Key": "Owner", "Value": "console-orchestrator"},
                {"Key": "Purpose", "Value": "builder"},
                {"Key": "ExpiresAt", "Value": "2026-11-15T19:04:05Z"},
                {"Key": "ConsoleOs", "Value": "windows"},
            ])
        );
        assert_eq!(Tags::new("cache", None).map()["ExpiresAt"], "never");
    }

    #[test]
    fn tag_specifications_cover_each_resource_type() {
        let specs = Tags::new("ami", None).specifications(&["instance", "volume"]);
        assert_eq!(specs[0]["ResourceType"], "instance");
        assert_eq!(specs[1]["ResourceType"], "volume");
        assert_eq!(specs[1]["Tags"][0], json!({"Key": "Project", "Value": "console"}));
    }

    #[test]
    fn project_resources_are_recognised_only_by_the_project_tag() {
        assert!(is_project(&json!({"Tags": [{"Key": "Project", "Value": "console"}]})));
        assert!(!is_project(&json!({"Tags": [{"Key": "Project", "Value": "other"}]})));
        assert!(!is_project(&json!({"Tags": [{"Key": "Owner", "Value": "console"}]})));
        assert!(!is_project(&json!({})));
    }

    #[test]
    fn purposes_from_the_command_line_are_short_and_plain() {
        assert!(valid_purpose("M1-02"));
        assert!(!valid_purpose(""));
        assert!(!valid_purpose("a b"));
        assert!(!valid_purpose("x=y"));
        assert!(!valid_purpose(&"a".repeat(33)));
    }
}
