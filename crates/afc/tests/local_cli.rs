use std::process::Command;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const MODEL: &str = "example/local-coder-high";

async fn request(stream: &mut tokio::net::TcpStream) -> (String, Value) {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    let split = loop {
        let n = stream.read(&mut chunk).await.unwrap();
        assert!(n > 0);
        bytes.extend_from_slice(&chunk[..n]);
        if let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers = String::from_utf8(bytes[..split].to_vec()).unwrap();
    let len: usize = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().unwrap())
        })
        .unwrap();
    while bytes.len() < split + len {
        let n = stream.read(&mut chunk).await.unwrap();
        assert!(n > 0);
        bytes.extend_from_slice(&chunk[..n]);
    }
    (
        headers,
        serde_json::from_slice(&bytes[split..split + len]).unwrap(),
    )
}

fn bin() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_afc"));
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        // Explicit local selection must override ambient cloud/gateway defaults.
        .env("OPENAI_API_KEY", "synthetic-cloud-key")
        .env("WINDSTREAM_API_KEY", "synthetic-cloud-key")
        .env("AFC_GATEWAY_URL", "https://gateway.example.test");
    cmd
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_cli_exec_finish_and_rejected_calls_produce_correlated_evidence() {
    for malformed in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1/responses", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(vec![]));
        let captured = requests.clone();
        let token = "synthetic-local-auth-4422";
        let server = tokio::spawn(async move {
            for step in 0..if malformed { 1 } else { 2 } {
                let (mut stream, _) = listener.accept().await.unwrap();
                let (headers, req) = request(&mut stream).await;
                assert!(headers.starts_with("POST /v1/responses "));
                let auth = headers
                    .lines()
                    .find(|s| s.to_ascii_lowercase().starts_with("authorization:"));
                if malformed {
                    assert!(auth.is_some_and(|s| s.ends_with(token)));
                } else {
                    assert!(auth.is_none());
                }
                assert_eq!(req["model"], MODEL);
                assert!(req.get("reasoning").is_none());
                assert!(req.get("include").is_none());
                captured.lock().unwrap().push(req);
                let (name, arguments) = if malformed {
                    ("exec", format!("bad JSON {token}"))
                } else if step == 0 {
                    ("exec", json!({"command": "printf 'fixture-ok\\n' > result.txt; cat result.txt", "timeout_secs": 10}).to_string())
                } else {
                    ("finish", json!({"summary": "Created result.txt", "verification": "cat returned fixture-ok", "changed_files": ["result.txt"]}).to_string())
                };
                let body = json!({"id": format!("r-{step}"), "model": MODEL, "status": "completed",
                    "output": [{"type": "function_call", "call_id": format!("c-{step}"), "name": name, "arguments": arguments}],
                    "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}}).to_string();
                stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
        });
        let workspace = tempfile::tempdir().unwrap();
        let runs = tempfile::tempdir().unwrap();
        let mut cmd = bin();
        cmd.args([
            "run",
            "-m",
            &format!(
                "{}{MODEL}",
                if malformed {
                    "lmstudio/"
                } else {
                    "local/lmstudio/"
                }
            ),
            "--endpoint",
            &endpoint,
            "--json",
            "--trace-wire",
            "--max-steps",
            "3",
            "--timeout-secs",
            "5",
            "-y",
            "-C",
        ])
        .arg(workspace.path())
        .arg("--output-dir")
        .arg(runs.path())
        .arg("Write result.txt and verify it");
        cmd.env("OLLAMA_API_TOKEN", "synthetic-other-runtime-token");
        if malformed {
            cmd.env("LM_STUDIO_API_TOKEN", token);
        }
        let output = tokio::task::spawn_blocking(move || cmd.output().unwrap())
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(output.status.success(), !malformed);
        assert!(!String::from_utf8_lossy(&output.stdout).contains(token));
        assert!(!String::from_utf8_lossy(&output.stderr).contains(token));
        let snapshot_path = std::fs::read_dir(runs.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "json"))
            .unwrap();
        let snapshot: Value =
            serde_json::from_slice(&std::fs::read(&snapshot_path).unwrap()).unwrap();
        let id = snapshot["id"].as_str().unwrap();
        assert_eq!(snapshot["model"], MODEL);
        assert_eq!(snapshot["receipts"][0]["provider"], "lmstudio");
        assert_eq!(snapshot["receipts"][0]["usage"]["total_tokens"], 15);
        let trace = std::fs::read_to_string(runs.path().join(format!("{id}.wire.jsonl"))).unwrap();
        assert!(!trace.contains(token));
        let records: Vec<Value> = trace
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(
            records
                .iter()
                .all(|r| r["run_id"] == id && r["runtime"] == "lmstudio")
        );
        let events =
            std::fs::read_to_string(runs.path().join(format!("{id}.events.jsonl"))).unwrap();
        if malformed {
            assert_eq!(snapshot["status"], "failed");
            assert!(!workspace.path().join("result.txt").exists());
            assert_eq!(
                requests.lock().unwrap().len(),
                1,
                "invalid protocol must not retry"
            );
            assert_eq!(
                records.last().unwrap()["data"]["error_code"],
                "invalid_protocol"
            );
            assert!(!events.contains("command_proposed"));
        } else {
            assert_eq!(snapshot["status"], "completed");
            assert_eq!(
                std::fs::read_to_string(workspace.path().join("result.txt")).unwrap(),
                "fixture-ok\n"
            );
            assert_eq!(snapshot["receipts"].as_array().unwrap().len(), 2);
            let requests = requests.lock().unwrap();
            assert!(
                requests[1]["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|i| i["type"] == "function_call_output")
            );
            assert!(events.contains("command_observed"));
        }
    }
}

#[test]
fn local_cli_rejects_unsupported_effort_and_insecure_endpoints_before_inference() {
    for args in [
        vec!["--effort", "high"],
        vec!["--endpoint", "http://100.100.10.20:1234/v1/responses"],
    ] {
        let output = bin()
            .args(["run", "-m", "lmstudio/local-coder"])
            .args(args)
            .arg("task")
            .output()
            .unwrap();
        assert!(!output.status.success());
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(
            err.contains("unsupported reasoning effort")
                || err.contains("invalid local adapter configuration")
        );
    }
    assert!(
        !bin()
            .args(["run", "-m", "lmstudio/local-coder", "--trace-wire", "task"])
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ollama_cli_runs_exec_and_finish_with_native_chat() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/api/chat", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = requests.clone();
    let token = "synthetic-ollama-auth-7733";
    let server = tokio::spawn(async move {
        for step in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (headers, req) = request(&mut stream).await;
            assert!(headers.starts_with("POST /api/chat "));
            assert!(
                headers.lines().any(
                    |line| line.eq_ignore_ascii_case(&format!("authorization: Bearer {token}"))
                )
            );
            assert_eq!(req["model"], "coder:32b");
            assert_eq!(req["stream"], false);
            let messages = req["messages"].as_array().unwrap();
            assert!(messages.iter().filter(|m| m["role"] == "system").count() >= 2);
            if step == 1 {
                assert!(messages.iter().any(|m| {
                    m["role"] == "tool"
                        && m["content"]
                            .as_str()
                            .is_some_and(|s| s.contains("fixture-ok"))
                }));
            }
            captured.lock().unwrap().push(req);
            let (name, arguments) = if step == 0 {
                (
                    "exec",
                    json!({"command": "printf 'fixture-ok\\n' > result.txt; cat result.txt", "timeout_secs": 10}),
                )
            } else {
                (
                    "finish",
                    json!({"summary": "Created result.txt", "verification": "cat returned fixture-ok", "changed_files": ["result.txt"]}),
                )
            };
            let body = json!({"model": "coder:32b", "message": {"role": "assistant", "content": "", "tool_calls": [{"function": {"name": name, "arguments": arguments}}]}, "done": true, "done_reason": "stop", "prompt_eval_count": 10, "eval_count": 5}).to_string();
            stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        }
    });
    let workspace = tempfile::tempdir().unwrap();
    let runs = tempfile::tempdir().unwrap();
    let mut cmd = bin();
    cmd.args([
        "run",
        "-m",
        "local/ollama/coder:32b",
        "--endpoint",
        &endpoint,
        "--json",
        "--trace-wire",
        "--max-steps",
        "3",
        "--timeout-secs",
        "5",
        "-y",
        "-C",
    ])
    .arg(workspace.path())
    .arg("--output-dir")
    .arg(runs.path())
    .arg("Write result.txt and verify it")
    .env("OLLAMA_API_TOKEN", token)
    .env("LM_STUDIO_API_TOKEN", "synthetic-other-runtime-token");
    let output = tokio::task::spawn_blocking(move || cmd.output().unwrap())
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("result.txt")).unwrap(),
        "fixture-ok\n"
    );
    let snapshot_path = std::fs::read_dir(runs.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "json"))
        .unwrap();
    let snapshot: Value = serde_json::from_slice(&std::fs::read(snapshot_path).unwrap()).unwrap();
    assert_eq!(snapshot["model"], "coder:32b");
    assert_eq!(snapshot["status"], "completed");
    assert_eq!(snapshot["receipts"][0]["provider"], "ollama");
    assert_eq!(snapshot["receipts"][0]["usage"]["input_tokens"], 10);
    assert_eq!(snapshot["receipts"][0]["usage"]["output_tokens"], 5);
    let id = snapshot["id"].as_str().unwrap();
    let trace = std::fs::read_to_string(runs.path().join(format!("{id}.wire.jsonl"))).unwrap();
    assert!(!trace.contains(token));
    let records: Vec<Value> = trace
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(!records.is_empty());
    assert!(
        records
            .iter()
            .all(|r| r["run_id"] == id && r["runtime"] == "ollama")
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains(token));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(token));
    assert_eq!(requests.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ollama_runtime_selection_preserves_literal_model_and_rejects_wrong_identity() {
    for use_environment in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/api/chat", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (headers, req) = request(&mut stream).await;
            assert!(headers.starts_with("POST /api/chat "));
            assert!(!headers.to_ascii_lowercase().contains("authorization:"));
            assert_eq!(req["model"], "literal:32b");
            let body = json!({"model": "different:32b", "message": {"role": "assistant", "content": "", "tool_calls": [{"function": {"name": "finish", "arguments": {"summary": "done", "verification": "checked"}}}]}, "done": true, "done_reason": "stop", "prompt_eval_count": 10, "eval_count": 5}).to_string();
            stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        });
        let runs = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut cmd = bin();
        cmd.args([
            "run",
            "--provider",
            "local",
            "-m",
            "literal:32b",
            "--endpoint",
            &endpoint,
            "--json",
            "--timeout-secs",
            "5",
            "-C",
        ])
        .arg(workspace.path())
        .arg("--output-dir")
        .arg(runs.path())
        .arg("task")
        .env("LM_STUDIO_API_TOKEN", "synthetic-other-runtime-token");
        if use_environment {
            cmd.env("AFC_LOCAL_RUNTIME", "ollama");
        } else {
            cmd.args(["--runtime", "ollama"]);
        }
        let output = tokio::task::spawn_blocking(move || cmd.output().unwrap())
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), server)
            .await
            .unwrap()
            .unwrap();
        assert!(!output.status.success());
        let snapshot_path = std::fs::read_dir(runs.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "json"))
            .unwrap();
        let snapshot: Value =
            serde_json::from_slice(&std::fs::read(snapshot_path).unwrap()).unwrap();
        assert_eq!(snapshot["model"], "literal:32b");
        assert_eq!(snapshot["status"], "failed");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ollama_invalid_tool_output_fails_closed_and_records_usage() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/api/chat", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let (_, req) = request(&mut stream).await;
        assert_eq!(req["model"], "coder:32b");
        let body = json!({"model": "coder:32b", "message": {"role": "assistant", "content": "", "tool_calls": [{"function": {"name": "finish", "arguments": {"summary": "done", "verification": ""}}}]}, "done": true, "done_reason": "stop", "prompt_eval_count": 10, "eval_count": 5}).to_string();
        stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    });
    let runs = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut cmd = bin();
    cmd.args([
        "run",
        "-m",
        "local/ollama/coder:32b",
        "--endpoint",
        &endpoint,
        "--json",
        "--trace-wire",
        "--timeout-secs",
        "5",
        "-C",
    ])
    .arg(workspace.path())
    .arg("--output-dir")
    .arg(runs.path())
    .arg("task");
    let output = tokio::task::spawn_blocking(move || cmd.output().unwrap())
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap();
    assert!(!output.status.success());
    let snapshot_path = std::fs::read_dir(runs.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "json"))
        .unwrap();
    let snapshot: Value = serde_json::from_slice(&std::fs::read(snapshot_path).unwrap()).unwrap();
    assert_eq!(snapshot["status"], "failed");
    assert_eq!(snapshot["receipts"][0]["usage"]["input_tokens"], 10);
    assert_eq!(snapshot["receipts"][0]["usage"]["output_tokens"], 5);
    assert!(!workspace.path().join("result.txt").exists());
}
