#![no_main]

use afc_core::{WrapperExecutor, WrapperExecutorConfig, split_shell_words};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(s) = std::str::from_utf8(data) else {
        return;
    };
    match split_shell_words(s) {
        Ok(words) => {
            // Invariants: never returns empty vec, never contains NUL bytes.
            assert!(!words.is_empty());
            for w in &words {
                assert!(!w.contains('\0'));
            }
            // WrapperExecutor must never panic on any split_shell_words output.
            let _ = WrapperExecutor::new(WrapperExecutorConfig::new(words, "."));
        }
        Err(_) => {}
    }
});
