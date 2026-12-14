use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use afc_adapters::{
    BoxFuture, EXEC_CONTRACT_VERSION, EndpointPolicy, ExecGateway, ExecGatewayConfig,
    ExecGatewayRequest, ExecGatewayResponse, HttpRequest, HttpResponse, HttpTransport,
    TransportError,
};
use afc_core::{AfcError, CommandExecutor, SecretRedactor};

struct RecordingTransport {
    requests: Mutex<Vec<HttpRequest>>,
    responses: Mutex<VecDeque<Result<HttpResponse, TransportError>>>,
}

impl RecordingTransport {
    fn new(responses: Vec<Result<HttpResponse, TransportError>>) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(responses.into()),
        })
    }

    fn requests(&self) -> Vec<HttpRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl HttpTransport for RecordingTransport {
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, TransportError>> {
        self.requests.lock().unwrap().push(request);
        let next = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| {
                Err(TransportError::Network {
                    retryable: false,
                    message: "no scripted response".into(),
                })
            });
        Box::pin(async move { next })
    }
}

fn ok_json(body: serde_json::Value) -> Result<HttpResponse, TransportError> {
    Ok(HttpResponse {
        status: 200,
        headers: BTreeMap::new(),
        body: serde_json::to_vec(&body).unwrap(),
    })
}

#[tokio::test]
async fn exec_gateway_sends_v1_contract_header_auth_redacts_and_tears_down_idempotently() {
    let transport = RecordingTransport::new(vec![
        ok_json(serde_json::json!({
            "contract_version": EXEC_CONTRACT_VERSION,
            "output": "ok token=exec-secret-999 host=openai-secret-111",
            "exit_code": 0,
            "timed_out": false
        })),
        ok_json(serde_json::json!({
            "contract_version": EXEC_CONTRACT_VERSION,
            "output": "timed out",
            "exit_code": 124,
            "timed_out": true
        })),
        ok_json(serde_json::json!({ "destroyed": true })),
    ]);

    let redactor = SecretRedactor::with_secrets(["openai-secret-111"]);
    let cfg = ExecGatewayConfig::new(
        "https://exec.example.test/v1/exec",
        EndpointPolicy::https_hosts(["exec.example.test"]),
        "/workspace",
    )
    .with_bearer_token("exec-secret-999")
    .with_teardown_delete("https://exec.example.test/v1/sessions/s1")
    .with_timeout(Duration::from_secs(30))
    .with_max_timeout(Duration::from_secs(120))
    .with_redactor(redactor);

    let gw = ExecGateway::with_transport(cfg, transport.clone()).unwrap();

    // Execute with model-requested timeout bounded by max_timeout (500s clamped to 120s).
    let obs = gw
        .execute_with_timeout("cargo test", Some(500))
        .await
        .unwrap();
    assert_eq!(obs.exit_code, 0);
    assert!(!obs.timed_out);
    assert!(obs.output.contains("[REDACTED]"));
    assert!(!obs.output.contains("exec-secret-999"));
    assert!(!obs.output.contains("openai-secret-111"));

    // Timeout mapping preserves timed_out = true.
    let to_obs = gw.execute("sleep 99").await.unwrap();
    assert_eq!(to_obs.exit_code, 124);
    assert!(to_obs.timed_out);

    // Teardown is idempotent: second call does not send another HTTP request.
    gw.teardown().await.unwrap();
    gw.teardown().await.unwrap();

    let reqs = transport.requests();
    assert_eq!(reqs.len(), 3);

    // Verify first request wire contract and header-only auth.
    assert_eq!(reqs[0].method, "POST");
    assert_eq!(reqs[0].url, "https://exec.example.test/v1/exec");
    assert_eq!(
        reqs[0].headers.get("authorization").map(String::as_str),
        Some("Bearer exec-secret-999")
    );
    let parsed: ExecGatewayRequest = serde_json::from_slice(&reqs[0].body).unwrap();
    assert_eq!(parsed.contract_version, EXEC_CONTRACT_VERSION);
    assert_eq!(parsed.command, "cargo test");
    assert_eq!(parsed.cwd, "/workspace");
    assert_eq!(parsed.timeout_ms, 120_000);

    // Verify default timeout on second request.
    let parsed2: ExecGatewayRequest = serde_json::from_slice(&reqs[1].body).unwrap();
    assert_eq!(parsed2.timeout_ms, 30_000);

    // Verify DELETE teardown request with bearer auth.
    assert_eq!(reqs[2].method, "DELETE");
    assert_eq!(reqs[2].url, "https://exec.example.test/v1/sessions/s1");
    assert_eq!(
        reqs[2].headers.get("authorization").map(String::as_str),
        Some("Bearer exec-secret-999")
    );
}

