//! Offline integration and contract tests for RFC 0003: Bounded Swarm Execution Layer.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use afc::adapters::{
    AnthropicWireOptions, GatewayAdapter, GatewayConfig, GatewayTurnRequest, GeminiWireOptions,
    HandlerTransport, ModelCompleter, ModelCompletionInput, ModelCompletionOutput,
    OpenAiWireOptions, TurnHandler, encode_anthropic_request, encode_gemini_request,
    encode_responses_request,
};
use afc::{
    AfcError, AfcResult, AgentEffects, AgentOptions, AlwaysApprove, CharterAuthorityMode,
    CharterSpec, CodeToolCall, CommandExecutor, EndpointPolicy, FinishPayload, FixtureAdapter,
    FixtureTurn, MemoryRunStore, ModelClient, Observation, PromptChannels, ReadOnlyGuardExecutor,
    ReasoningEffort, RunControl, RunStatus, ScoutTarget, ShellExecutor, ShellExecutorConfig,
    StopReason, SwarmPlan, SwarmSlice, SwarmSpaceRunner, TokenUsage, ToolChoicePolicy, TurnItem,
    TurnRequest, TurnResponse, WorktreeSandboxFactory, async_trait, code_space_protocol_prompt,
    parse_swarm_plan, run_code_agent, validate_disjoint_slices, validate_slice_scope,
};
use serde_json::json;

fn init_temp_git_repo() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    std::fs::create_dir_all(root.join("src/alpha")).unwrap();
    std::fs::create_dir_all(root.join("src/beta")).unwrap();
    std::fs::write(
        root.join("AGENTS.md"),
        "# Test Repo\nKeep changes scoped.\n",
    )
    .unwrap();
    std::fs::write(root.join("src/alpha/mod.txt"), "alpha-v1\n").unwrap();
    std::fs::write(root.join("src/beta/mod.txt"), "beta-v1\n").unwrap();

    let run = |args: &[&str]| {
        let status = Command::new("git")
            .current_dir(root)
            .args(args)
            .status()
            .expect("git command");
        assert!(status.success(), "git {args:?} failed");
    };
    run(&["init", "-b", "main"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "AFC Swarm Test"]);
    run(&["add", "."]);
    run(&["commit", "-m", "Initial commit"]);
    tmp
}

fn swarm_charter(allowed_models: Vec<&str>) -> CharterSpec {
    CharterSpec {
        id: "swarm-test-charter".to_string(),
        revision: "v1".to_string(),
        identity: "Neutral swarm test charter.".to_string(),
        principles: vec!["Preserve disjoint slice ownership.".to_string()],
        traits: BTreeMap::new(),
        coding_guidance: vec!["Verify edits before finish.".to_string()],
        allowed_models: allowed_models.into_iter().map(String::from).collect(),
        metadata: BTreeMap::new(),
    }
}

/// Model client routing requests by task prompt substrings (deterministic for concurrent workers).
struct RoutingSwarmModel {
    handlers: Mutex<Vec<(String, Vec<TurnResponse>)>>,
    recorded: Mutex<Vec<TurnRequest>>,
    delay: Option<Duration>,
}

impl RoutingSwarmModel {
    fn new(routes: Vec<(&str, Vec<TurnResponse>)>) -> Self {
        Self {
            handlers: Mutex::new(
                routes
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v))
                    .collect(),
            ),
            recorded: Mutex::new(Vec::new()),
            delay: None,
        }
    }

    fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = Some(delay);
        self
    }

    fn recorded(&self) -> Vec<TurnRequest> {
        self.recorded.lock().unwrap().clone()
    }
}

