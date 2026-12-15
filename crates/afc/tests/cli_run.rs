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
        "-m, --model",
        "--effort",
        "-C, --cwd",
        "-y, --yes",
        "-q, --quiet",
        "--json",
        "--output-dir",
        "--read-only",
        "--allow-path",
        "--worktree",
        "--board",
        "--as",
        "--exec-cmd",
        "--max-steps",
        "--max-tokens",
        "--charter",
        "xhigh",
        "[provider/]model[-effort]",
    ] {
        assert!(
            stdout.contains(expected),
            "expected '{expected}' in `afc run --help`, got:\n{stdout}"
        );
    }
    for hidden_or_forbidden in [
        "--api-key",
        "--reviewer-api-key",
        "--no-keychain",
        "--keychain-service",
        "--exec-teardown-endpoint",
        "--reviewer-provider",
    ] {
        assert!(
            !stdout.contains(hidden_or_forbidden),
            "flag '{hidden_or_forbidden}' must not appear in default `afc run --help`:\n{stdout}"
        );
    }

    // Passing --api-key must be rejected by clap.
    let bad = afc_bin()
        .args([
            "run",
            "-m",
            "gpt-6-astra",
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
            "gpt-6-astra",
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
            "gemini-4-carbon",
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
            "gpt-6-astra",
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
            "gpt-6-astra",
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
            "gpt-6-astra",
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
            "gemini-4-carbon",
            "--endpoint",
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-4-carbon:generateContent?key=leak",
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
            "gemini-4-carbon",
            "--endpoint",
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-4-hydrogen:generateContent",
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
            "gemini-4-carbon",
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
    assert!(!help.contains("--reviewer-api-key"));
    let bad_rev_key = afc_bin()
        .args([
            "run",
            "-m",
            "gpt-6-astra",
            "--reviewer-api-key",
            "sk-nope",
            "task",
        ])
        .output()
        .unwrap();
    assert!(!bad_rev_key.status.success());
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
    assert_eq!(lines[0], "status: Failed");
    assert_eq!(lines[1], "error:  boom second line third");

    // Structured error_code is surfaced in quiet status line without adding extra lines.
    value["error_code"] = serde_json::json!("budget_exceeded");
    let coded = tmp.path().join("failed-coded.json");
    std::fs::write(&coded, serde_json::to_string(&value).unwrap()).unwrap();
    let coded_out = afc_bin()
        .args(["inspect", coded.to_str().unwrap(), "-q"])
        .output()
        .expect("inspect coded failed");
    assert!(coded_out.status.success());
    let coded_stdout = String::from_utf8_lossy(&coded_out.stdout);
    assert_three_lines(&coded_stdout, ["status: ", "error:  ", "steps:  "]);
    assert_eq!(
        coded_stdout.lines().next(),
        Some("status: Failed (budget_exceeded)")
    );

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

type CapturedRequests = std::sync::Arc<std::sync::Mutex<Vec<(String, String, String)>>>;

fn spawn_local_http_server(
    responses: Vec<(String, String)>,
) -> (String, CapturedRequests, std::thread::JoinHandle<()>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_bg = Arc::clone(&captured);

    let handle = std::thread::spawn(move || {
        for (status_line, body) in responses {
            let (mut stream, _) = listener.accept().expect("accept");
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .ok();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            loop {
                let n = stream.read(&mut tmp).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let hdr_text = String::from_utf8_lossy(&buf[..pos]);
                    for line in hdr_text.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && buf.len() >= end + content_len
                {
                    break;
                }
            }
            let end = header_end.unwrap_or(buf.len());
            let hdr_text = String::from_utf8_lossy(&buf[..end]).into_owned();
            let first_line = hdr_text.lines().next().unwrap_or("").to_string();
            let req_body = String::from_utf8_lossy(&buf[end..]).into_owned();
            captured_bg
                .lock()
                .unwrap()
                .push((first_line, hdr_text, req_body));

            let reply = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).expect("write response");
            stream.flush().ok();
        }
    });

    (format!("http://{addr}"), captured, handle)
}

#[test]
fn cli_run_incomplete_outcomes_keep_the_summary_and_exit_unsuccessfully() {
    let workspace = tempfile::tempdir().unwrap();
    for (flags, status) in [
        (vec!["--json"], "denied"),
        (vec!["--yes", "--quiet"], "limit_reached"),
    ] {
        let turn = serde_json::json!({
            "id": "resp_1",
            "model": "stub-model",
            "status": "completed",
            "output": [{
                "type": "function_call",
                "call_id": "call_1",
                "name": "exec",
                "arguments": r#"{"command":"echo fixture"}"#
            }],
            "usage": { "input_tokens": 10, "output_tokens": 5 }
        });
        let (base, _, handle) = spawn_local_http_server(vec![("200 OK".into(), turn.to_string())]);
        let out = run_env_cmd()
            .current_dir(workspace.path())
            .env("OPENAI_API_KEY", "synthetic-key")
            .args([
                "run",
                "--no-keychain",
                "--provider",
                "openai",
                "--model",
                "stub-model",
                "--endpoint",
                &format!("{base}/v1/responses"),
                "--max-steps",
                "1",
            ])
            .args(flags)
            .arg("test incomplete run")
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run afc");
        handle.join().unwrap();
        if status == "denied" {
            let state: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(state["status"], status);
        } else {
            let summary = String::from_utf8_lossy(&out.stdout);
            assert_three_lines(&summary, ["status: LimitReached", "error:  ", "steps:  "]);
        }
        assert_eq!(out.status.code(), Some(1), "{status}");
    }
}

#[test]
fn cli_run_exec_cmd_and_exec_endpoint_work_end_to_end_offline() {
    let openai_exec_turn = serde_json::json!({
        "id": "resp_1",
        "model": "stub-model",
        "status": "completed",
        "output": [{
            "type": "function_call",
            "call_id": "call_1",
            "name": "exec",
            "arguments": "{\"command\":\"echo $(id) hello\"}"
        }],
        "usage": { "input_tokens": 10, "output_tokens": 5 }
    })
    .to_string();
    let openai_finish_turn = serde_json::json!({
        "id": "resp_2",
        "model": "stub-model",
        "status": "completed",
        "output": [{
            "type": "function_call",
            "call_id": "call_2",
            "name": "finish",
            "arguments": "{\"summary\":\"ran delegated exec\",\"verification\":\"observed wrapper output\",\"changed_files\":[]}"
        }],
        "usage": { "input_tokens": 12, "output_tokens": 6 }
    })
    .to_string();

    // 1. Model 2 (--exec-cmd): uses /usr/bin/printf %s so $(id) is passed literally without host shell evaluation.
    let (oai_base, oai_reqs, oai_handle) = spawn_local_http_server(vec![
        ("200 OK".into(), openai_exec_turn.clone()),
        ("200 OK".into(), openai_finish_turn.clone()),
    ]);
    let out = afc_bin()
        .env("OPENAI_API_KEY", "sk-stub-openai-key")
        .args([
            "run",
            "--no-keychain",
            "--provider",
            "openai",
            "--model",
            "stub-model",
            "--endpoint",
            &format!("{oai_base}/v1/responses"),
            "--exec-cmd",
            "/usr/bin/printf %s",
            "--yes",
            "--json",
            "test wrapper",
        ])
        .output()
        .expect("run afc --exec-cmd");
    oai_handle.join().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(state["status"], "completed");
    let second_req_body = &oai_reqs.lock().unwrap()[1].2;
    assert!(
        second_req_body.contains("echo $(id) hello"),
        "wrapper must receive command verbatim without host shell evaluation: {second_req_body}"
    );

    // 2. Model 3 (--exec-endpoint + --exec-teardown-endpoint + AFC_EXEC_TOKEN).
    let (oai_base2, _, oai_handle2) = spawn_local_http_server(vec![
        ("200 OK".into(), openai_exec_turn),
        ("200 OK".into(), openai_finish_turn),
    ]);
    let exec_resp = serde_json::json!({
        "contract_version": "afc.exec.v1",
        "output": "remote ok token=exec-secret-xyz",
        "exit_code": 0,
        "timed_out": false
    })
    .to_string();
    let teardown_resp = serde_json::json!({ "destroyed": true }).to_string();
    let (exec_base, exec_reqs, exec_handle) = spawn_local_http_server(vec![
        ("200 OK".into(), exec_resp),
        ("200 OK".into(), teardown_resp),
    ]);

    let out2 = afc_bin()
        .env("OPENAI_API_KEY", "sk-stub-openai-key")
        .env("AFC_EXEC_TOKEN", "exec-secret-xyz")
        .args([
            "run",
            "--no-keychain",
            "--provider",
            "openai",
            "--model",
            "stub-model",
            "--endpoint",
            &format!("{oai_base2}/v1/responses"),
            "--exec-endpoint",
            &format!("{exec_base}/v1/exec"),
            "--exec-teardown-endpoint",
            &format!("{exec_base}/v1/teardown"),
            "--yes",
            "--json",
            "test exec gateway",
        ])
        .output()
        .expect("run afc --exec-endpoint");
    oai_handle2.join().unwrap();
    exec_handle.join().unwrap();
    assert!(
        out2.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    assert!(
        !stdout2.contains("exec-secret-xyz"),
        "AFC_EXEC_TOKEN must be redacted from run output: {stdout2}"
    );
    let captured_exec = exec_reqs.lock().unwrap();
    assert_eq!(captured_exec.len(), 2, "expected exec + teardown requests");
    assert!(captured_exec[0].0.starts_with("POST /v1/exec"));
    assert!(
        captured_exec[0]
            .1
            .to_ascii_lowercase()
            .contains("authorization: bearer exec-secret-xyz")
    );
    assert!(captured_exec[1].0.starts_with("POST /v1/teardown"));

    // 3. Non-HTTPS remote --exec-endpoint fails closed before any network call.
    let bad = afc_bin()
        .env("OPENAI_API_KEY", "sk-stub-openai-key")
        .args([
            "run",
            "--no-keychain",
            "--provider",
            "openai",
            "--model",
            "stub-model",
            "--exec-endpoint",
            "http://remote.example.test/v1/exec",
            "--yes",
            "reject http",
        ])
        .output()
        .expect("run afc bad --exec-endpoint");
    assert!(!bad.status.success());
    let bad_stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(
        bad_stderr.contains("invalid --exec-endpoint"),
        "{bad_stderr}"
    );

    // 4. AFC_EXEC_TOKEN is redacted from live stderr progress AND HTTP 500 teardown exits non-zero.
    let canary_token = "exec-canary-progress-5511";
    let oai_canary_exec = serde_json::json!({
        "id": "resp_c1",
        "model": "stub-model",
        "status": "completed",
        "output": [{
            "type": "function_call",
            "call_id": "call_c1",
            "name": "exec",
            "arguments": format!("{{\"command\":\"echo {canary_token}\"}}")
        }],
        "usage": { "input_tokens": 10, "output_tokens": 5 }
    })
    .to_string();
    let oai_canary_finish = serde_json::json!({
        "id": "resp_c2",
        "model": "stub-model",
        "status": "completed",
        "output": [{
            "type": "function_call",
            "call_id": "call_c2",
            "name": "finish",
            "arguments": "{\"summary\":\"done\",\"verification\":\"ok\",\"changed_files\":[]}"
        }],
        "usage": { "input_tokens": 12, "output_tokens": 6 }
    })
    .to_string();
    let (oai_base3, _, oai_handle3) = spawn_local_http_server(vec![
        ("200 OK".into(), oai_canary_exec),
        ("200 OK".into(), oai_canary_finish),
    ]);
    let (exec_base3, _, exec_handle3) = spawn_local_http_server(vec![
        (
            "200 OK".into(),
            serde_json::json!({
                "contract_version": "afc.exec.v1",
                "output": format!("saw {canary_token}"),
                "exit_code": 0,
                "timed_out": false
            })
            .to_string(),
        ),
        (
            "500 Internal Server Error".into(),
            format!("teardown exploded for {canary_token}"),
        ),
    ]);

    let out3 = afc_bin()
        .env("OPENAI_API_KEY", "sk-stub-openai-key")
        .env("AFC_EXEC_TOKEN", canary_token)
        .args([
            "run",
            "--no-keychain",
            "--provider",
            "openai",
            "--model",
            "stub-model",
            "--endpoint",
            &format!("{oai_base3}/v1/responses"),
            "--exec-endpoint",
            &format!("{exec_base3}/v1/exec"),
            "--exec-teardown-endpoint",
            &format!("{exec_base3}/v1/teardown"),
            "--yes",
            "test progress redaction and teardown error",
        ])
        .output()
        .expect("run afc teardown failure");
    oai_handle3.join().unwrap();
    exec_handle3.join().unwrap();
    assert!(
        !out3.status.success(),
        "HTTP 500 teardown must not exit 0; stdout={}",
        String::from_utf8_lossy(&out3.stdout)
    );
    let stderr3 = String::from_utf8_lossy(&out3.stderr);
    assert!(
        !stderr3.contains(canary_token),
        "AFC_EXEC_TOKEN leaked on stderr: {stderr3}"
    );
    assert!(
        stderr3.contains("executor teardown failed"),
        "expected teardown failure message on stderr: {stderr3}"
    );
}

#[test]
fn cli_run_ingests_varlock_env_sensitive_secrets_and_strips_blob_from_exec() {
    let varlock_secret = "varlock-dsn-canary-7733";
    let varlock_blob = serde_json::json!({
        "blobFormatVersion": 1,
        "config": {
            "APP_NAME": { "value": "public-demo-app", "isSensitive": false },
            "PRIMARY_DSN": { "value": varlock_secret, "isSensitive": true }
        }
    })
    .to_string();

    let ws = tempfile::tempdir().expect("temp workspace");
    std::fs::write(
        ws.path().join("app.log"),
        format!("app=public-demo-app dsn={varlock_secret}\n"),
    )
    .expect("write fixture log");

    let oai_exec = serde_json::json!({
        "id": "resp_v1",
        "model": "stub-model",
        "status": "completed",
        "output": [{
            "type": "function_call",
            "call_id": "call_v1",
            "name": "exec",
            "arguments": "{\"command\":\"cat app.log && echo has_blob=${__VARLOCK_ENV:+yes}\"}"
        }],
        "usage": { "input_tokens": 10, "output_tokens": 5 }
    })
    .to_string();
    let oai_finish = serde_json::json!({
        "id": "resp_v2",
        "model": "stub-model",
        "status": "completed",
        "output": [{
            "type": "function_call",
            "call_id": "call_v2",
            "name": "finish",
            "arguments": format!(
                "{{\"summary\":\"checked public-demo-app and {varlock_secret}\",\"verification\":\"ok\",\"changed_files\":[]}}"
            )
        }],
        "usage": { "input_tokens": 12, "output_tokens": 6 }
    })
    .to_string();

    let (oai_base, oai_reqs, oai_handle) = spawn_local_http_server(vec![
        ("200 OK".into(), oai_exec),
        ("200 OK".into(), oai_finish),
    ]);

    let out = afc_bin()
        .env("OPENAI_API_KEY", "sk-stub-varlock-openai")
        .env("__VARLOCK_ENV", &varlock_blob)
        .args([
            "run",
            "--no-keychain",
            "--provider",
            "openai",
            "--model",
            "stub-model",
            "-C",
            ws.path().to_str().unwrap(),
            "--endpoint",
            &format!("{oai_base}/v1/responses"),
            "--yes",
            "--json",
            "check varlock redaction",
        ])
        .output()
        .expect("run afc with __VARLOCK_ENV");
    oai_handle.join().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains(varlock_secret),
        "Varlock @sensitive secret leaked to stdout JSON: {stdout}"
    );
    assert!(stdout.contains("public-demo-app"), "{stdout}");

    let second_req_body = &oai_reqs.lock().unwrap()[1].2;
    assert!(
        !second_req_body.contains(varlock_secret),
        "Varlock @sensitive secret leaked into LLM observation: {second_req_body}"
    );
    assert!(
        second_req_body.contains("has_blob="),
        "expected has_blob check: {second_req_body}"
    );
    assert!(
        !second_req_body.contains("has_blob=yes"),
        "__VARLOCK_ENV must be stripped from exec subprocess: {second_req_body}"
    );
}

#[test]
fn cli_run_consolidated_model_slug_end_to_end_offline() {
    let openai_finish = serde_json::json!({
        "id": "resp_slug",
        "model": "gpt-6-astra",
        "status": "completed",
        "output": [{
            "type": "function_call",
            "call_id": "call_slug_1",
            "name": "finish",
            "arguments": "{\"summary\":\"completed with agy slug\",\"verification\":\"checked wire request\",\"changed_files\":[]}"
        }],
        "usage": { "input_tokens": 20, "output_tokens": 10 }
    })
    .to_string();

    let (oai_base, oai_reqs, oai_handle) =
        spawn_local_http_server(vec![("200 OK".into(), openai_finish)]);

    let out = afc_bin()
        .env("OPENAI_API_KEY", "sk-stub-slug-key")
        .args([
            "run",
            "--no-keychain",
            "-m",
            "gpt-6-astra-high",
            "--endpoint",
            &format!("{oai_base}/v1/responses"),
            "-yq",
            "verify agy model slug",
        ])
        .output()
        .expect("run afc -m gpt-6-astra-high");
    oai_handle.join().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_three_lines(&stdout, ["summary:  ", "verified: ", "files:    "]);

    let req_json: serde_json::Value =
        serde_json::from_str(&oai_reqs.lock().unwrap()[0].2).expect("valid JSON request");
    assert_eq!(req_json["model"], "gpt-6-astra");
    assert_eq!(req_json["reasoning"]["effort"], "high");

    // `-xhigh` slug suffix extracts `effort=xhigh` cleanly without leaving trailing `-x`.
    let (oai_xhigh_base, oai_xhigh_reqs, oai_xhigh_handle) = spawn_local_http_server(vec![(
        "200 OK".into(),
        serde_json::json!({
            "id": "resp_slug_xhigh_1",
            "model": "gpt-6-astra",
            "status": "completed",
            "output": [{
                "type": "function_call",
                "call_id": "c_slug_xhigh",
                "name": "finish",
                "arguments": "{\"summary\":\"completed xhigh\",\"verification\":\"checked wire request\",\"changed_files\":[]}"
            }],
            "usage": { "input_tokens": 20, "output_tokens": 10 }
        })
        .to_string(),
    )]);
    let xhigh_out = afc_bin()
        .env("OPENAI_API_KEY", "sk-stub-slug-key")
        .args([
            "run",
            "--no-keychain",
            "-m",
            "gpt-6-astra-xhigh",
            "--endpoint",
            &format!("{oai_xhigh_base}/v1/responses"),
            "-yq",
            "verify xhigh model slug",
        ])
        .output()
        .expect("run afc -m gpt-6-astra-xhigh");
    oai_xhigh_handle.join().unwrap();
    assert!(
        xhigh_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&xhigh_out.stderr)
    );
    let xhigh_json: serde_json::Value =
        serde_json::from_str(&oai_xhigh_reqs.lock().unwrap()[0].2).expect("valid JSON request");
    assert_eq!(xhigh_json["model"], "gpt-6-astra");
    assert_eq!(xhigh_json["reasoning"]["effort"], "xhigh");

    // Ambiguous bare model without provider prefix fails closed before network.
    let bad = run_env_cmd()
        .args(["run", "--no-keychain", "-m", "ambiguous-custom-model", "t"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("cannot infer provider"));
}

#[test]
fn cli_board_subcommand_post_claim_read_release_and_redaction_offline() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let board_file = tmp.path().join("board.jsonl");
    let board = board_file.to_str().unwrap();
    let canary_secret = "sk-synthetic-board-secret-4422";

    // 1. Post a brief mentioning @worker-1 while an active env secret is present.
    let post_out = afc_bin()
        .env("OPENAI_API_KEY", canary_secret)
        .args([
            "board",
            "post",
            "--board",
            board,
            "--as",
            "coordinator",
            "--kind",
            "brief",
            &format!("@worker-1 Keep AuthError stable (token={canary_secret})"),
        ])
        .output()
        .expect("afc board post");
    assert!(
        post_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&post_out.stderr)
    );
    let raw_disk = std::fs::read_to_string(&board_file).unwrap();
    assert!(
        !raw_disk.contains(canary_secret),
        "active env secret leaked to board.jsonl: {raw_disk}"
    );
    assert!(raw_disk.contains("[REDACTED]"));

    // 2. Claim crates/auth/** as worker-1; overlapping claim by worker-2 MUST fail closed.
    let claim_ok = afc_bin()
        .args([
            "board",
            "claim",
            "--board",
            board,
            "--as",
            "worker-1",
            "crates/auth/**",
        ])
        .output()
        .unwrap();
    assert!(claim_ok.status.success());

    let claim_conflict = afc_bin()
        .args([
            "board",
            "claim",
            "--board",
            board,
            "--as",
            "worker-2",
            "crates/auth/src/token.rs",
        ])
        .output()
        .unwrap();
    assert!(!claim_conflict.status.success());
    assert!(
        String::from_utf8_lossy(&claim_conflict.stderr).contains("overlapping active peer claims")
    );

    // 3. Read filtered `--for worker-1 --json` returns the @worker-1 brief, while `--for worker-2` skips it.
    let read_w1 = afc_bin()
        .args([
            "board", "read", "--board", board, "--for", "worker-1", "--json",
        ])
        .output()
        .unwrap();
    assert!(read_w1.status.success());
    let posts_w1: serde_json::Value = serde_json::from_slice(&read_w1.stdout).unwrap();
    assert_eq!(posts_w1.as_array().unwrap().len(), 1);
    assert_eq!(posts_w1[0]["author"], "coordinator");

    let read_w2 = afc_bin()
        .args([
            "board", "read", "--board", board, "--for", "worker-2", "--json",
        ])
        .output()
        .unwrap();
    assert!(read_w2.status.success());
    let posts_w2: serde_json::Value = serde_json::from_slice(&read_w2.stdout).unwrap();
    // worker-2 sees worker-1's broadcast `claim` post, NOT coordinator's private `@worker-1` brief!
    let w2_arr = posts_w2.as_array().unwrap();
    assert_eq!(w2_arr.len(), 1);
    assert_eq!(w2_arr[0]["kind"], "claim");

    // 4. Release worker-1's claim -> worker-2 can now claim crates/auth/src/token.rs.
    let rel = afc_bin()
        .args(["board", "release", "--board", board, "--as", "worker-1"])
        .output()
        .unwrap();
    assert!(rel.status.success());

    let claim_w2_after = afc_bin()
        .args([
            "board",
            "claim",
            "--board",
            board,
            "--as",
            "worker-2",
            "crates/auth/src/token.rs",
        ])
        .output()
        .unwrap();
    assert!(claim_w2_after.status.success());

    // 5. Bare `afc board` renders a unified collaboration board view (human, `-q`, and `--json`).
    let view_human = afc_bin()
        .args(["board", "--board", board])
        .output()
        .unwrap();
    assert!(view_human.status.success());
    let view_text = String::from_utf8_lossy(&view_human.stdout);
    assert!(view_text.contains("AFC Collaboration Board"), "{view_text}");
    assert!(
        view_text.contains("participants:     @coordinator, @worker-1, @worker-2"),
        "{view_text}"
    );
    assert!(view_text.contains("Active Claims (1)"), "{view_text}");
    assert!(
        view_text.contains("@worker-2 -> crates/auth/src/token.rs"),
        "{view_text}"
    );
    assert!(view_text.contains("Messages ("), "{view_text}");

    let view_quiet = afc_bin()
        .args(["board", "--board", board, "-q"])
        .output()
        .unwrap();
    assert!(view_quiet.status.success());
    let quiet_lines: Vec<&str> = std::str::from_utf8(&view_quiet.stdout)
        .unwrap()
        .lines()
        .collect();
    assert_eq!(quiet_lines.len(), 3, "{quiet_lines:?}");
    assert!(quiet_lines[0].starts_with("board:    "));
    assert_eq!(quiet_lines[1], "claims:   1 active (@worker-2)");
    assert!(quiet_lines[2].starts_with("messages: "));

    let view_json = afc_bin()
        .args(["board", "--board", board, "--json"])
        .output()
        .unwrap();
    assert!(view_json.status.success());
    let view_val: serde_json::Value = serde_json::from_slice(&view_json.stdout).unwrap();
    assert_eq!(view_val["claims"].as_array().unwrap().len(), 1);
    assert!(!view_val["posts"].as_array().unwrap().is_empty());
}

