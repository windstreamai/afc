use std::process::Command;

fn afc_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_afc"))
}

#[test]
fn cli_run_help_documents_flags_and_has_no_api_key_flag() {
    let out = afc_bin()
        .args(["run", "--help"])
        .output()
        .expect("spawn afc run --help");
    assert!(out.status.success(), "afc run --help must succeed");

    let stdout = String::from_utf8_lossy(&out.stdout);
    for expected in [
        "--provider",
        "--model",
        "--effort",
        "--no-effort",
        "--cwd",
        "--max-steps",
        "--max-output-tokens",
        "--retries",
        "--timeout-secs",
        "--endpoint",
        "--charter",
        "--output-dir",
        "--keychain-service",
        "--no-keychain",
        "--yes",
        "--json",
    ] {
        assert!(
            stdout.contains(expected),
            "expected '{expected}' in `afc run --help`, got:\n{stdout}"
        );
    }
    assert!(
        !stdout.contains("--api-key"),
        "CLI must NEVER expose an --api-key flag"
    );

    // Passing --api-key must be rejected by clap.
    let bad = afc_bin()
        .args([
            "run",
            "--provider",
            "openai",
            "--model",
            "gpt-5-codex",
            "--api-key",
            "sk-should-fail",
            "list files",
        ])
        .output()
        .expect("spawn afc run --api-key");
    assert!(!bad.status.success());
}

#[test]
fn cli_run_missing_api_keys_fail_closed_without_network() {
    // Always pass --no-keychain so offline tests never touch the host macOS Keychain.
    let openai = afc_bin()
        .env_remove("OPENAI_API_KEY")
        .args([
            "run",
            "--no-keychain",
            "--provider",
            "openai",
            "--model",
            "gpt-5-codex",
            "list files",
        ])
        .output()
        .expect("spawn afc run openai");
    assert!(!openai.status.success());
    let stderr = String::from_utf8_lossy(&openai.stderr);
    assert!(
        stderr.contains("OPENAI_API_KEY"),
        "expected OPENAI_API_KEY error, got: {stderr}"
    );

    let gemini = afc_bin()
        .env_remove("GEMINI_API_KEY")
        .env_remove("GOOGLE_API_KEY")
        .args([
            "run",
            "--no-keychain",
            "--provider",
            "gemini",
            "--model",
            "gemini-2.5-pro",
            "list files",
        ])
        .output()
        .expect("spawn afc run gemini");
    assert!(!gemini.status.success());
    let stderr = String::from_utf8_lossy(&gemini.stderr);
    assert!(
        stderr.contains("GEMINI_API_KEY"),
        "expected GEMINI_API_KEY error, got: {stderr}"
    );

    // --timeout-secs 0 must fail closed via clap range validation before any network call.
    let bad_timeout = afc_bin()
        .env("OPENAI_API_KEY", "synthetic-openai-key")
        .args([
            "run",
            "--no-keychain",
            "--provider",
            "openai",
            "--model",
            "gpt-5-codex",
            "--timeout-secs",
            "0",
            "list files",
        ])
        .output()
        .expect("spawn afc run --timeout-secs 0");
    assert!(!bad_timeout.status.success());

    // Blank --keychain-service must fail closed before invoking security.
    let bad_service = afc_bin()
        .env_remove("OPENAI_API_KEY")
        .args([
            "run",
            "--provider",
            "openai",
            "--model",
            "gpt-5-codex",
            "--keychain-service",
            "   ",
            "list files",
        ])
        .output()
        .expect("spawn afc run blank keychain service");
    assert!(!bad_service.status.success());
    let stderr = String::from_utf8_lossy(&bad_service.stderr);
    assert!(
        stderr.contains("--keychain-service"),
        "expected keychain-service validation error, got: {stderr}"
    );
}

#[test]
fn cli_demo_displays_client_bundled_charter_receipt() {
    let out = afc_bin().args(["demo"]).output().expect("spawn afc demo");
    assert!(out.status.success(), "afc demo must succeed");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("afc-demo-charter@0.1.0-demo") && stdout.contains("[client-bundled]"),
        "expected client-bundled charter receipt in demo output, got:\n{stdout}"
    );
}

