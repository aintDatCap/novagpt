//! Stable MCP tool response and error envelopes.
use novagpt_core::{NovaError, NovaResult};
use rmcp::model::{CallToolResult, ContentBlock};
use serde::Serialize;

pub(super) fn agent_reply<T: Serialize>(result: novagpt_agents::AgentResult<T>) -> CallToolResult {
    use novagpt_agents::AgentError::*;
    match result {
        Ok(value) => tool_reply(Ok(value)),
        Err(error) => {
            let code = match &error {
                Disabled => "agent_disabled",
                NotFound => "agent_not_found",
                HistoryUnavailable => "agent_history_unavailable",
                ShuttingDown => "agent_shutting_down",
                Capacity => "agent_capacity",
                RecordCapacity => "agent_record_capacity",
                Busy => "agent_busy",
                Cancelled => "agent_cancelled",
                NotWaiting => "agent_not_waiting",
                Invalid | ConnectorMissing => "agent_invalid",
                CompletionDenied => "agent_completion_denied",
                ActivityDenied => "agent_activity_denied",
                PatchDenied => "agent_patch_denied",
                PatchRejected => "agent_patch_rejected",
                CreateRejected => "agent_create_rejected",
                Manual(_) => "agent_manual_action",
                Backend => "agent_backend_unavailable",
                VmUnavailable | VmLeaseEnded => "agent_vm_unavailable",
            };
            error_reply(format!("Invalid input: {error}"), code)
        }
    }
}

fn error_reply(message: String, code: &'static str) -> CallToolResult {
    let mut response = CallToolResult::error(vec![ContentBlock::text(message.clone())]);
    response.structured_content = Some(serde_json::json!({"error": message, "error_code": code}));
    response
}

pub(super) fn external_reply<T: Serialize, E: std::fmt::Display>(
    result: Result<T, E>,
) -> CallToolResult {
    match result {
        Ok(value) => tool_reply(Ok(value)),
        Err(error) => error_reply(format!("Invalid input: {error}"), "external_failure"),
    }
}

pub(super) fn tool_reply<T: Serialize>(result: NovaResult<T>) -> CallToolResult {
    match result {
        Ok(value) => {
            let Ok(value) = serde_json::to_value(value) else {
                return error_reply(
                    "Unable to serialize response".into(),
                    "serialization_failure",
                );
            };
            // MCP structuredContent is an object. Normalize at the single
            // protocol boundary rather than relying on SDK/version fallbacks.
            let value = match value {
                serde_json::Value::Object(_) => value,
                serde_json::Value::Array(_) => serde_json::json!({"items": value}),
                _ => serde_json::json!({"value": value}),
            };
            let Ok(text) = serde_json::to_string_pretty(&value) else {
                return error_reply(
                    "Unable to serialize response".into(),
                    "serialization_failure",
                );
            };
            let mut response = CallToolResult::success(vec![ContentBlock::text(text)]);
            response.structured_content = Some(value);
            response
        }
        Err(err) => {
            let code = match &err {
                NovaError::OutsideAllowedRoot
                | NovaError::BlockedPath
                | NovaError::SymlinkWrite => "workspace_access_denied",
                NovaError::UnknownWorkspace(_) => "workspace_unknown",
                NovaError::StaleWrite => "stale_write",
                NovaError::ReplacementCount(_) => "replacement_count",
                NovaError::InvalidText | NovaError::BinaryFile => "invalid_text",
                NovaError::TooLarge(_) => "limit_exceeded",
                NovaError::InvalidInput(_) => "invalid_input",
                NovaError::StatePoisoned => "state_unavailable",
                NovaError::Io(_) => "filesystem_io",
            };
            error_reply(err.to_string(), code)
        }
    }
}

pub(super) async fn compute<T, F>(job: F) -> CallToolResult
where
    T: Serialize + Send + 'static,
    F: FnOnce() -> NovaResult<T> + Send + 'static,
{
    match tokio::task::spawn_blocking(job).await {
        Ok(result) => tool_reply(result),
        Err(_) => tool_reply::<()>(Err(NovaError::StatePoisoned)),
    }
}

#[cfg(test)]
mod error_code_tests {
    use super::*;

    #[test]
    fn success_has_one_object_shape_in_text_and_structured_content() {
        for (result, expected) in [
            (
                tool_reply(Ok(vec![1, 2])),
                serde_json::json!({"items": [1, 2]}),
            ),
            (
                tool_reply(Ok(Vec::<u8>::new())),
                serde_json::json!({"items": []}),
            ),
            (tool_reply(Ok(())), serde_json::json!({"value": null})),
            (
                tool_reply(Ok(serde_json::json!({"already": "object"}))),
                serde_json::json!({"already": "object"}),
            ),
        ] {
            assert_eq!(result.is_error, Some(false));
            assert_eq!(result.structured_content.as_ref(), Some(&expected));
            let text = result.content[0].as_text().unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&text.text).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn serialization_failure_is_an_error_without_internal_details() {
        struct Failing;
        impl Serialize for Failing {
            fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("private serializer detail"))
            }
        }
        let result = tool_reply(Ok(Failing));
        assert_eq!(result.is_error, Some(true));
        let body = result.structured_content.unwrap();
        assert_eq!(body["error_code"], "serialization_failure");
        assert_eq!(body["error"], "Unable to serialize response");
    }

    #[test]
    fn agent_capacity_and_callback_denial_are_distinct() {
        for (error, code) in [
            (novagpt_agents::AgentError::Capacity, "agent_capacity"),
            (
                novagpt_agents::AgentError::ActivityDenied,
                "agent_activity_denied",
            ),
            (
                novagpt_agents::AgentError::HistoryUnavailable,
                "agent_history_unavailable",
            ),
        ] {
            let result = agent_reply::<()>(Err(error));
            assert_eq!(result.is_error, Some(true));
            assert_eq!(result.structured_content.unwrap()["error_code"], code);
        }
    }
}
