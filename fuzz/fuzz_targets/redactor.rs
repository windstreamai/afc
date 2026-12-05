#![no_main]

use afc_core::{SecretRedactor, is_secret_env_name, truncate_utf8};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };

    // 1. Secret env name classification must never panic.
    let _ = is_secret_env_name(text);

    // 2. Active-secret redaction + truncation must never panic, must never leak active secret,
    //    and must always respect the UTF-8 byte cap.
    let canary = "sk-fuzz-active-secret-canary-9876543210";
    let mut redactor = SecretRedactor::with_secrets([canary]);
    let _ = redactor.register_varlock_env(text);

    let redacted = redactor.redact(text);
    assert!(
        !redacted.contains(canary),
        "active secret leaked after redact()"
    );

    // Exercise redact_and_truncate across multiple boundary caps.
    for cap in [0usize, 1, 7, 16, 32, 64, 256] {
        let out = redactor.redact_and_truncate(text, cap);
        assert!(
            out.len() <= cap,
            "redact_and_truncate exceeded cap {cap}: len={}",
            out.len()
        );
        assert!(
            !out.contains(canary),
            "active secret leaked after redact_and_truncate({cap})"
        );
        let trunc = truncate_utf8(text, cap);
        assert!(
            trunc.len() <= cap,
            "truncate_utf8 exceeded cap {cap}: len={}",
            trunc.len()
        );
    }

    // 3. JSON recursive redaction must never panic or leak active secrets in values OR object keys.
    if let Ok(mut val) = serde_json::from_str::<serde_json::Value>(text) {
        redactor.redact_json_value(&mut val);
        let serialized = val.to_string();
        assert!(
            !serialized.contains(canary),
            "active secret leaked after redact_json_value()"
        );
    }
});
