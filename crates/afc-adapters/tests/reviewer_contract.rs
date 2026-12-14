use afc_adapters::*;
use afc_charter::{CharterSpec, CommandReviewRequest, CommandReviewer, ReviewVerdict};
use afc_core::{AdvisoryReviewer, AdvisoryVerdict, ReasoningEffort, SecretRedactor};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

struct Script {
    requests: Mutex<Vec<HttpRequest>>,
    outcomes: Mutex<VecDeque<Result<HttpResponse, TransportError>>>,
}
impl HttpTransport for Script {
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, TransportError>> {
        self.requests.lock().unwrap().push(request);
        let result = self
            .outcomes
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected request");
        Box::pin(async move { result })
    }
}
fn charter() -> CharterSpec {
    CharterSpec {
        id: "audit".into(),
        revision: "1".into(),
        identity: "Independent testing charter.".into(),
        principles: vec!["Verify changes.".into()],
        traits: BTreeMap::new(),
        coding_guidance: vec![],
        allowed_models: vec![],
        metadata: BTreeMap::new(),
    }
}
fn response(provider: ReviewerProvider, text: &str) -> HttpResponse {
    HttpResponse::json(
        200,
        &match provider {
            ReviewerProvider::Anthropic => {
                json!({"model":"audit-model","stop_reason":"tool_use","content":[{"type":"thinking","thinking":"private","signature":"sig"},{"type":"redacted_thinking","data":"opaque"},{"type":"tool_use","id":"r1","name":"submit_review","input":serde_json::from_str::<Value>(text).unwrap_or(json!(null))}]})
            }
            ReviewerProvider::Openai => {
                json!({"model":"audit-model","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":text}]}]})
            }
            ReviewerProvider::Gemini => {
                json!({"modelVersion":"audit-model","candidates":[{"finishReason":"STOP","content":{"parts":[{"text":text}]}}]})
            }
        },
    )
}
fn setup(
    provider: ReviewerProvider,
    outcomes: Vec<Result<HttpResponse, TransportError>>,
    retries: u32,
) -> (ModelCommandReviewer, Arc<Script>, Arc<Mutex<Vec<Duration>>>) {
    let transport = Arc::new(Script {
        requests: Mutex::new(vec![]),
        outcomes: Mutex::new(outcomes.into()),
    });
    let mut config =
        ModelReviewerConfig::new(provider, "audit-model", "synthetic-auditor-credential");
    config.effort = Some(ReasoningEffort::High);
    config.retries = RetryPolicy::new(retries);
    let delays = Arc::new(Mutex::new(vec![]));
    let recorded = delays.clone();
    let reviewer = ModelCommandReviewer::with_transport(
        config,
        charter(),
        "/workspace",
        SecretRedactor::new(),
        transport.clone(),
    )
    .unwrap()
    .with_sleeper(move |d| {
        recorded.lock().unwrap().push(d);
        Box::pin(async {})
    });
    (reviewer, transport, delays)
}
#[tokio::test]
async fn both_providers_encode_isolated_inputs_and_decode_all_verdicts() {
    for provider in [
        ReviewerProvider::Openai,
        ReviewerProvider::Gemini,
        ReviewerProvider::Anthropic,
    ] {
        for (verdict, expected) in [
            ("allow", ReviewVerdict::Allow),
            ("caution", ReviewVerdict::Caution),
            ("block", ReviewVerdict::Block),
        ] {
            let text = json!({"verdict":verdict,"reason":"Synthetic audit reason"}).to_string();
            let (reviewer, transport, _) = setup(provider, vec![Ok(response(provider, &text))], 0);
            let input = CommandReviewRequest::for_charter(
                "user task",
                "echo proposed",
                Some("/workspace".into()),
                &charter(),
            );
            let review = CommandReviewer::review(&reviewer, &input).await.unwrap();
            assert_eq!(review.verdict, expected);
            assert!(review.advisory);
            assert!(!review.grants_execution_authority());
            let requests = transport.requests.lock().unwrap();
            let req = &requests[0];
            assert!(!req.url.contains('?'));
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let encoded = body.to_string();
            for required in [
                "user task",
                "echo proposed",
                "/workspace",
                "audit",
                "Independent testing charter.",
            ] {
                assert!(encoded.contains(required));
            }
            for forbidden in [
                "encrypted_content",
                "thoughtSignature",
                "AGENTS.md",
                "primary reasoning",
            ] {
                assert!(!encoded.contains(forbidden));
            }
            match provider {
                ReviewerProvider::Anthropic => {
                    assert_eq!(
                        req.header("x-api-key"),
                        Some("synthetic-auditor-credential")
                    );
                    assert_eq!(req.header("anthropic-version"), Some("2023-06-01"));
                    assert!(req.header("authorization").is_none());
                    assert_eq!(body["system"].as_array().unwrap().len(), 2);
                    assert_eq!(body["tool_choice"]["type"], "auto");
                    assert_eq!(body["thinking"]["type"], "adaptive");
                    assert_eq!(body["output_config"]["effort"], "high");
                    assert_eq!(
                        body["tools"][0]["input_schema"]["additionalProperties"],
                        false
                    );
                }
                ReviewerProvider::Openai => {
                    assert_eq!(
                        req.header("authorization"),
                        Some("Bearer synthetic-auditor-credential")
                    );
                    assert_eq!(body["store"], false);
                    assert_eq!(body["reasoning"]["effort"], "high");
                    assert_eq!(body["text"]["format"]["strict"], true);
                    assert!(req.url.ends_with("/v1/responses"));
                }
                ReviewerProvider::Gemini => {
                    assert_eq!(
                        req.header("x-goog-api-key"),
                        Some("synthetic-auditor-credential")
                    );
                    assert!(req.header("authorization").is_none());
                    assert_eq!(
                        body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
                        "HIGH"
                    );
                    assert!(req.url.ends_with("audit-model:generateContent"));
                }
            }
        }
    }
}
fn network(retryable: bool) -> Result<HttpResponse, TransportError> {
    Err(TransportError::Network {
        retryable,
        message: "synthetic-auditor-credential unavailable".into(),
    })
}
#[tokio::test]
async fn retries_only_transient_errors_and_scrubs_exhaustion() {
    let p = ReviewerProvider::Openai;
    let (reviewer, transport, delays) = setup(
        p,
        vec![
            network(true),
            Ok(response(p, r#"{"verdict":"allow","reason":"ok"}"#)),
        ],
        1,
    );
    assert_eq!(
        AdvisoryReviewer::review(&reviewer, "task", "true")
            .await
            .unwrap()
            .verdict,
        AdvisoryVerdict::Allow
    );
    assert_eq!(transport.requests.lock().unwrap().len(), 2);
    assert_eq!(*delays.lock().unwrap(), vec![Duration::from_secs(1)]);
    for retryable in [true, false] {
        let outcomes = if retryable {
            vec![network(true), network(true)]
        } else {
            vec![network(false)]
        };
        let (reviewer, transport, _) = setup(p, outcomes, 1);
        let review = AdvisoryReviewer::review(&reviewer, "task", "true")
            .await
            .unwrap();
        assert_eq!(review.verdict, AdvisoryVerdict::Caution);
        assert!(review.reason.contains("unavailable"));
        assert!(!review.reason.contains("synthetic-auditor-credential"));
        assert_eq!(
            transport.requests.lock().unwrap().len(),
            if retryable { 2 } else { 1 }
        );
    }
}
#[tokio::test]
async fn malformed_and_mismatched_outputs_are_caution() {
    for p in [
        ReviewerProvider::Openai,
        ReviewerProvider::Gemini,
        ReviewerProvider::Anthropic,
    ] {
        for text in [
            "not json",
            r#"{"verdict":"permit","reason":"no"}"#,
            r#"{"verdict":"allow","reason":""}"#,
            r#"{"verdict":"allow","reason":"ok","extra":true}"#,
        ] {
            let (reviewer, _, _) = setup(p, vec![Ok(response(p, text))], 0);
            assert_eq!(
                AdvisoryReviewer::review(&reviewer, "task", "true")
                    .await
                    .unwrap()
                    .verdict,
                AdvisoryVerdict::Caution
            );
        }
        let mut wrong = response(p, r#"{"verdict":"allow","reason":"ok"}"#);
        let mut value: Value = serde_json::from_slice(&wrong.body).unwrap();
        value[if p != ReviewerProvider::Gemini {
            "model"
        } else {
            "modelVersion"
        }] = json!("substitute");
        wrong.body = serde_json::to_vec(&value).unwrap();
        let (reviewer, _, _) = setup(p, vec![Ok(wrong)], 0);
        assert_eq!(
            AdvisoryReviewer::review(&reviewer, "task", "true")
                .await
                .unwrap()
                .verdict,
            AdvisoryVerdict::Caution
        );
    }
}
#[test]
fn configuration_fails_closed() {
    for p in [
        ReviewerProvider::Openai,
        ReviewerProvider::Gemini,
        ReviewerProvider::Anthropic,
    ] {
        let transport = Arc::new(Script {
            requests: Mutex::new(vec![]),
            outcomes: Mutex::new(VecDeque::new()),
        });
        let mut config = ModelReviewerConfig::new(p, "audit-model", "synthetic");
        config.effort = Some(ReasoningEffort::High);
        config.supported_efforts.clear();
        assert!(matches!(
            ModelCommandReviewer::with_transport(
                config,
                charter(),
                "/workspace",
                SecretRedactor::new(),
                transport.clone()
            ),
            Err(afc_core::AfcError::UnsupportedReasoningEffort { .. })
        ));
        let mut config = ModelReviewerConfig::new(p, "audit-model", "synthetic");
        config.endpoint = "https://unapproved.example/v1/responses".into();
        assert!(
            ModelCommandReviewer::with_transport(
                config,
                charter(),
                "/workspace",
                SecretRedactor::new(),
                transport.clone()
            )
            .is_err()
        );
        assert!(transport.requests.lock().unwrap().is_empty());
    }

    // Pre-4.7 Anthropic and legacy OpenAI reviewer configs reject xhigh fail-closed before network.
    let mut bad_anth = ModelReviewerConfig::new(
        ReviewerProvider::Anthropic,
        "claude-sonnet-4-6",
        "synthetic",
    );
    bad_anth.effort = Some(ReasoningEffort::XHigh);
    assert!(matches!(
        ModelCommandReviewer::with_transport(
            bad_anth,
            charter(),
            "/workspace",
            SecretRedactor::new(),
            Arc::new(Script {
                requests: Mutex::new(vec![]),
                outcomes: Mutex::new(VecDeque::new()),
            }),
        ),
        Err(afc_core::AfcError::UnsupportedReasoningEffort {
            effort: ReasoningEffort::XHigh,
            ..
        })
    ));
}

#[tokio::test]
async fn advisory_never_replaces_gate_and_is_persisted_even_with_always_approve() {
    use afc_core::*;
    struct CountExecutor(Arc<Mutex<usize>>);
    #[async_trait]
    impl CommandExecutor for CountExecutor {
        async fn execute(&self, _: &str) -> AfcResult<Observation> {
            *self.0.lock().unwrap() += 1;
            Ok(Observation {
                output: "ok".into(),
                exit_code: 0,
                timed_out: false,
            })
        }
    }
    for approve in [false, true] {
        // A Block verdict must not suppress an explicitly approved exec; Allow
        // must never authorize one denied by the host gate.
        let verdict = if approve { "block" } else { "allow" };
        let p = ReviewerProvider::Openai;
        let (reviewer, _, _) = setup(
            p,
            vec![Ok(response(
                p,
                &json!({"verdict":verdict,"reason":"advisory only"}).to_string(),
            ))],
            0,
        );
        let store = Arc::new(MemoryRunStore::new());
        let calls = Arc::new(Mutex::new(0));
        let events = Arc::new(CollectingEventSink::new());
        let effects = AgentEffects {
            model: Arc::new(FixtureAdapter::new([
                FixtureTurn::exec("e1", "true"),
                FixtureTurn::finish("f1", "done", "checked", vec![]),
            ])),
            executor: Arc::new(CountExecutor(calls.clone())),
            approval: if approve {
                Arc::new(AlwaysApprove)
            } else {
                Arc::new(AlwaysDeny)
            },
            reviewer: Some(Arc::new(reviewer)),
            store: store.clone(),
            events: Some(events.clone()),
        };
        let state = run_code_agent(
            AgentOptions::new(
                "task",
                "/workspace",
                "fixture",
                PromptChannels::without_charter("protocol", None),
            ),
            &effects,
        )
        .await
        .unwrap();
        assert_eq!(*calls.lock().unwrap(), usize::from(approve));
        assert_eq!(state.reviews.len(), 1);
        assert!(state.reviews[0].review.advisory);
        assert_eq!(store.latest_snapshot().unwrap().reviews, state.reviews);
        assert!(
            events
                .events()
                .iter()
                .any(|e| matches!(e, AgentEvent::CommandReviewed { .. }))
        );
    }
}

#[tokio::test]
async fn reviewer_own_reasoning_is_not_mistaken_for_verdict() {
    for provider in [
        ReviewerProvider::Openai,
        ReviewerProvider::Gemini,
        ReviewerProvider::Anthropic,
    ] {
        let text = r#"{"verdict":"allow","reason":"ok"}"#;
        let mut reply = response(provider, text);
        let mut value: Value = serde_json::from_slice(&reply.body).unwrap();
        match provider {
            ReviewerProvider::Anthropic => {}
            ReviewerProvider::Openai => value["output"]
                .as_array_mut()
                .unwrap()
                .insert(0, json!({"type":"reasoning","summary":[]})),
            ReviewerProvider::Gemini => value["candidates"][0]["content"]["parts"]
                .as_array_mut()
                .unwrap()
                .insert(0, json!({"thought":true,"text":"private auditor thought"})),
        }
        reply.body = serde_json::to_vec(&value).unwrap();
        let (reviewer, _, _) = setup(provider, vec![Ok(reply)], 0);
        let review = AdvisoryReviewer::review(&reviewer, "task", "true")
            .await
            .unwrap();
        assert_eq!(review.verdict, AdvisoryVerdict::Allow);
        assert_eq!(review.reason, "ok");
    }
}

#[tokio::test]
async fn anthropic_without_thinking_forces_submit_review() {
    let provider = ReviewerProvider::Anthropic;
    let transport = Arc::new(Script {
        requests: Mutex::new(vec![]),
        outcomes: Mutex::new(
            vec![Ok(response(
                provider,
                r#"{"verdict":"allow","reason":"ok"}"#,
            ))]
            .into(),
        ),
    });
    let reviewer = ModelCommandReviewer::with_transport(
        ModelReviewerConfig::new(provider, "audit-model", "synthetic-auditor-credential"),
        charter(),
        "/workspace",
        SecretRedactor::new(),
        transport.clone(),
    )
    .unwrap();
    let review = AdvisoryReviewer::review(&reviewer, "task", "true")
        .await
        .unwrap();
    assert_eq!(review.verdict, AdvisoryVerdict::Allow);
    let requests = transport.requests.lock().unwrap();
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(
        body["tool_choice"],
        json!({"type":"tool","name":"submit_review"})
    );
    assert!(body.get("thinking").is_none());
}

#[tokio::test]
async fn anthropic_overload_retries_then_falls_back_safely() {
    let provider = ReviewerProvider::Anthropic;
    let overload = || {
        Ok(HttpResponse::json(
            529,
            &json!({"error":{"message":"synthetic-auditor-credential"}}),
        ))
    };
    let (reviewer, transport, delays) = setup(provider, vec![overload(), overload()], 1);
    let review = AdvisoryReviewer::review(&reviewer, "task", "true")
        .await
        .unwrap();
    assert_eq!(review.verdict, AdvisoryVerdict::Caution);
    assert!(review.advisory);
    assert!(!review.reason.contains("synthetic-auditor-credential"));
    assert_eq!(transport.requests.lock().unwrap().len(), 2);
    assert_eq!(*delays.lock().unwrap(), vec![Duration::from_secs(1)]);
}