#[test]
fn cli_run_read_only_allow_path_worktree_and_board_end_to_end_offline() {
    // 1. `afc run --read-only` rolls back mutated files and exits non-zero with ReadOnlyViolation.
    let ws_ro = tempfile::tempdir().unwrap();
    std::fs::write(ws_ro.path().join("README.md"), "clean\n").unwrap();

    let ro_exec_turn = serde_json::json!({
        "id": "resp_ro_1",
        "model": "gpt-6-astra",
        "status": "completed",
        "output": [{
            "type": "function_call",
            "call_id": "ro_call_1",
            "name": "exec",
            "arguments": "{\"command\":\"printf 'dirty\\n' > README.md\"}"
        }],
        "usage": { "input_tokens": 10, "output_tokens": 5 }
    })
    .to_string();
    let (ro_base, _, ro_handle) = spawn_local_http_server(vec![("200 OK".into(), ro_exec_turn)]);

    let ro_out = afc_bin()
        .env("OPENAI_API_KEY", "sk-stub-ro-key")
        .args([
            "run",
            "--no-keychain",
            "-m",
            "gpt-6-astra",
            "--read-only",
            "-C",
            ws_ro.path().to_str().unwrap(),
            "--endpoint",
            &format!("{ro_base}/v1/responses"),
            "-yq",
            "attempt mutation in read-only mode",
        ])
        .output()
        .unwrap();
    ro_handle.join().unwrap();
    assert!(!ro_out.status.success());
    assert!(
        String::from_utf8_lossy(&ro_out.stderr).contains("read-only workspace mutated"),
        "stderr: {}",
        String::from_utf8_lossy(&ro_out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(ws_ro.path().join("README.md")).unwrap(),
        "clean\n"
    );

    // 2. `afc run --worktree --allow-path "src/alpha/**" --board <PATH> --as worker-1`
    //    delivers pre-posted `@worker-1` board updates, applies the verified worktree diff
    //    back onto the Git repo, posts `finish` to the board, and releases active path claims!
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(repo.path().join("src/alpha")).unwrap();
    std::fs::write(repo.path().join("src/alpha/lib.txt"), "v1\n").unwrap();
    for git_args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "AFC CLI Test"][..],
        &["add", "."][..],
        &["commit", "-m", "init"][..],
    ] {
        assert!(
            Command::new("git")
                .current_dir(repo.path())
                .args(git_args)
                .status()
                .unwrap()
                .success()
        );
    }

    let board_dir = tempfile::tempdir().unwrap();
    let board_path = board_dir.path().join("board.jsonl");
    let board_str = board_path.to_str().unwrap();

    assert!(
        afc_bin()
            .args([
                "board",
                "post",
                "--board",
                board_str,
                "--as",
                "lead",
                "--kind",
                "brief",
                "@worker-1 Upgrade src/alpha/lib.txt to v2-from-board",
            ])
            .output()
            .unwrap()
            .status
            .success()
    );

    let wt_step1 = serde_json::json!({
        "id": "resp_wt_1",
        "model": "gpt-6-astra",
        "status": "completed",
        "output": [{
            "type": "function_call",
            "call_id": "wt_call_1",
            "name": "exec",
            "arguments": "{\"command\":\"printf 'v2-from-board\\n' > src/alpha/lib.txt\"}"
        }],
        "usage": { "input_tokens": 15, "output_tokens": 8 }
    })
    .to_string();
    let wt_step2 = serde_json::json!({
        "id": "resp_wt_2",
        "model": "gpt-6-astra",
        "status": "completed",
        "output": [{
            "type": "function_call",
            "call_id": "wt_call_2",
            "name": "finish",
            "arguments": "{\"summary\":\"upgraded alpha\",\"verification\":\"checked file\",\"changed_files\":[\"src/alpha/lib.txt\"]}"
        }],
        "usage": { "input_tokens": 20, "output_tokens": 8 }
    })
    .to_string();

    let (wt_base, wt_reqs, wt_handle) = spawn_local_http_server(vec![
        ("200 OK".into(), wt_step1.clone()),
        ("200 OK".into(), wt_step2.clone()),
    ]);

    let wt_out = afc_bin()
        .env("OPENAI_API_KEY", "sk-stub-wt-key")
        .args([
            "run",
            "--no-keychain",
            "-m",
            "gpt-6-astra",
            "-C",
            repo.path().to_str().unwrap(),
            "--worktree",
            "--allow-path",
            "src/alpha/**",
            "--board",
            board_str,
            "--as",
            "worker-1",
            "--max-tokens",
            "10000",
            "--endpoint",
            &format!("{wt_base}/v1/responses"),
            "-yq",
            "upgrade alpha",
        ])
        .output()
        .unwrap();
    wt_handle.join().unwrap();
    assert!(
        wt_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&wt_out.stderr)
    );

    // Verified patch from detached worktree landed on the main repo!
    assert_eq!(
        std::fs::read_to_string(repo.path().join("src/alpha/lib.txt")).unwrap(),
        "v2-from-board\n"
    );

    // Step 2 outbound LLM request received `board_updates` containing lead's `@worker-1` brief!
    let second_body = &wt_reqs.lock().unwrap()[1].2;
    assert!(
        second_body.contains("board_updates") && second_body.contains("v2-from-board"),
        "expected board_updates in Step 2 request: {second_body}"
    );

    // Active claims were released and finish summary was posted to board.jsonl!
    let claims_out = afc_bin()
        .args(["board", "claims", "--board", board_str, "--json"])
        .output()
        .unwrap();
    let active_claims: serde_json::Value = serde_json::from_slice(&claims_out.stdout).unwrap();
    assert!(active_claims.as_array().unwrap().is_empty());

    let read_all = afc_bin()
        .args(["board", "read", "--board", board_str, "--json"])
        .output()
        .unwrap();
    let posts: serde_json::Value = serde_json::from_slice(&read_all.stdout).unwrap();
    assert!(
        posts
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["author"] == "worker-1" && p["kind"] == "finish")
    );

    // The parent is now dirty relative to HEAD. Fail closed on both a conflicting
    // patch and a proposal with an unreported out-of-scope symlink.
    for (extra, expected) in [
        ("", "failed to apply worktree patch"),
        (" && ln -s src node_modules", "slice scope violation"),
    ] {
        let output = tempfile::tempdir().unwrap();
        let mut turn: serde_json::Value = serde_json::from_str(&wt_step1).unwrap();
        turn["output"][0]["arguments"] = serde_json::json!({
            "command": format!("echo v3 > src/alpha/lib.txt{extra}")
        })
        .to_string()
        .into();
        let (base, _, handle) = spawn_local_http_server(vec![
            ("200 OK".into(), turn.to_string()),
            ("200 OK".into(), wt_step2.clone()),
        ]);
        let failed = afc_bin()
            .env("OPENAI_API_KEY", "synthetic-key")
            .args(["run", "--no-keychain", "-m", "gpt-6-astra", "-C"])
            .arg(repo.path())
            .args([
                "--worktree",
                "--allow-path",
                "src/alpha/**",
                "--board",
                board_str,
                "--as",
                "worker-1",
                "--output-dir",
            ])
            .arg(output.path())
            .args([
                "--endpoint",
                &format!("{base}/v1/responses"),
                "-yq",
                "upgrade alpha",
            ])
            .output()
            .unwrap();
        handle.join().unwrap();
        assert!(!failed.status.success());
        assert!(String::from_utf8_lossy(&failed.stderr).contains(expected));
        assert_eq!(
            std::fs::read_to_string(repo.path().join("src/alpha/lib.txt")).unwrap(),
            "v2-from-board\n"
        );
        assert!(std::fs::symlink_metadata(repo.path().join("node_modules")).is_err());

        let snapshot = std::fs::read_dir(output.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "json"))
            .unwrap();
        let inspection = afc_bin()
            .arg("inspect")
            .arg(snapshot)
            .arg("-q")
            .output()
            .unwrap();
        let summary = String::from_utf8_lossy(&inspection.stdout);
        assert!(
            summary.contains("Failed") && summary.contains(expected),
            "{summary}"
        );
        assert!(!summary.contains("checked file"));
    }
}
