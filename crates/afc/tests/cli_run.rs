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
        "--max-exec-timeout-secs",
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
            "--max-exec-timeout-secs",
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

fn assert_three_lines(stdout: &str, prefixes: [&str; 3]) {
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 3, "expected exactly 3 lines, got:\n{stdout}");
    for (line, prefix) in lines.iter().zip(prefixes) {
        assert!(line.starts_with(prefix), "line '{line}' lacks '{prefix}'");
    }
}

fn demo_secret() -> String {
    let src = include_str!("../src/main.rs");
    let marker = "let fake_secret = \"";
    let start = src.find(marker).expect("fake_secret") + marker.len();
    let end = start + src[start..].find('"').expect("closing quote");
    src[start..end].to_string()
}

#[test]
fn cli_demo_quiet_prints_three_lines_and_redacts() {
    let secret = demo_secret();
    assert!(!secret.is_empty());
    for flag in ["--quiet", "-q"] {
        let out = afc_bin().args(["demo", flag]).output().expect("spawn demo");
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_three_lines(&stdout, ["summary:  ", "verified: ", "files:    "]);
        assert!(stdout.contains("artifact.txt"));
        assert!(!stdout.contains(&secret));
        assert!(out.stderr.is_empty(), "stderr must be empty");
    }
}

#[test]
fn cli_inspect_quiet_handles_completed_and_failed_snapshots() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let out = afc_bin()
        .args(["demo", "--output-dir", tmp.path().to_str().unwrap()])
        .output()
        .expect("spawn demo");
    assert!(out.status.success());
    let snap = std::fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "json"))
        .expect("snapshot");

    let done = afc_bin()
        .args(["inspect", snap.to_str().unwrap(), "--quiet"])
        .output()
        .expect("inspect completed");
    assert!(done.status.success());
    assert_three_lines(
        &String::from_utf8_lossy(&done.stdout),
        ["summary:  ", "verified: ", "files:    "],
    );

    let mut value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&snap).unwrap()).unwrap();
    value["finish"] = serde_json::Value::Null;
    value["status"] = serde_json::json!("failed");
    value["error"] = serde_json::json!("boom\nsecond line\r\nthird");
    let failed = tmp.path().join("failed-copy.json");
    std::fs::write(&failed, serde_json::to_string(&value).unwrap()).unwrap();
    let out = afc_bin()
        .args(["inspect", failed.to_str().unwrap(), "-q"])
        .output()
        .expect("inspect failed");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_three_lines(&stdout, ["status: ", "error:  ", "steps:  "]);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines[1], "error:  boom second line third");

    // Multiline finish fields collapse to single lines and empty changed_files prints "none".
    let mut multiline: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&snap).unwrap()).unwrap();
    multiline["finish"]["summary"] = serde_json::json!("line one\r\nline two\nline three");
    multiline["finish"]["verification"] = serde_json::json!("check a\r\ncheck b");
    multiline["finish"]["changed_files"] = serde_json::json!([]);
    let multi_path = tmp.path().join("multiline-copy.json");
    std::fs::write(&multi_path, serde_json::to_string(&multiline).unwrap()).unwrap();
    let out = afc_bin()
        .args(["inspect", multi_path.to_str().unwrap(), "-q"])
        .output()
        .expect("inspect multiline");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_three_lines(&stdout, ["summary:  ", "verified: ", "files:    "]);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines[0], "summary:  line one line two line three");
    assert_eq!(lines[1], "verified: check a check b");
    assert_eq!(lines[2], "files:    none");

    value["error"] = serde_json::Value::Null;
    std::fs::write(&failed, serde_json::to_string(&value).unwrap()).unwrap();
    let out = afc_bin()
        .args(["inspect", failed.to_str().unwrap(), "-q"])
        .output()
        .expect("inspect no error");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_three_lines(&stdout, ["status: ", "error:  ", "steps:  "]);
    assert!(stdout.contains("run ended without finish"));
}

