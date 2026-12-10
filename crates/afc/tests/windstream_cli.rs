use std::process::Command;
use std::sync::{Arc, Mutex};

use afc::adapters::gateway::{GatewayTurnRequest, GatewayTurnResponse};
use afc::{
    CharterReceiptRef, CharterSpec, CodeToolCall, ExecGatewayRequest, ExecGatewayResponse,
    FinishPayload, ReasoningEffort, RunState, RunStatus, StopReason, TokenUsage, TurnItem,
};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct CapturedRequest {
    method: String,
    path: String,
    headers: String,
    body: Vec<u8>,
}

impl CapturedRequest {
    fn header(&self, name: &str) -> Option<String> {
        self.headers.lines().find_map(|line| {
            let (k, v) = line.split_once(':')?;
            if k.trim().eq_ignore_ascii_case(name) {
                Some(v.trim().to_string())
            } else {
                None
            }
        })
    }
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> CapturedRequest {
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
    let request_line = headers_str.lines().next().expect("HTTP request line");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();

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
    CapturedRequest {
        method,
        path,
        headers: headers_str,
        body: buf[split_at..split_at + content_len].to_vec(),
    }
}

async fn write_json_response(
    stream: &mut tokio::net::TcpStream,
    status: u16,
    reason: &str,
    extra_headers: &[(&str, &str)],
    payload: &serde_json::Value,
) {
    let body = serde_json::to_vec(payload).unwrap();
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(&body).await.unwrap();
    stream.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn afc_run_windstream_auto_selects_and_seals_unified_run_and_sandbox_receipts() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback gateway");
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    let api_key = ["ws_", "test_account_secret_0123456789"].concat();
    let run_token = ["ws_run_", "test_run_payload_01.sig_run_secret_99"].concat();
    let exec_token = ["ws_exec_", "test_exec_payload_01.sig_exec_secret_88"].concat();

    let server_charter = CharterSpec {
        id: "server-governed-charter".to_string(),
        revision: "1.2.0".to_string(),
        identity: "Server-governed coding assistant.".to_string(),
        principles: vec!["Verify concrete output before finishing.".to_string()],
        traits: Default::default(),
        coding_guidance: vec!["Stay within workspace.".to_string()],
        allowed_models: vec!["openai/gpt-6.1-sol".to_string()],
        metadata: Default::default(),
    };
    let charter_receipt = server_charter.receipt();

    let call_order: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let order_clone = Arc::clone(&call_order);

    let api_key_srv = api_key.clone();
    let run_token_srv = run_token.clone();
    let exec_token_srv = exec_token.clone();
    let base_url_srv = base_url.clone();

    let server_task = tokio::spawn(async move {
        let mut turn_count = 0usize;
        // Expected 7 requests:
        // 1. POST /v1/runs
        // 2. POST /v1/exec/leases
        // 3. POST /v1/turns (turn 1 -> exec)
        // 4. POST /v1/exec/leases/exlease_test_01/exec
        // 5. POST /v1/turns (turn 2, max_steps=2 -> FinishOnly tools=[finish] -> finish)
        // 6. POST /v1/exec/leases/exlease_test_01/teardown (BEFORE /complete!)
        // 7. POST /v1/runs/airun_test_01/complete
        for _ in 0..7usize {
            let (mut stream, _) = listener.accept().await.expect("accept connection");
            let req = read_http_request(&mut stream).await;
            assert_eq!(req.method, "POST");
            assert_eq!(
                req.header("x-windstream-organization").as_deref(),
                Some("org_acme_test"),
                "every request must forward WINDSTREAM_ORG header on {}",
                req.path
            );
            order_clone.lock().unwrap().push(req.path.clone());

            match req.path.as_str() {
                "/v1/runs" => {
                    assert_eq!(
                        req.header("authorization").as_deref(),
                        Some(format!("Bearer {api_key_srv}").as_str())
                    );
                    assert!(req.header("idempotency-key").is_some());
                    let payload: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                    assert_eq!(payload["session_id"], "sess-ws-e2e-1");
                    assert_eq!(payload["workload_id"], "wl-ws-e2e-1");
                    assert_eq!(payload["model"], "openai/gpt-6.1-sol");
                    assert_eq!(payload["max_steps"], 2);
                    assert_eq!(payload["max_output_tokens"], 8192);

                    write_json_response(
                        &mut stream,
                        201,
                        "Created",
                        &[(
                            "X-WS-Account-Alert",
                            "[\"Low prepaid credit balance ($0.45 remaining)\"]",
                        )],
                        &json!({
                            "run_id": "airun_test_01",
                            "run_token": run_token_srv,
                            "session_id": "sess-ws-e2e-1",
                            "turns_endpoint": format!("{base_url_srv}/v1/turns"),
                            "complete_endpoint": format!("{base_url_srv}/v1/runs/airun_test_01/complete"),
                            "charter_receipt": {
                                "id": charter_receipt.id,
                                "revision": charter_receipt.revision,
                                "sha256": charter_receipt.sha256,
                            }
                        }),
                    )
                    .await;
                }
                "/v1/exec/leases" => {
                    assert_eq!(
                        req.header("authorization").as_deref(),
                        Some(format!("Bearer {api_key_srv}").as_str())
                    );
                    assert!(req.header("idempotency-key").is_some());
                    let payload: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                    assert_eq!(payload["surface"], "sandbox");
                    assert_eq!(payload["ai_gateway_run_id"], "airun_test_01");
                    assert_eq!(payload["workload_id"], "wl-ws-e2e-1");
                    assert_eq!(payload["provider"], "smolmachines");

                    write_json_response(
                        &mut stream,
                        201,
                        "Created",
                        &[],
                        &json!({
                            "lease_id": "exlease_test_01",
                            "exec_token": exec_token_srv,
                            "afc_exec_endpoint": format!("{base_url_srv}/v1/exec/leases/exlease_test_01/exec"),
                            "afc_teardown_endpoint": format!("{base_url_srv}/v1/exec/leases/exlease_test_01/teardown"),
                            "provider": "smolmachines"
                        }),
                    )
                    .await;
                }
                "/v1/turns" => {
                    turn_count += 1;
                    assert_eq!(
                        req.header("authorization").as_deref(),
                        Some(format!("Bearer {run_token_srv}").as_str())
                    );
                    let turn_req: GatewayTurnRequest =
                        serde_json::from_slice(&req.body).expect("valid GatewayTurnRequest");
                    assert_eq!(turn_req.session_id, "sess-ws-e2e-1");
                    assert_eq!(turn_req.model, "openai/gpt-6.1-sol");
                    assert_eq!(turn_req.reasoning_effort, Some(ReasoningEffort::High));
                    assert!(
                        turn_req.channels.charter.is_none(),
                        "ServerResolved mode must omit channels.charter"
                    );
                    assert!(
                        turn_req.tool_choice.is_none(),
                        "run-lease turns must encode FinishOnly via tools=[finish], never unknown tool_choice"
                    );

                    let items = if turn_count == 1 {
                        assert!(turn_req.tools.is_none());
                        vec![TurnItem::ToolCall {
                            call_id: "call_1".to_string(),
                            tool: CodeToolCall::Exec {
                                command: "cargo test --workspace".to_string(),
                                timeout_secs: Some(30),
                            },
                        }]
                    } else {
                        let tools = turn_req
                            .tools
                            .as_ref()
                            .expect("final turn must narrow tools to [finish]");
                        assert_eq!(tools.len(), 1);
                        assert_eq!(tools[0]["name"], "finish");
                        vec![TurnItem::ToolCall {
                            call_id: "call_2".to_string(),
                            tool: CodeToolCall::Finish(FinishPayload {
                                summary: format!(
                                    "All tests green in sandbox (tok={run_token_srv})"
                                ),
                                verification:
                                    "Ran cargo test --workspace inside remote sandbox (exit 0)."
                                        .to_string(),
                                changed_files: vec![],
                            }),
                        }]
                    };

                    let resp = GatewayTurnResponse {
                        contract_version: "afc.code.turn.v1".to_string(),
                        model: "openai/gpt-6.1-sol".to_string(),
                        confirmed_model: Some("gpt-6.1-sol-2026-08-15".to_string()),
                        provider: "openai".to_string(),
                        stop_reason: StopReason::Completed,
                        items,
                        usage: Some(TokenUsage {
                            input_tokens: 400,
                            output_tokens: 90,
                            total_tokens: Some(490),
                            cached_input_tokens: Some(100),
                            reasoning_tokens: Some(25),
                        }),
                        request_id: format!("req_turn_{turn_count}"),
                        charter_receipt: CharterReceiptRef {
                            id: charter_receipt.id.clone(),
                            revision: charter_receipt.revision.clone(),
                            sha256: Some(charter_receipt.sha256.clone()),
                        },
                    };
                    let val = serde_json::to_value(&resp).unwrap();
                    write_json_response(&mut stream, 200, "OK", &[], &val).await;
                }
                "/v1/exec/leases/exlease_test_01/exec" => {
                    assert_eq!(
                        req.header("authorization").as_deref(),
                        Some(format!("Bearer {exec_token_srv}").as_str())
                    );
                    let exec_req: ExecGatewayRequest =
                        serde_json::from_slice(&req.body).expect("valid ExecGatewayRequest");
                    assert_eq!(exec_req.contract_version, "afc.exec.v1");
                    assert_eq!(exec_req.command, "cargo test --workspace");
                    assert_eq!(exec_req.cwd, ".");

                    let exec_resp = ExecGatewayResponse {
                        contract_version: "afc.exec.v1".to_string(),
                        output: format!(
                            "test result: ok. 12 passed; 0 failed (env_leak={api_key_srv} exec_leak={exec_token_srv})\n"
                        ),
                        exit_code: 0,
                        timed_out: false,
                    };
                    write_json_response(
                        &mut stream,
                        200,
                        "OK",
                        &[],
                        &serde_json::to_value(&exec_resp).unwrap(),
                    )
                    .await;
                }
                "/v1/exec/leases/exlease_test_01/teardown" => {
                    assert_eq!(
                        req.header("authorization").as_deref(),
                        Some(format!("Bearer {exec_token_srv}").as_str())
                    );
                    let body_val: serde_json::Value =
                        serde_json::from_slice(&req.body).expect("valid teardown JSON body");
                    assert_eq!(body_val["close_reason"], "client_teardown");
                    write_json_response(&mut stream, 200, "OK", &[], &json!({ "destroyed": true }))
                        .await;
                }
                "/v1/runs/airun_test_01/complete" => {
                    assert_eq!(
                        req.header("authorization").as_deref(),
                        Some(format!("Bearer {api_key_srv}").as_str())
                    );
                    let complete_body: serde_json::Value =
                        serde_json::from_slice(&req.body).unwrap();
                    assert_eq!(complete_body["state"], "completed");
                    assert_eq!(complete_body["close_reason"], "completed");

                    write_json_response(
                        &mut stream,
                        200,
                        "OK",
                        &[],
                        &json!({
                            "receipt_version": "1.0",
                            "run_id": "airun_test_01",
                            "session_id": "sess-ws-e2e-1",
                            "workload_id": "wl-ws-e2e-1",
                            "state": "completed",
                            "line_items": {
                                "model": {
                                    "turns": 2,
                                    "surcharge": { "units": "3000", "usd": "$0.0025" },
                                    "total": { "units": "18000", "usd": "$0.0150" }
                                },
                                "execution": {
                                    "leases": 1,
                                    "operations": 1,
                                    "providers": ["smolmachines"],
                                    "total": { "units": "33000", "usd": "$0.0275" }
                                }
                            },
                            "total_settled": { "units": "51000", "usd": "$0.0425" },
                            "receipt_sha256": "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
                            "signature": {
                                "alg": "Ed25519",
                                "kid": "receipt-test-2026-12",
                                "sig": "c2lnbmVkLWVkMjU1MTktcmVjZWlwdC1ieXRlcw=="
                            }
                        }),
                    )
                    .await;
                }
                other => panic!("unexpected HTTP request path: {other}"),
            }
        }
    });

    let workspace = tempfile::tempdir().expect("tempdir");
    let out_dir = tempfile::tempdir().expect("output tempdir");
    let ws_path = workspace.path().to_path_buf();
    let out_path = out_dir.path().to_path_buf();
    let bin = env!("CARGO_BIN_EXE_afc").to_string();
    let api_key_env = api_key.clone();

    let output = tokio::task::spawn_blocking(move || {
        Command::new(bin)
            .args([
                "run",
                "-m",
                "openai/gpt-6.1-sol-high",
                "--sandbox",
                "--sandbox-provider",
                "smolmachines",
                "--max-steps",
                "2",
                "--session-id",
                "sess-ws-e2e-1",
                "--output-dir",
            ])
            .arg(&out_path)
            .args(["--no-keychain", "-y", "--json", "-C"])
            .arg(&ws_path)
            .arg("Run cargo test --workspace inside the managed sandbox")
            .env("WINDSTREAM_API_KEY", api_key_env)
            .env("WINDSTREAM_BASE_URL", &base_url)
            .env("WINDSTREAM_ORG", "org_acme_test")
            .env("AFC_WORKLOAD_ID", "wl-ws-e2e-1")
            .env_remove("AFC_PROVIDER")
            .env_remove("AFC_GATEWAY_URL")
            .env_remove("AFC_ENDPOINT")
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

    // 1. Verify strict teardown-before-complete ordering!
    let recorded_order = call_order.lock().unwrap().clone();
    assert_eq!(
        recorded_order,
        vec![
            "/v1/runs",
            "/v1/exec/leases",
            "/v1/turns",
            "/v1/exec/leases/exlease_test_01/exec",
            "/v1/turns",
            "/v1/exec/leases/exlease_test_01/teardown",
            "/v1/runs/airun_test_01/complete",
        ]
    );

    // 2. Verify X-WS-Account-Alert surfaced as non-fatal stderr notice.
    assert!(
        stderr.contains("notice: Low prepaid credit balance ($0.45 remaining)"),
        "expected X-WS-Account-Alert notice on stderr, got: {stderr}"
    );

    // 3. Verify RunState JSON carries dated confirmed_model receipt and sealed Ed25519 RunReceipt.
    let state: RunState = serde_json::from_str(&stdout).expect("valid RunState JSON on stdout");
    assert_eq!(state.id, "airun_test_01");
    assert_eq!(state.status, RunStatus::Completed);
    assert_eq!(state.receipts.len(), 2);
    assert_eq!(state.receipts[0].model, "gpt-6.1-sol-2026-08-15");

    let run_receipt = state.run_receipt.expect("Ed25519 RunReceipt attached");
    assert_eq!(run_receipt["session_id"], "sess-ws-e2e-1");
    assert_eq!(run_receipt["line_items"]["model"]["turns"], 2);
    assert_eq!(run_receipt["line_items"]["execution"]["leases"], 1);
    assert_eq!(run_receipt["signature"]["alg"], "Ed25519");

    // 4. Verify persisted snapshot on disk also preserves signed RunReceipt intact.
    let saved_json =
        std::fs::read_to_string(out_dir.path().join("airun_test_01.json")).expect("saved snapshot");
    let saved_state: RunState = serde_json::from_str(&saved_json).unwrap();
    let saved_receipt = saved_state.run_receipt.expect("saved run_receipt");
    assert_eq!(saved_receipt["session_id"], "sess-ws-e2e-1");
    assert_eq!(
        saved_receipt["signature"]["sig"],
        "c2lnbmVkLWVkMjU1MTktcmVjZWlwdC1ieXRlcw=="
    );

    // 5. Verify zero credential/lease token leakage across stdout, stderr, and persisted snapshot.
    for secret_tail in [
        "account_secret_0123456789",
        "sig_run_secret_99",
        "sig_exec_secret_88",
    ] {
        assert!(
            !stdout.contains(secret_tail)
                && !stderr.contains(secret_tail)
                && !saved_json.contains(secret_tail),
            "secret tail '{secret_tail}' leaked!"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn afc_run_generic_gateway_url_shares_lease_engine_and_settles_aborted_on_model_mismatch() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback gateway");
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let gw_token = "gw_test_shared_lease_token_998877";
    let run_token = ["ws_run_", "test_abort_payload.sig_abort_11"].concat();

    let settled_body: Arc<Mutex<Option<serde_json::Value>>> = Arc::new(Mutex::new(None));
    let settled_clone = Arc::clone(&settled_body);
    let base_url_srv = base_url.clone();
    let run_token_srv = run_token.clone();

    let server_task = tokio::spawn(async move {
        for _ in 0..3usize {
            let (mut stream, _) = listener.accept().await.expect("accept connection");
            let req = read_http_request(&mut stream).await;
            match req.path.as_str() {
                "/v1/runs" => {
                    assert_eq!(
                        req.header("authorization").as_deref(),
                        Some(format!("Bearer {gw_token}").as_str())
                    );
                    write_json_response(
                        &mut stream,
                        201,
                        "Created",
                        &[],
                        &json!({
                            "run_id": "airun_abort_01",
                            "run_token": run_token_srv,
                            "session_id": "sess-abort-1",
                            "turns_endpoint": format!("{base_url_srv}/v1/turns"),
                            "complete_endpoint": format!("{base_url_srv}/v1/runs/airun_abort_01/complete"),
                        }),
                    )
                    .await;
                }
                "/v1/turns" => {
                    // Return an unauthorized cross-tier substitution (`claude-haiku-5-5-20260514`
                    // instead of requested `anthropic/claude-sonnet-5-5`) -> must fail closed!
                    let resp = GatewayTurnResponse {
                        contract_version: "afc.code.turn.v1".to_string(),
                        model: "anthropic/claude-sonnet-5-5".to_string(),
                        confirmed_model: Some("claude-haiku-5-5-20260514".to_string()),
                        provider: "anthropic".to_string(),
                        stop_reason: StopReason::Completed,
                        items: vec![TurnItem::ToolCall {
                            call_id: "call_1".to_string(),
                            tool: CodeToolCall::Finish(FinishPayload {
                                summary: "done".to_string(),
                                verification: "checked".to_string(),
                                changed_files: vec![],
                            }),
                        }],
                        usage: None,
                        request_id: "req_bad_model".to_string(),
                        charter_receipt: CharterReceiptRef {
                            id: "srv-charter".to_string(),
                            revision: "1.0.0".to_string(),
                            sha256: Some(
                                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                                    .to_string(),
                            ),
                        },
                    };
                    write_json_response(
                        &mut stream,
                        200,
                        "OK",
                        &[],
                        &serde_json::to_value(&resp).unwrap(),
                    )
                    .await;
                }
                "/v1/runs/airun_abort_01/complete" => {
                    let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                    *settled_clone.lock().unwrap() = Some(body);
                    write_json_response(
                        &mut stream,
                        200,
                        "OK",
                        &[],
                        &json!({
                            "receipt_version": "1.0",
                            "run_id": "airun_abort_01",
                            "state": "aborted"
                        }),
                    )
                    .await;
                }
                other => panic!("unexpected path: {other}"),
            }
        }
    });

    let workspace = tempfile::tempdir().expect("tempdir");
    let ws_path = workspace.path().to_path_buf();
    let bin = env!("CARGO_BIN_EXE_afc").to_string();

    let output = tokio::task::spawn_blocking(move || {
        Command::new(bin)
            .args([
                "run",
                "-m",
                "anthropic/claude-sonnet-5-5",
                "--retries",
                "0",
                "--session-id",
                "sess-abort-1",
                "--no-keychain",
                "-yq",
                "-C",
            ])
            .arg(&ws_path)
            .arg("Check model mismatch settlement")
            .env("AFC_GATEWAY_URL", &base_url)
            .env("AFC_GATEWAY_TOKEN", gw_token)
            .env_remove("WINDSTREAM_API_KEY")
            .env_remove("AFC_PROVIDER")
            .env_remove("AFC_ENDPOINT")
            .output()
            .expect("spawn afc binary")
    })
    .await
    .unwrap();

    server_task.await.unwrap();

    assert!(
        !output.status.success(),
        "expected model mismatch failure, got success"
    );
    let settled = settled_body
        .lock()
        .unwrap()
        .clone()
        .expect("run lease must settle as aborted even on turn error");
    assert_eq!(settled["state"], "aborted");
    assert_eq!(settled["close_reason"], "failed");
}
