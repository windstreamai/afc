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
            &format!("lmstudio/{MODEL}"),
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
        assert!(records.iter().all(|r| r["run_id"] == id));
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
                || err.contains("invalid LM Studio adapter configuration")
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
