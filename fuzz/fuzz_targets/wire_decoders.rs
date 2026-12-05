#![no_main]

use afc_adapters::{
    decode_anthropic_response, decode_gemini_response, decode_responses_response,
    decode_review_verdict,
};
use afc_core::{TurnItem, parse_turn_output};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };

    // Review verdict decoder accepts raw text/JSON and must never panic.
    let _ = decode_review_verdict(text);

    let Ok(val) = serde_json::from_str::<serde_json::Value>(text) else {
        return;
    };

    // Exercise all three provider response decoders on adversarial JSON.
    if let Ok(resp) = decode_responses_response(&val, "gpt-6-astra") {
        parse_turn_output(&resp.items)
            .expect("successful decoder must return a valid bounded turn");
    }
    if let Ok(resp) = decode_gemini_response(&val, "gemini-4-carbon") {
        parse_turn_output(&resp.items)
            .expect("successful decoder must return a valid bounded turn");
    }
    if let Ok(resp) = decode_anthropic_response(&val, "claude-sonnet-5-5") {
        parse_turn_output(&resp.items)
            .expect("successful decoder must return a valid bounded turn");
    }

    // Exercise core protocol parser directly on arbitrary TurnItem arrays.
    if let Ok(items) = serde_json::from_value::<Vec<TurnItem>>(val) {
        let _ = parse_turn_output(&items);
    }
});