#[tokio::test]
async fn exec_gateway_rejects_bad_endpoints_http_errors_and_version_mismatch() {
    // Rejects query string secret and non-HTTPS remote host at construction.
    let bad_query = ExecGatewayConfig::new(
        "https://exec.example.test/v1/exec?token=leak",
        EndpointPolicy::https_hosts(["exec.example.test"]),
        "/workspace",
    );
    assert!(matches!(
        ExecGateway::with_transport(bad_query, RecordingTransport::new(vec![])),
        Err(AfcError::InvalidProtocol(_))
    ));

    let bad_http = ExecGatewayConfig::new(
        "http://exec.example.test/v1/exec",
        EndpointPolicy::https_hosts(["exec.example.test"]),
        "/workspace",
    );
    assert!(matches!(
        ExecGateway::with_transport(bad_http, RecordingTransport::new(vec![])),
        Err(AfcError::InvalidProtocol(_))
    ));

    // Non-2xx status redacts secret in error message.
    let transport = RecordingTransport::new(vec![
        Ok(HttpResponse {
            status: 502,
            headers: BTreeMap::new(),
            body: b"upstream failed for secret-tok-77".to_vec(),
        }),
        ok_json(
            serde_json::to_value(ExecGatewayResponse {
                contract_version: "afc.exec.v999".to_string(),
                output: "nope".to_string(),
                exit_code: 0,
                timed_out: false,
            })
            .unwrap(),
        ),
    ]);
    let cfg = ExecGatewayConfig::new(
        "http://127.0.0.1:8080/exec",
        EndpointPolicy::localhost_only(),
        "/workspace",
    )
    .with_bearer_token("secret-tok-77");
    let gw = ExecGateway::with_transport(cfg, transport).unwrap();

    let err = gw.execute("echo hi").await.unwrap_err();
    match err {
        AfcError::Execution(message) => {
            assert!(message.contains("HTTP 502"), "{message}");
            assert!(!message.contains("secret-tok-77"));
            assert!(message.contains("[REDACTED]"));
        }
        other => panic!("expected Execution error, got {other:?}"),
    }

    let err = gw.execute("echo hi").await.unwrap_err();
    assert!(matches!(err, AfcError::InvalidProtocol(_)));

    // NUL byte rejected as recoverable observation before touching HTTP transport.
    let obs = gw.execute("echo a\0b").await.unwrap();
    assert_eq!(obs.exit_code, 1);
    assert!(!obs.timed_out);
}

#[tokio::test]
async fn exec_gateway_redacts_debug_transport_and_version_errors_and_surfaces_teardown_failures() {
    let secret = "exec-canary-secret-8822";
    let cfg = ExecGatewayConfig::new(
        "http://127.0.0.1:8080/exec",
        EndpointPolicy::localhost_only(),
        "/workspace",
    )
    .with_bearer_token(secret)
    .with_teardown_post("http://127.0.0.1:8080/teardown");

    // Debug output must never leak bearer_token.
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains(secret), "Debug leaked bearer_token: {dbg}");
    assert!(dbg.contains("[REDACTED]"), "{dbg}");

    let transport = RecordingTransport::new(vec![
        // 1. Server-controlled contract_version echoing secret.
        ok_json(
            serde_json::to_value(ExecGatewayResponse {
                contract_version: format!("bad-{secret}"),
                output: "x".into(),
                exit_code: 0,
                timed_out: false,
            })
            .unwrap(),
        ),
        // 2. Transport error containing secret.
        Err(TransportError::Network {
            retryable: true,
            message: format!("proxy refused {secret}"),
        }),
        // 3. Teardown HTTP 500 containing secret.
        Ok(HttpResponse {
            status: 500,
            headers: BTreeMap::new(),
            body: format!("boom {secret}").into_bytes(),
        }),
        // 4. Teardown returning destroyed: false.
        ok_json(serde_json::json!({ "destroyed": false })),
    ]);

    let gw = ExecGateway::with_transport(cfg, transport).unwrap();

    let err1 = gw.execute("echo 1").await.unwrap_err().to_string();
    assert!(
        !err1.contains(secret),
        "version error leaked secret: {err1}"
    );
    assert!(err1.contains("[REDACTED]"), "{err1}");

    let err2 = gw.execute("echo 2").await.unwrap_err().to_string();
    assert!(
        !err2.contains(secret),
        "transport error leaked secret: {err2}"
    );
    assert!(err2.contains("[REDACTED]"), "{err2}");

    let td_err1 = gw.teardown().await.unwrap_err().to_string();
    assert!(
        !td_err1.contains(secret),
        "teardown 500 leaked secret: {td_err1}"
    );
    assert!(td_err1.contains("HTTP 500"), "{td_err1}");

    let td_err2 = gw.teardown().await.unwrap_err().to_string();
    assert!(td_err2.contains("destroyed=false"), "{td_err2}");
}

#[tokio::test]
async fn exec_gateway_maps_402_budget_exceeded_with_billing_url() {
    let transport = RecordingTransport::new(vec![Ok(HttpResponse {
        status: 402,
        headers: BTreeMap::new(),
        body: serde_json::to_vec(&serde_json::json!({
            "error": "budget_exceeded",
            "message": "Execution lease exceeded reserved credit ceiling ($0.50)",
            "billing_url": "https://billing.example.test/org/billing"
        }))
        .unwrap(),
    })]);

    let cfg = ExecGatewayConfig::new(
        "https://exec.example.test/v1/exec",
        EndpointPolicy::https_hosts(["exec.example.test"]),
        ".",
    )
    .with_bearer_token("exec-tok-402");
    let gw = ExecGateway::with_transport(cfg, transport).unwrap();

    let err = gw.execute("cargo test").await.unwrap_err();
    assert!(
        matches!(
            err,
            AfcError::BudgetExceeded { ref message, .. }
                if message.contains("Execution lease exceeded reserved credit ceiling")
                    && message.contains("https://billing.example.test/org/billing")
        ),
        "expected BudgetExceeded with billing_url, got: {err:?}"
    );
}
