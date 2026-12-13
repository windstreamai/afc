//! LM Studio translates local turns using the Responses wire format.

use afc_core::{AfcResult, TurnRequest, TurnResponse};
use serde_json::Value;

use crate::local::{LocalRuntime, rejected_response};
use crate::openai::{
    OpenAiWireOptions, ResponsesDialect, decode_with_dialect, encode_with_dialect,
};

pub const LMSTUDIO_PROVIDER_ID: &str = "lmstudio";

const DIALECT: ResponsesDialect = ResponsesDialect {
    provider: LMSTUDIO_PROVIDER_ID,
    label: "LM Studio",
    encrypted_reasoning: false,
    named_tool_choice: false,
};

/// Preserve all three channels and validate history before omitting opaque state.
pub fn encode_lmstudio_request(request: &TurnRequest, max_output_tokens: u32) -> AfcResult<Value> {
    LocalRuntime::LmStudio.validate_effort(request.reasoning_effort)?;
    encode_with_dialect(
        request,
        &OpenAiWireOptions {
            default_max_output_tokens: max_output_tokens,
            supported_efforts: vec![],
        },
        &DIALECT,
    )
}

/// Strict decoding, retaining metadata even when no executable turn can be produced.
pub fn decode_lmstudio_response(raw: &Value, expected_model: &str) -> AfcResult<TurnResponse> {
    decode_with_dialect(raw, expected_model, &DIALECT)
        .map_err(|err| rejected_response(LocalRuntime::LmStudio, raw, err))
}