#[test]
fn cli_run_rejects_invalid_provider_endpoint_and_model_offline() {
    // Unknown provider
    let bad_provider = afc_bin()
        .args([
            "run",
            "--provider",
            "invalid-provider",
            "--model",
            "m1",
            "task",
        ])
        .output()
        .expect("spawn invalid provider");
    assert!(!bad_provider.status.success());

    // Disallowed OpenAI endpoint
    let bad_openai_ep = afc_bin()
        .env("OPENAI_API_KEY", "synthetic-openai-key")
        .args([
            "run",
            "--provider",
            "openai",
            "--model",
            "gpt-5-codex",
            "--endpoint",
            "https://evil.example.com/v1/responses",
            "task",
        ])
        .output()
        .expect("spawn bad openai endpoint");
    assert!(!bad_openai_ep.status.success());
    let stderr = String::from_utf8_lossy(&bad_openai_ep.stderr);
    assert!(
        stderr.contains("not permitted") || stderr.contains("invalid OpenAI adapter"),
        "unexpected stderr: {stderr}"
    );

    // Gemini endpoint with ?key= query param MUST fail closed
    let bad_gemini_ep = afc_bin()
        .env("GEMINI_API_KEY", "synthetic-gemini-key")
        .args([
            "run",
            "--provider",
            "gemini",
            "--model",
            "gemini-2.5-pro",
            "--endpoint",
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:generateContent?key=leak",
            "task",
        ])
        .output()
        .expect("spawn bad gemini endpoint");
    assert!(!bad_gemini_ep.status.success());
    let stderr = String::from_utf8_lossy(&bad_gemini_ep.stderr);
    assert!(
        stderr.contains("query parameters") || stderr.contains("x-goog-api-key"),
        "unexpected stderr: {stderr}"
    );

    // Gemini explicit endpoint targeting a different model than --model MUST fail closed
    let mismatched_gemini_ep = afc_bin()
        .env("GEMINI_API_KEY", "synthetic-gemini-key")
        .args([
            "run",
            "--provider",
            "gemini",
            "--model",
            "gemini-2.5-pro",
            "--endpoint",
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent",
            "task",
        ])
        .output()
        .expect("spawn mismatched gemini endpoint");
    assert!(!mismatched_gemini_ep.status.success());
    let stderr = String::from_utf8_lossy(&mismatched_gemini_ep.stderr);
    assert!(
        stderr.contains("model mismatch"),
        "expected model mismatch error, got: {stderr}"
    );

    // Gemini model path traversal MUST fail closed before any network call
    let bad_gemini_model = afc_bin()
        .env("GEMINI_API_KEY", "synthetic-gemini-key")
        .args(["run", "--provider", "gemini", "--model", "../evil", "task"])
        .output()
        .expect("spawn bad gemini model");
    assert!(!bad_gemini_model.status.success());
    let stderr = String::from_utf8_lossy(&bad_gemini_model.stderr);
    assert!(
        stderr.contains("invalid Gemini model name"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn cli_run_rejects_disallowed_model_in_charter_before_network() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let charter_path = tmp.path().join("charter.json");
    std::fs::write(
        &charter_path,
        r#"{
  "id": "strict-charter",
  "revision": "1.0",
  "identity": "Strict test charter.",
  "principles": ["Be careful."],
  "traits": {},
  "coding_guidance": [],
  "allowed_models": ["approved-model-only"],
  "metadata": {}
}"#,
    )
    .expect("write charter");

    let out = afc_bin()
        .env("GEMINI_API_KEY", "synthetic-gemini-key")
        .args([
            "run",
            "--provider",
            "gemini",
            "--model",
            "gemini-2.5-pro",
            "--charter",
            charter_path.to_str().unwrap(),
            "task",
        ])
        .output()
        .expect("spawn charter denial");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("not permitted by charter"),
        "expected charter model denial, got: {stderr}"
    );
}