#[test]
fn cli_quiet_conflicts_with_json() {
    for args in [
        vec!["demo", "--quiet", "--json"],
        vec!["inspect", "x.json", "-q", "--json"],
        vec![
            "run",
            "--provider",
            "openai",
            "--model",
            "m",
            "-q",
            "--json",
            "t",
        ],
    ] {
        let out = afc_bin().args(&args).output().expect("spawn");
        assert!(!out.status.success(), "{args:?} must fail");
        assert!(String::from_utf8_lossy(&out.stderr).contains("cannot be used with"));
    }
}

fn run_env_cmd() -> Command {
    let mut cmd = afc_bin();
    cmd.env_remove("AFC_PROVIDER")
        .env_remove("AFC_MODEL")
        .env_remove("OPENAI_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .env_remove("GOOGLE_API_KEY")
        .env_remove("ANTHROPIC_API_KEY");
    cmd
}

fn strict_charter(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("charter.json");
    std::fs::write(
        &path,
        r#"{"id":"c","revision":"1","identity":"x","principles":["p"],"traits":{},"coding_guidance":[],"allowed_models":["approved-only"],"metadata":{}}"#,
    )
    .unwrap();
    path
}

#[test]
fn cli_run_env_fallbacks_and_precedence() {
    let tmp = tempfile::tempdir().unwrap();
    let charter = strict_charter(tmp.path());
    let charter = charter.to_str().unwrap();

    // AFC_PROVIDER (case-insensitive, trimmed) selects the provider.
    let out = run_env_cmd()
        .env("AFC_PROVIDER", "  OpenAI ")
        .args(["run", "--no-keychain", "--model", "m", "t"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("OPENAI_API_KEY"));

    // AFC_MODEL supplies the model (reaches the charter denial naming it).
    let out = run_env_cmd()
        .env("OPENAI_API_KEY", "synthetic-key")
        .env("AFC_MODEL", " env-model ")
        .args(["run", "--provider", "openai", "--charter", charter, "t"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("model 'env-model' is not permitted"),
        "{stderr}"
    );

    // Explicit flags override env vars.
    let out = run_env_cmd()
        .env("OPENAI_API_KEY", "synthetic-key")
        .env("AFC_PROVIDER", "bogus")
        .env("AFC_MODEL", "env-model")
        .args([
            "run",
            "--provider",
            "openai",
            "--model",
            "flag-model",
            "--charter",
            charter,
            "t",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("model 'flag-model' is not permitted"),
        "{stderr}"
    );

    let out = run_env_cmd()
        .env("AFC_PROVIDER", "gemini")
        .args([
            "run",
            "--no-keychain",
            "--provider",
            "openai",
            "--model",
            "m",
            "t",
        ])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("OPENAI_API_KEY"));
}

#[test]
fn cli_run_env_invalid_or_missing_fails_closed() {
    let sensitive_provider = "sk-synthetic-secret-token-should-never-echo";
    let out = run_env_cmd()
        .env("AFC_PROVIDER", sensitive_provider)
        .args(["run", "--model", "m", "t"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("AFC_PROVIDER") && stderr.contains("openai, gemini, anthropic"));
    assert!(
        !stderr.contains(sensitive_provider),
        "invalid AFC_PROVIDER value must not be echoed: {stderr}"
    );

    let out = run_env_cmd()
        .env("AFC_PROVIDER", "  ")
        .args(["run", "--model", "m", "t"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("openai, gemini, anthropic"));

    let out = run_env_cmd().args(["run", "t"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("AFC_PROVIDER"));

    let out = run_env_cmd()
        .args(["run", "--provider", "openai", "t"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("AFC_MODEL"));

    for blank_model in ["", "   "] {
        let out = run_env_cmd()
            .env("AFC_MODEL", blank_model)
            .args(["run", "--provider", "openai", "t"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("AFC_MODEL"));
    }

    // Explicit blank --model overrides a valid AFC_MODEL and fails closed.
    let out = run_env_cmd()
        .env("AFC_MODEL", "valid-env-model")
        .args(["run", "--provider", "openai", "--model", "   ", "t"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--model must be a non-empty"));
}
