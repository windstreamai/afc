use std::process::Command;
use std::sync::{Arc, Mutex};

use afc::adapters::gateway::{GatewayTurnRequest, GatewayTurnResponse};
use afc::{
    CharterReceiptRef, CharterSpec, CodeToolCall, FinishPayload, ReasoningEffort, StopReason,
    TokenUsage, TurnItem,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
    let mut buf = Vec::new();
    let mut header_end = None;
    let mut chunk = [0u8; 4096];
    while header_end.is_none() {
        let n = stream.read(&mut chunk).await.expect("read request headers");
        assert!(n > 0, "unexpected EOF reading HTTP headers");
        buf.extend_from_slice(&chunk[..n]);
        header_end = buf.windows(4).position(|w| w == b"\r\n\r\n");
    }
    let split_at = header_end.unwrap() + 4;
    let headers_str = String::from_utf8_lossy(&buf[..split_at]).into_owned();
    let content_len = headers_str
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            if k.trim().eq_ignore_ascii_case("content-length") {
                v.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    while buf.len() < split_at + content_len {
        let n = stream.read(&mut chunk).await.expect("read request body");
        assert!(n > 0, "unexpected EOF reading HTTP body");
        buf.extend_from_slice(&chunk[..n]);
    }
    (headers_str, buf[split_at..split_at + content_len].to_vec())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn afc_run_gateway_provider_executes_server_resolved_turns_and_redacts_token() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback gateway");
    let addr = listener.local_addr().unwrap();
    let expected_token = "gw_secret_bearer_token_99887766";

    let server_charter = CharterSpec {
        id: "server-governed-charter".to_string(),
        revision: "1.0.0".to_string(),
        identity: "Server-governed coding assistant.".to_string(),
        principles: vec!["Verify concrete output before finishing.".to_string()],
        traits: Default::default(),
        coding_guidance: vec!["Stay within workspace.".to_string()],
        allowed_models: vec!["openai/gpt-6.1-sol".to_string()],
        metadata: Default::default(),
    };
    let receipt = server_charter.receipt();
    let observed_requests: Arc<Mutex<Vec<GatewayTurnRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let observed_clone = Arc::clone(&observed_requests);

    let server_task = tokio::spawn(async move {
        for turn_idx in 0..2usize {
            let (mut stream, _) = listener.accept().await.expect("accept turn connection");
            let (headers, body) = read_http_request(&mut stream).await;
            let auth_line = headers
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                .expect("Authorization header required");
            assert_eq!(
                auth_line.split_once(':').unwrap().1.trim(),
                format!("Bearer {expected_token}")
            );

            let req: GatewayTurnRequest =
                serde_json::from_slice(&body).expect("valid GatewayTurnRequest JSON");
            assert_eq!(req.contract_version, "afc.code.turn.v1");
            assert_eq!(req.session_id, "session-e2e-42");
            assert_eq!(req.model, "openai/gpt-6.1-sol");
            assert_eq!(req.reasoning_effort, Some(ReasoningEffort::High));
            assert!(
                req.channels.charter.is_none(),
                "ServerResolved gateway turns must omit channels.charter"
            );

            observed_clone.lock().unwrap().push(req);

            let items = if turn_idx == 0 {
                vec![TurnItem::ToolCall {
                    call_id: "call_1".to_string(),
                    tool: CodeToolCall::Exec {
                        command:
                            "printf 'gateway-ok\\n' > gw_ok.txt && printf 'tok=%s\\n' \"$AFC_GATEWAY_TOKEN\""
                                .to_string(),
                        timeout_secs: Some(10),
                    },
                }]
            } else {
                vec![TurnItem::ToolCall {
                    call_id: "call_2".to_string(),
                    tool: CodeToolCall::Finish(FinishPayload {
                        summary: format!("Created gw_ok.txt using token {expected_token}"),
                        verification: "Verified gw_ok.txt contents in workspace.".to_string(),
                        changed_files: vec!["gw_ok.txt".to_string()],
                    }),
                }]
            };

            let resp = GatewayTurnResponse {
                contract_version: "afc.code.turn.v1".to_string(),
                model: "openai/gpt-6.1-sol".to_string(),
                confirmed_model: None,
                provider: "openai".to_string(),
                stop_reason: StopReason::Completed,
                items,
                usage: Some(TokenUsage {
                    input_tokens: 120,
                    output_tokens: 45,
                    total_tokens: Some(165),
                    cached_input_tokens: None,
                    reasoning_tokens: Some(10),
                }),
                request_id: format!("req_{}", turn_idx + 1),
                charter_receipt: CharterReceiptRef {
                    id: receipt.id.clone(),
                    revision: receipt.revision.clone(),
                    sha256: Some(receipt.sha256.clone()),
                },
                billing: None,
            };
            let resp_bytes = serde_json::to_vec(&resp).unwrap();
            let http_resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                resp_bytes.len()
            );
            stream.write_all(http_resp.as_bytes()).await.unwrap();
            stream.write_all(&resp_bytes).await.unwrap();
            stream.shutdown().await.unwrap();
        }
    });

    let workspace = tempfile::tempdir().expect("tempdir");
    let ws_path = workspace.path().to_path_buf();
    let endpoint = format!("http://{addr}/v1/turns");
    let bin = env!("CARGO_BIN_EXE_afc").to_string();

    let output = tokio::task::spawn_blocking(move || {
        Command::new(bin)
            .args([
                "run",
                "--provider",
                "gateway",
                "--endpoint",
                &endpoint,
                "-m",
                "openai/gpt-6.1-sol-high",
                "--session-id",
                "session-e2e-42",
                "--no-keychain",
                "-yq",
                "-C",
            ])
            .arg(&ws_path)
            .arg("Create gw_ok.txt")
            .env("AFC_GATEWAY_TOKEN", expected_token)
            .output()
            .expect("spawn afc binary")
    })
    .await
    .unwrap();

    server_task.await.unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "afc run failed (status={:?}):\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("gw_ok.txt"))
            .unwrap()
            .trim(),
        "gateway-ok"
    );
    assert!(
        !stdout.contains(expected_token) && !stderr.contains(expected_token),
        "gateway bearer token leaked in CLI output:\nstdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stdout.contains("[REDACTED]"),
        "expected redaction in stdout: {stdout}"
    );
    assert_eq!(observed_requests.lock().unwrap().len(), 2);
}