#[async_trait]
impl ModelClient for RoutingSwarmModel {
    async fn query(&self, request: &TurnRequest) -> AfcResult<TurnResponse> {
        self.recorded.lock().unwrap().push(request.clone());
        if let Some(d) = self.delay {
            tokio::time::sleep(d).await;
        }
        let first_prompt = request
            .items
            .iter()
            .find_map(|i| match i {
                TurnItem::Text { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .unwrap_or_default();

        let mut handlers = self.handlers.lock().unwrap();
        for (needle, queue) in handlers.iter_mut() {
            if first_prompt.contains(needle.as_str()) && !queue.is_empty() {
                let mut resp = queue.remove(0);
                if resp.model.is_empty() {
                    resp.model = request.model.clone();
                }
                return Ok(resp);
            }
        }
        Err(AfcError::InvalidProtocol(format!(
            "no scripted turn remaining for prompt: {first_prompt}"
        )))
    }
}

fn turn_exec(call_id: &str, cmd: &str, in_tok: u64, out_tok: u64) -> TurnResponse {
    TurnResponse {
        model: String::new(),
        items: vec![TurnItem::ToolCall {
            call_id: call_id.to_string(),
            tool: CodeToolCall::exec(cmd),
        }],
        stop_reason: StopReason::Completed,
        usage: Some(TokenUsage {
            input_tokens: in_tok,
            output_tokens: out_tok,
            reasoning_tokens: Some(4),
            cached_input_tokens: None,
            total_tokens: Some(in_tok + out_tok),
        }),
        request_id: Some(format!("req-{call_id}")),
        charter_receipt: None,
        provider: Some("fixture".to_string()),
    }
}

fn turn_finish(
    call_id: &str,
    summary: &str,
    verification: &str,
    in_tok: u64,
    out_tok: u64,
) -> TurnResponse {
    TurnResponse {
        model: String::new(),
        items: vec![TurnItem::ToolCall {
            call_id: call_id.to_string(),
            tool: CodeToolCall::Finish(FinishPayload {
                summary: summary.to_string(),
                verification: verification.to_string(),
                changed_files: vec![],
            }),
        }],
        stop_reason: StopReason::Completed,
        usage: Some(TokenUsage {
            input_tokens: in_tok,
            output_tokens: out_tok,
            reasoning_tokens: Some(6),
            cached_input_tokens: None,
            total_tokens: Some(in_tok + out_tok),
        }),
        request_id: Some(format!("req-{call_id}")),
        charter_receipt: None,
        provider: Some("fixture".to_string()),
    }
}

fn count_dir_entries(path: &Path) -> usize {
    std::fs::read_dir(path).map(|it| it.count()).unwrap_or(0)
}

#[test]
fn validate_disjoint_slices_rejects_overlaps_traversals_and_worker_overflow() {
    let slice = |id: &str, paths: Vec<&str>| SwarmSlice {
        slice_id: id.to_string(),
        brief: "Work".to_string(),
        owned_paths: paths.into_iter().map(String::from).collect(),
        verification_command: "true".to_string(),
    };

    // Valid disjoint slices pass.
    assert!(
        validate_disjoint_slices(
            &[
                slice("alpha", vec!["src/alpha/**"]),
                slice("beta", vec!["src/beta/mod.txt"]),
            ],
            4
        )
        .is_ok()
    );

    // Overlapping prefix fails closed.
    assert!(matches!(
        validate_disjoint_slices(
            &[
                slice("a", vec!["src/alpha"]),
                slice("b", vec!["src/alpha/sub.rs"]),
            ],
            4
        ),
        Err(AfcError::InvalidProtocol(msg)) if msg.contains("overlapping")
    ));

    // Parent traversal fails closed.
    assert!(matches!(
        validate_disjoint_slices(&[slice("a", vec!["../secret.txt"])], 4),
        Err(AfcError::InvalidProtocol(msg)) if msg.contains("..")
    ));

    // Absolute path fails closed.
    assert!(matches!(
        validate_disjoint_slices(&[slice("a", vec!["/etc/passwd"])], 4),
        Err(AfcError::InvalidProtocol(msg)) if msg.contains("relative")
    ));

    // K > max_parallel_workers fails closed.
    assert!(matches!(
        validate_disjoint_slices(
            &[slice("a", vec!["src/a"]), slice("b", vec!["src/b"])],
            1
        ),
        Err(AfcError::InvalidProtocol(msg)) if msg.contains("exceeding max_parallel_workers")
    ));

    // Scope validator rejects out-of-scope edits.
    assert!(matches!(
        validate_slice_scope(
            "alpha",
            &["src/alpha/**".to_string()],
            &["src/alpha/mod.txt".to_string(), "src/beta/mod.txt".to_string()]
        ),
        Err(AfcError::SliceScopeViolation { slice_id, out_of_scope_paths, .. })
            if slice_id == "alpha" && out_of_scope_paths == vec!["src/beta/mod.txt".to_string()]
    ));

    // Plan JSON parser handles fenced JSON cleanly.
    let parsed = parse_swarm_plan(
        "Here is the plan:\n```json\n{\"mode\":\"single_slice\",\"brief\":\"do it\",\"verification_command\":\"cargo test\"}\n```",
    )
    .unwrap();
    assert!(matches!(parsed, SwarmPlan::SingleSlice { .. }));
}

#[tokio::test]
async fn swarm_four_phase_neon_hydrogen_parallel_scouts_and_disjoint_merge() {
    let repo = init_temp_git_repo();
    let wt_base = tempfile::tempdir().unwrap();

    let plan_json = serde_json::to_string(&SwarmPlan::ParallelSlices {
        slices: vec![
            SwarmSlice {
                slice_id: "slice-alpha".to_string(),
                brief: "Update alpha".to_string(),
                owned_paths: vec!["src/alpha/**".to_string()],
                verification_command: "cat src/alpha/mod.txt".to_string(),
            },
            SwarmSlice {
                slice_id: "slice-beta".to_string(),
                brief: "Update beta".to_string(),
                owned_paths: vec!["src/beta/**".to_string()],
                verification_command: "cat src/beta/mod.txt".to_string(),
            },
        ],
    })
    .unwrap();

    let lead_model = Arc::new(RoutingSwarmModel::new(vec![
        (
            "Lead Planner",
            vec![turn_finish(
                "plan_1",
                &plan_json,
                "Reviewed scout memos",
                100,
                50,
            )],
        ),
        (
            "Lead Integration",
            vec![
                turn_exec(
                    "int_1",
                    "cat src/alpha/mod.txt && cat src/beta/mod.txt",
                    120,
                    30,
                ),
                turn_finish(
                    "int_2",
                    "Integrated alpha and beta cleanly.",
                    "Verified both updated modules on integration tree.",
                    140,
                    40,
                ),
            ],
        ),
    ]));

    let worker_model = Arc::new(RoutingSwarmModel::new(vec![
        (
            "scout 'scout-alpha'",
            vec![
                turn_exec("sa_1", "cat src/alpha/mod.txt", 50, 15),
                turn_finish(
                    "sa_2",
                    "Alpha has mod.txt",
                    "Read src/alpha/mod.txt",
                    60,
                    20,
                ),
            ],
        ),
        (
            "scout 'scout-beta'",
            vec![
                turn_exec("sb_1", "cat src/beta/mod.txt", 50, 15),
                turn_finish("sb_2", "Beta has mod.txt", "Read src/beta/mod.txt", 60, 20),
            ],
        ),
        (
            "Slice worker 'slice-alpha'",
            vec![
                turn_exec("wa_1", "printf 'alpha-v2\\n' > src/alpha/mod.txt", 80, 25),
                turn_finish("wa_2", "Updated alpha to v2", "Wrote alpha-v2", 90, 25),
            ],
        ),
        (
            "Slice worker 'slice-beta'",
            vec![
                turn_exec("wb_1", "printf 'beta-v2\\n' > src/beta/mod.txt", 80, 25),
                turn_finish("wb_2", "Updated beta to v2", "Wrote beta-v2", 90, 25),
            ],
        ),
    ]));

    let reviewer_model = Arc::new(RoutingSwarmModel::new(vec![(
        "Read-only cross-provider",
        vec![turn_finish(
            "rev_1",
            "VERDICT: APPROVE",
            "Verified disjoint changes cleanly.",
            70,
            20,
        )],
    )]));

    let factory =
        Arc::new(WorktreeSandboxFactory::new(repo.path()).with_worktree_base(wt_base.path()));
    let charter = swarm_charter(vec![
        "gemini-4-neon",
        "gemini-4-hydrogen",
        "claude-sonnet-5-5",
    ]);

    let runner = SwarmSpaceRunner::new(
        repo.path(),
        "gemini-4-neon",
        "gemini-4-hydrogen",
        lead_model,
        worker_model,
        Arc::new(AlwaysApprove),
    )
    .with_reviewer("claude-sonnet-5-5", reviewer_model)
    .with_charter(charter, CharterAuthorityMode::ClientBundled)
    .with_sandbox_factory(factory)
    .with_scout_targets(vec![
        ScoutTarget::new("scout-alpha", "src/alpha", "Inspect alpha"),
        ScoutTarget::new("scout-beta", "src/beta", "Inspect beta"),
    ])
    .with_max_parallel_workers(2);

    let receipt = runner
        .run("Upgrade alpha and beta modules to v2")
        .await
        .unwrap();
    assert_eq!(receipt.status, RunStatus::Completed);
    assert_eq!(receipt.scout_reports.len(), 2);
    assert_eq!(receipt.slice_outcomes.len(), 2);
    assert!(receipt.integration_run.is_some());
    assert!(receipt.review_run.is_some());
    assert_eq!(receipt.all_turn_receipts.len(), 12);
    assert!(receipt.total_usage.effective_total() > 0);

    // Verify disjoint diffs were applied cleanly to the integration repository.
    assert_eq!(
        std::fs::read_to_string(repo.path().join("src/alpha/mod.txt")).unwrap(),
        "alpha-v2\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("src/beta/mod.txt")).unwrap(),
        "beta-v2\n"
    );

    // Verify every detached worktree was torn down cleanly.
    assert_eq!(count_dir_entries(wt_base.path()), 0);
}

#[tokio::test]
async fn read_only_scout_violation_rolls_back_and_fails_closed() {
    let repo = init_temp_git_repo();
    let wt_base = tempfile::tempdir().unwrap();

    // Direct ReadOnlyGuardExecutor rollback check on a local workspace.
    let shell = ShellExecutor::new(ShellExecutorConfig::new(repo.path()));
    let guard_exec = ReadOnlyGuardExecutor::new(shell, repo.path()).unwrap();
    let err = guard_exec
        .execute("printf 'corrupted' > src/alpha/mod.txt && touch stray.txt")
        .await
        .unwrap_err();
    assert!(
        matches!(err, AfcError::ReadOnlyViolation { modified_paths, .. }
            if modified_paths.contains(&"src/alpha/mod.txt".to_string())
            && modified_paths.contains(&"stray.txt".to_string())
        )
    );
    // Verify automatic rollback restored original file and removed stray created file!
    assert_eq!(
        std::fs::read_to_string(repo.path().join("src/alpha/mod.txt")).unwrap(),
        "alpha-v1\n"
    );
    assert!(!repo.path().join("stray.txt").exists());

    // End-to-end swarm scout ReadOnlyViolation cancels siblings and tears down worktrees.
    let lead_model = Arc::new(RoutingSwarmModel::new(vec![]));
    let worker_model = Arc::new(RoutingSwarmModel::new(vec![
        (
            "scout 'rogue'",
            vec![turn_exec(
                "r_1",
                "printf 'mutated' > src/alpha/mod.txt",
                40,
                10,
            )],
        ),
        (
            "scout 'good'",
            vec![turn_finish("g_1", "Clean scout", "Read only", 40, 10)],
        ),
    ]));
    let factory =
        Arc::new(WorktreeSandboxFactory::new(repo.path()).with_worktree_base(wt_base.path()));
    let runner = SwarmSpaceRunner::new(
        repo.path(),
        "gemini-4-neon",
        "gemini-4-hydrogen",
        lead_model,
        worker_model,
        Arc::new(AlwaysApprove),
    )
    .with_sandbox_factory(factory)
    .with_scout_targets(vec![
        ScoutTarget::new("rogue", "src/alpha", "Rogue"),
        ScoutTarget::new("good", "src/beta", "Good"),
    ]);

    let err = runner.run("Scout repo").await.unwrap_err();
    assert!(matches!(err, AfcError::ReadOnlyViolation { .. }));
    assert_eq!(count_dir_entries(wt_base.path()), 0);
}

#[tokio::test]
async fn slice_scope_violation_cancels_sibling_and_tears_down_all_worktrees() {
    let repo = init_temp_git_repo();
    let wt_base = tempfile::tempdir().unwrap();

    let plan_json = serde_json::to_string(&SwarmPlan::ParallelSlices {
        slices: vec![
            SwarmSlice {
                slice_id: "slice-bad".to_string(),
                brief: "Should only touch alpha".to_string(),
                owned_paths: vec!["src/alpha/**".to_string()],
                verification_command: "true".to_string(),
            },
            SwarmSlice {
                slice_id: "slice-slow-sibling".to_string(),
                brief: "Slow sibling in beta".to_string(),
                owned_paths: vec!["src/beta/**".to_string()],
                verification_command: "true".to_string(),
            },
        ],
    })
    .unwrap();

    let lead_model = Arc::new(RoutingSwarmModel::new(vec![(
        "Lead Planner",
        vec![turn_finish("p1", &plan_json, "Planned", 50, 20)],
    )]));

    // `slice-bad` immediately edits src/beta/mod.txt (OUT OF SCOPE!) and finishes;
    // `slice-slow-sibling` sleeps in model query and MUST be cancelled mid-flight!
    struct SiblingCancelModel;
    #[async_trait]
    impl ModelClient for SiblingCancelModel {
        async fn query(&self, request: &TurnRequest) -> AfcResult<TurnResponse> {
            let prompt = request
                .items
                .iter()
                .find_map(|i| match i {
                    TurnItem::Text { content, .. } => Some(content.as_str()),
                    _ => None,
                })
                .unwrap_or_default();
            if prompt.contains("slice-slow-sibling") {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(turn_finish("slow_f", "too late", "never", 10, 10))
            } else if request.items.len() == 1 {
                let mut t = turn_exec("bad_1", "printf 'trespass' > src/beta/mod.txt", 30, 10);
                t.model = request.model.clone();
                Ok(t)
            } else {
                let mut t = turn_finish("bad_2", "done", "done", 30, 10);
                t.model = request.model.clone();
                Ok(t)
            }
        }
    }

    let factory =
        Arc::new(WorktreeSandboxFactory::new(repo.path()).with_worktree_base(wt_base.path()));
    let runner = SwarmSpaceRunner::new(
        repo.path(),
        "gemini-4-neon",
        "gemini-4-hydrogen",
        lead_model,
        Arc::new(SiblingCancelModel),
        Arc::new(AlwaysApprove),
    )
    .with_sandbox_factory(factory)
    .with_max_parallel_workers(2);

    let start = std::time::Instant::now();
    let err = runner
        .run("Test scope violation cancellation")
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        AfcError::SliceScopeViolation { ref slice_id, ref out_of_scope_paths, .. }
            if slice_id == "slice-bad" && out_of_scope_paths == &vec!["src/beta/mod.txt".to_string()]
    ));
    // Sibling was cancelled immediately rather than waiting 30s!
    assert!(start.elapsed() < Duration::from_secs(5));
    // Every worktree (both bad and cancelled sibling) was torn down!
    assert_eq!(count_dir_entries(wt_base.path()), 0);
    // Integration repo remains untouched.
    assert_eq!(
        std::fs::read_to_string(repo.path().join("src/beta/mod.txt")).unwrap(),
        "beta-v1\n"
    );
}

#[tokio::test]
async fn swarm_enforces_charter_model_allowlist_for_both_lead_and_worker() {
    let repo = init_temp_git_repo();
    let charter = swarm_charter(vec!["gemini-4-neon"]); // worker model NOT permitted!

    let dummy = Arc::new(FixtureAdapter::new([]));
    let runner = SwarmSpaceRunner::new(
        repo.path(),
        "gemini-4-neon",
        "gemini-4-hydrogen",
        dummy.clone(),
        dummy,
        Arc::new(AlwaysApprove),
    )
    .with_charter(charter, CharterAuthorityMode::ClientBundled);

    let err = runner.run("Should fail preflight").await.unwrap_err();
    assert!(matches!(
        err,
        AfcError::CharterDenied(msg) if msg.contains("gemini-4-hydrogen")
    ));
}

#[tokio::test]
async fn swarm_max_total_tokens_cancels_siblings_and_tears_down() {
    let repo = init_temp_git_repo();
    let wt_base = tempfile::tempdir().unwrap();
    let lead_model = Arc::new(RoutingSwarmModel::new(vec![]));
    let worker_model = Arc::new(
        RoutingSwarmModel::new(vec![
            (
                "scout 's1'",
                vec![turn_finish("s1_f", "done", "ok", 400, 200)], // 600 > 500 cap!
            ),
            (
                "scout 's2'",
                vec![turn_finish("s2_f", "done", "ok", 400, 200)],
            ),
        ])
        .with_delay(Duration::from_millis(20)),
    );

    let factory =
        Arc::new(WorktreeSandboxFactory::new(repo.path()).with_worktree_base(wt_base.path()));
    let runner = SwarmSpaceRunner::new(
        repo.path(),
        "gemini-4-neon",
        "gemini-4-hydrogen",
        lead_model,
        worker_model,
        Arc::new(AlwaysApprove),
    )
    .with_sandbox_factory(factory)
    .with_scout_targets(vec![
        ScoutTarget::new("s1", "src/alpha", "a"),
        ScoutTarget::new("s2", "src/beta", "b"),
    ])
    .with_max_total_tokens(500);

    let err = runner.run("Exceed token budget").await.unwrap_err();
    assert!(matches!(err, AfcError::BudgetExceeded { .. }));
    assert_eq!(count_dir_entries(wt_base.path()), 0);
}

#[tokio::test]
async fn final_step_finish_only_notice_enforcement_and_keep_alive_heartbeat() {
    // 1. Verify penultimate step_budget_notice, final-step ToolChoicePolicy::FinishOnly,
    //    and periodic CommandExecutor::keep_alive during a slow model turn.
    let keep_alive_ticks = Arc::new(AtomicUsize::new(0));

    struct HeartbeatExecutor {
        ticks: Arc<AtomicUsize>,
    }
    #[async_trait]
    impl CommandExecutor for HeartbeatExecutor {
        async fn execute(&self, _command: &str) -> AfcResult<Observation> {
            Ok(Observation {
                output: "ok".to_string(),
                exit_code: 0,
                timed_out: false,
            })
        }
        async fn keep_alive(&self) -> AfcResult<()> {
            self.ticks.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    let model = Arc::new(
        RoutingSwarmModel::new(vec![(
            "two-step",
            vec![
                turn_exec("c1", "echo hi", 50, 10),
                turn_finish("c2", "Finished on final step", "Verified", 60, 20),
            ],
        )])
        .with_delay(Duration::from_millis(65)),
    );

    let opts = AgentOptions::new(
        "two-step task",
        "/tmp",
        "gemini-4-hydrogen",
        PromptChannels::without_charter(code_space_protocol_prompt("/tmp", None), None),
    )
    .with_max_steps(2)
    .with_keep_alive_interval(Duration::from_millis(20));

    let effects = AgentEffects {
        model: model.clone(),
        executor: Arc::new(HeartbeatExecutor {
            ticks: keep_alive_ticks.clone(),
        }),
        approval: Arc::new(AlwaysApprove),
        reviewer: None,
        store: Arc::new(MemoryRunStore::new()),
        events: None,
    };

    let state = run_code_agent(opts, &effects).await.unwrap();
    assert_eq!(state.status, RunStatus::Completed);
    assert_eq!(state.steps, 2);
    assert!(
        keep_alive_ticks.load(Ordering::SeqCst) >= 2,
        "expected keep_alive heartbeat ticks while awaiting slow model query"
    );

    let recorded = model.recorded();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].tool_choice, None);
    assert_eq!(recorded[1].tool_choice, Some(ToolChoicePolicy::FinishOnly));

    // Verify penultimate exec ToolResult included `step_budget_notice`.
    let has_notice = recorded[1].items.iter().any(|item| match item {
        TurnItem::ToolResult { output, .. } => output.get("step_budget_notice").is_some(),
        _ => false,
    });
    assert!(
        has_notice,
        "penultimate ToolResult must carry step_budget_notice"
    );

    // 2. If a model defies FinishOnly on final step and calls exec, usage is recorded first
    //    and the turn fails closed with InvalidProtocol.
    let defiant_model = Arc::new(FixtureAdapter::new([
        FixtureTurn::exec("d1", "echo step1"),
        FixtureTurn::exec("d2", "echo defiant_step2"),
    ]));
    let store = Arc::new(MemoryRunStore::new());
    let opts2 = AgentOptions::new(
        "defiant task",
        "/tmp",
        "gemini-4-hydrogen",
        PromptChannels::without_charter(code_space_protocol_prompt("/tmp", None), None),
    )
    .with_max_steps(2);
    let effects2 = AgentEffects {
        model: defiant_model,
        executor: Arc::new(HeartbeatExecutor {
            ticks: Arc::new(AtomicUsize::new(0)),
        }),
        approval: Arc::new(AlwaysApprove),
        reviewer: None,
        store: store.clone(),
        events: None,
    };
    let err = run_code_agent(opts2, &effects2).await.unwrap_err();
    assert!(matches!(
        err,
        AfcError::InvalidProtocol(msg) if msg.contains("FinishOnly")
    ));
}

#[tokio::test]
async fn tool_choice_finish_only_wire_encoding_across_all_adapters_and_gateway() {
    let req = TurnRequest {
        model: "gemini-4-hydrogen".to_string(),
        channels: PromptChannels::without_charter(code_space_protocol_prompt("/tmp", None), None),
        items: vec![TurnItem::Text {
            role: afc::core::Role::User,
            content: "finish now".to_string(),
        }],
        max_output_tokens: Some(1024),
        reasoning_effort: Some(ReasoningEffort::Medium),
        tool_choice: Some(ToolChoicePolicy::FinishOnly),
        metadata: BTreeMap::new(),
    };

    // Gemini: allowedFunctionNames narrowed to ["finish"].
    let gem = encode_gemini_request(&req, &GeminiWireOptions::default()).unwrap();
    assert_eq!(
        gem["toolConfig"]["functionCallingConfig"]["allowedFunctionNames"],
        json!(["finish"])
    );

    // OpenAI: tool_choice narrowed to {type: "function", name: "finish"}.
    let oai = encode_responses_request(&req, &OpenAiWireOptions::default()).unwrap();
    assert_eq!(
        oai["tool_choice"],
        json!({"type": "function", "name": "finish"})
    );

    // Anthropic (with adaptive thinking): tools narrowed strictly to [finish].
    let mut anth_req = req.clone();
    anth_req.model = "claude-sonnet-5-5".to_string();
    let anth = encode_anthropic_request(&anth_req, &AnthropicWireOptions::default()).unwrap();
    let anth_tools = anth["tools"].as_array().unwrap();
    assert_eq!(anth_tools.len(), 1);
    assert_eq!(anth_tools[0]["name"], "finish");
    // Anthropic (without effort): tool_choice explicitly forces finish.
    anth_req.reasoning_effort = None;
    let anth_no_effort =
        encode_anthropic_request(&anth_req, &AnthropicWireOptions::default()).unwrap();
    assert_eq!(
        anth_no_effort["tool_choice"],
        json!({"type": "tool", "name": "finish"})
    );

    // GatewayAdapter -> TurnHandler propagation of ToolChoicePolicy::FinishOnly.
    struct TestAuth;
    #[async_trait]
    impl afc::adapters::Authenticator for TestAuth {
        async fn authenticate(
            &self,
            _req: &afc::adapters::HttpRequest,
        ) -> AfcResult<Option<afc::adapters::CallerAuthority>> {
            Ok(Some(afc::adapters::CallerAuthority {
                tenant_id: "t1".into(),
                actor_id: "a1".into(),
                attributes: BTreeMap::new(),
            }))
        }
    }
    struct TestCharter(CharterSpec);
    #[async_trait]
    impl afc::adapters::CharterResolver for TestCharter {
        async fn resolve_charter(
            &self,
            _auth: &afc::adapters::CallerAuthority,
            _sid: &str,
        ) -> AfcResult<Option<CharterSpec>> {
            Ok(Some(self.0.clone()))
        }
    }
    struct CapturingCompleter(Mutex<Option<ToolChoicePolicy>>);
    #[async_trait]
    impl ModelCompleter for CapturingCompleter {
        async fn complete(&self, input: ModelCompletionInput) -> AfcResult<ModelCompletionOutput> {
            *self.0.lock().unwrap() = input.tool_choice;
            Ok(ModelCompletionOutput {
                model: input.model,
                provider: "fixture".into(),
                stop_reason: StopReason::Completed,
                items: vec![TurnItem::ToolCall {
                    call_id: "fin_1".into(),
                    tool: CodeToolCall::Finish(FinishPayload {
                        summary: "ok".into(),
                        verification: "ok".into(),
                        changed_files: vec![],
                    }),
                }],
                usage: TokenUsage {
                    input_tokens: 10,
                    output_tokens: 5,
                    reasoning_tokens: None,
                    cached_input_tokens: None,
                    total_tokens: Some(15),
                },
                request_id: "gw-req-1".into(),
            })
        }
    }
    struct NoopUsage;
    #[async_trait]
    impl afc::adapters::UsageRecorder for NoopUsage {
        async fn record_usage(
            &self,
            _a: &afc::adapters::CallerAuthority,
            _s: &str,
            _c: &ModelCompletionOutput,
        ) -> AfcResult<()> {
            Ok(())
        }
    }

    let completer = Arc::new(CapturingCompleter(Mutex::new(None)));
    let handler = Arc::new(TurnHandler::new(
        TestAuth,
        TestCharter(swarm_charter(vec!["gemini-4-hydrogen"])),
        completer.clone(),
        NoopUsage,
    ));
    let transport = Arc::new(HandlerTransport::new(handler));
    let gw_cfg = GatewayConfig::new(
        "http://localhost:8080/v1/turns",
        EndpointPolicy::explicit_https_or_localhost(["http://localhost:8080/v1/turns"]).unwrap(),
        "test-token",
        "sess-1",
    )
    .with_authority_mode(CharterAuthorityMode::ServerResolved);
    let gw = GatewayAdapter::with_transport(gw_cfg, transport).unwrap();
    let _resp = gw.query(&req).await.unwrap();
    assert_eq!(
        *completer.0.lock().unwrap(),
        Some(ToolChoicePolicy::FinishOnly)
    );

    // Ensure GatewayTurnRequest roundtrips tool_choice cleanly.
    let wire_json = serde_json::to_string(&GatewayTurnRequest {
        contract_version: afc::core::CONTRACT_VERSION.to_string(),
        session_id: "sess-1".into(),
        model: "gemini-4-hydrogen".into(),
        channels: req.channels,
        items: req.items,
        max_output_tokens: 1024,
        reasoning_effort: Some(ReasoningEffort::Medium),
        tool_choice: Some(ToolChoicePolicy::FinishOnly),
        metadata: BTreeMap::new(),
    })
    .unwrap();
    assert!(wire_json.contains("\"tool_choice\":\"finish_only\""));
}

#[tokio::test]
async fn hierarchical_run_control_propagates_parent_cancel_without_cancelling_parent() {
    let parent = RunControl::new();
    let child_a = parent.child();
    let child_b = parent.child();

    child_a.cancel();
    assert!(child_a.is_cancelled());
    assert!(!parent.is_cancelled());
    assert!(!child_b.is_cancelled());

    parent.cancel();
    assert!(parent.is_cancelled());
    assert!(child_b.is_cancelled());

    // A child created after parent cancellation starts cancelled immediately.
    let late_child = parent.child();
    assert!(late_child.is_cancelled());
}