#[tokio::test]
async fn retry_progress_redacts_active_secrets_and_never_reexecutes_commands() {
    use afc::{
        AlwaysApprove, CodeSpaceRunner, FixtureAdapter, FixtureTurn, RetryModelClient, RetryPolicy,
        RunStatus, SecretRedactor,
    };
    use std::sync::{Arc, Mutex};

    let tmp = tempfile::tempdir().unwrap();
    // A neutral synthetic value without a recognized credential prefix ensures
    // this exercises active-secret registration, not just pattern redaction.
    let active_secret = "synthetic-retry-credential";
    let fixture = Arc::new(FixtureAdapter::new([
        FixtureTurn::exec("exec-once", "printf 'once\\n' >> executions.txt"),
        FixtureTurn::TransportError {
            retryable: true,
            message: format!("503 {active_secret}\nupstream unavailable"),
        },
        FixtureTurn::finish("done", "completed", "verified", vec![]),
    ]));
    let lines = Arc::new(Mutex::new(Vec::new()));
    let captured = lines.clone();
    let client = RetryModelClient::new(fixture.clone(), RetryPolicy::new(3))
        .with_sleeper(|_| Box::pin(async {}))
        .with_observer(SecretRedactor::with_secrets([active_secret]), move |line| {
            captured.lock().unwrap().push(line.to_owned());
        });
    let state = CodeSpaceRunner::new(
        tmp.path(),
        "fixture",
        Arc::new(client),
        Arc::new(AlwaysApprove),
    )
    .run("Execute once then finish")
    .await
    .unwrap();
    assert_eq!(state.status, RunStatus::Completed);
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("executions.txt")).unwrap(),
        "once\n"
    );
    let requests = fixture.recorded_requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1], requests[2]);
    let lines = lines.lock().unwrap();
    assert_eq!(lines.len(), 1);
    assert!(lines[0].starts_with("[retry 1/3] transient transport error (503 "));
    assert!(lines[0].ends_with("retrying in 1s..."));
    assert!(lines[0].contains("[REDACTED]"));
    assert!(!lines[0].contains(active_secret));
    assert!(!lines[0].contains('\n'));
}

#[test]
fn cli_retries_accepts_u32_only() {
    for invalid in ["-1", "4294967296", "many"] {
        let out = afc_bin()
            .args([
                "run",
                "--provider",
                "openai",
                "--model",
                "fixture",
                &format!("--retries={invalid}"),
                "task",
            ])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("--retries"));
    }
}

#[test]
fn reviewer_flags_require_complete_configuration() {
    for flags in [
        vec!["--reviewer-provider", "openai"],
        vec!["--reviewer-model", "auditor"],
        vec!["--reviewer-effort", "high"],
        vec!["--reviewer-endpoint", "https://api.openai.com/v1/responses"],
    ] {
        let output = afc_bin()
            .args([
                "run",
                "--provider",
                "openai",
                "--model",
                "primary",
                "--no-keychain",
            ])
            .args(flags)
            .arg("task")
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("required"));
    }
    let help = afc_bin().args(["run", "--help"]).output().unwrap();
    let help = String::from_utf8_lossy(&help.stdout);
    for flag in [
        "--reviewer-provider",
        "--reviewer-model",
        "--reviewer-effort",
        "--reviewer-endpoint",
    ] {
        assert!(help.contains(flag));
    }
    assert!(!help.contains("--reviewer-api-key"));
}

#[test]
fn reviewer_missing_credential_fails_before_network() {
    let output = afc_bin()
        .env("OPENAI_API_KEY", "synthetic-primary-credential")
        .env_remove("GEMINI_API_KEY")
        .env_remove("GOOGLE_API_KEY")
        .args([
            "run",
            "--provider",
            "openai",
            "--model",
            "primary",
            "--reviewer-provider",
            "gemini",
            "--reviewer-model",
            "auditor",
            "--no-keychain",
            "task",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("GEMINI_API_KEY"));
    assert!(!error.contains("synthetic-primary-credential"));
}

#[test]
fn anthropic_help_and_missing_credential_fail_closed() {
    let out = afc_bin().args(["run", "--help"]).output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("anthropic"));
    let out = afc_bin()
        .env_remove("ANTHROPIC_API_KEY")
        .args([
            "run",
            "--no-keychain",
            "--provider",
            "anthropic",
            "--model",
            "claude-test",
            "list files",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("ANTHROPIC_API_KEY"));
    assert!(err.contains("--no-keychain"));
}
