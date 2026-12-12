//! Shared validation for wire formats with exact model IDs and named JSON calls.
use afc_core::{
    AfcError, AfcResult, CodeToolCall, EXEC_TOOL_NAME, FINISH_TOOL_NAME, FinishPayload,
};
use serde::Deserialize;
use serde_json::Value;

/// Direct runtimes must return exactly the requested identifier.
pub(crate) fn confirmed_model<'a>(raw: &'a Value, expected_model: &str) -> AfcResult<&'a str> {
    let returned_model =
        raw.get("model")
            .and_then(Value::as_str)
            .ok_or_else(|| AfcError::ModelMismatch {
                requested: expected_model.to_string(),
                returned: "<missing>".to_string(),
            })?;

    if returned_model != expected_model {
        return Err(AfcError::ModelMismatch {
            requested: expected_model.to_string(),
            returned: returned_model.to_string(),
        });
    }

    Ok(returned_model)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecWireArgs {
    command: String,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FinishWireArgs {
    summary: String,
    verification: String,
    #[serde(default)]
    changed_files: Vec<String>,
}

pub(crate) fn decode_tool(name: &str, raw_args: &str) -> AfcResult<CodeToolCall> {
    // Serde also accepts positional arrays for structs. Only named arguments are valid.
    if !raw_args.trim_start().starts_with('{') {
        return Err(AfcError::InvalidProtocol(format!(
            "invalid strict JSON arguments for '{name}': expected an object"
        )));
    }
    let tool = match name {
        EXEC_TOOL_NAME => {
            let parsed: ExecWireArgs = serde_json::from_str(raw_args).map_err(|err| {
                AfcError::InvalidProtocol(format!(
                    "invalid strict JSON arguments for 'exec': {err}"
                ))
            })?;
            CodeToolCall::Exec {
                command: parsed.command,
                timeout_secs: parsed.timeout_secs,
            }
        }
        FINISH_TOOL_NAME => {
            let parsed: FinishWireArgs = serde_json::from_str(raw_args).map_err(|err| {
                AfcError::InvalidProtocol(format!(
                    "invalid strict JSON arguments for 'finish': {err}"
                ))
            })?;
            CodeToolCall::Finish(FinishPayload {
                summary: parsed.summary,
                verification: parsed.verification,
                changed_files: parsed.changed_files,
            })
        }
        other => {
            return Err(AfcError::InvalidProtocol(format!(
                "tool '{other}' is outside the bounded code space (expected exec or finish)"
            )));
        }
    };

    Ok(tool)
}
