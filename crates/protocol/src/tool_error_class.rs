//! StandardTrajectory 2.1 tool failure vocabulary shared with Agent-Eval.
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const TIMEOUT: &str = "env.timeout";
pub const NETWORK: &str = "env.network";
pub const MISSING_DEPENDENCY: &str = "env.missing_dependency";
pub const SANDBOX_DENIED: &str = "env.sandbox_denied";
pub const INVALID_ARGS: &str = "usage.invalid_args";
pub const PATH_NOT_FOUND: &str = "usage.path_not_found";
pub const POLICY_BLOCK: &str = "guard.policy_block";
pub const HOOK_VETO: &str = "guard.hook_veto";
pub const UNKNOWN: &str = "unknown";

pub const ALL: [&str; 9] = [
    TIMEOUT,
    NETWORK,
    MISSING_DEPENDENCY,
    SANDBOX_DENIED,
    INVALID_ARGS,
    PATH_NOT_FOUND,
    POLICY_BLOCK,
    HOOK_VETO,
    UNKNOWN,
];

fn validate(value: &Option<String>) -> Result<(), &'static str> {
    if value.as_deref().is_some_and(|s| !ALL.contains(&s)) {
        return Err("invalid tool error_class");
    }
    Ok(())
}

pub(crate) fn serialize<S: Serializer>(
    value: &Option<String>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    validate(value).map_err(serde::ser::Error::custom)?;
    value.serialize(serializer)
}

pub(crate) fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Option<String>, D::Error> {
    let value = Option::<String>::deserialize(de)?;
    validate(&value).map_err(serde::de::Error::custom)?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{KernelProtection, ToolResult};
    use serde_json::json;

    #[test]
    fn legacy_results_and_counters_round_trip_without_a_class() {
        for error in [None, Some("legacy failure")] {
            let old = json!({"call_id":"id","output":"","error":error,"metadata":{}});
            let result: ToolResult = serde_json::from_value(old.clone()).expect("2.0 result");
            assert_eq!(result.error_class, None);
            assert_eq!(json!(result), old);
        }
        let protection: KernelProtection =
            serde_json::from_value(json!({"policy_blocked_commands":2})).expect("2.0 counters");
        assert!(protection.tool_error_classes.is_empty());
        assert_eq!(json!(protection)["tool_error_classes"], json!({}));
    }

    #[test]
    fn only_the_nine_standard_classes_cross_the_wire() {
        let mut result = ToolResult {
            call_id: "id".into(),
            output: String::new(),
            error: Some("failed".into()),
            error_class: None,
            metadata: Default::default(),
        };
        for class in ALL {
            result.error_class = Some(class.into());
            let value = json!(result);
            assert_eq!(value["error_class"], class);
            assert_eq!(
                serde_json::from_value::<ToolResult>(value).expect("2.1 result"),
                result
            );
        }
        let mut invalid = json!(result);
        invalid["error_class"] = json!("env.other");
        assert!(serde_json::from_value::<ToolResult>(invalid).is_err());
        result.error_class = Some("env.other".into());
        assert!(serde_json::to_value(result).is_err());
    }
}
