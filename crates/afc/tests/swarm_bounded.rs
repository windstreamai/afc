//! Offline integration and contract tests for RFC 0003: Composable Swarm Primitives & Shared Board.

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
    AfcError, AfcResult, AgentEffects, AgentOptions, AlwaysApprove, BoardStore,
    CharterAuthorityMode, CharterSpec, CodeSpaceRunner, CodeToolCall, CommandExecutor,
    EndpointPolicy, FileBoardStore, FinishPayload, FixtureAdapter, FixtureTurn, MemoryBoardStore,
    MemoryRunStore, ModelClient, NewBoardPost, Observation, PostKind, PromptChannels,
    ReadOnlyGuardExecutor, ReasoningEffort, RunControl, RunStatus, ScopeGuardExecutor,
    SecretRedactor, ShellExecutor, ShellExecutorConfig, StopReason, TokenBudget, TokenUsage,
    ToolChoicePolicy, TurnItem, TurnRequest, TurnResponse, async_trait, code_space_protocol_prompt,
    path_matches_owned_pattern, patterns_overlap, run_code_agent, validate_slice_scope,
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
    run(&["config", "user.name", "AFC Primitives Test"]);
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

struct ScriptedModel {
    handlers: Mutex<Vec<(String, Vec<TurnResponse>)>>,
    recorded: Mutex<Vec<TurnRequest>>,
    delay: Option<Duration>,
}

impl ScriptedModel {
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
impl ModelClient for ScriptedModel {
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
    changed_files: Vec<&str>,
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
                changed_files: changed_files.into_iter().map(String::from).collect(),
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
fn path_glob_matching_and_overlap_validation_are_strict_and_fail_closed() {
    // Exact, subtree, single-level wildcard, and recursive extension glob matching.
    assert!(path_matches_owned_pattern(
        "src/alpha/mod.rs",
        "src/alpha/**"
    ));
    assert!(path_matches_owned_pattern(
        "src/alpha/sub/mod.rs",
        "src/alpha"
    ));
    assert!(path_matches_owned_pattern(
        "src/alpha/mod.rs",
        "src/alpha/*.rs"
    ));
    assert!(!path_matches_owned_pattern(
        "src/alpha/mod.txt",
        "src/alpha/*.rs"
    ));
    assert!(!path_matches_owned_pattern(
        "src/alpha/sub/mod.rs",
        "src/alpha/*.rs"
    ));
    assert!(path_matches_owned_pattern(
        "crates/afc-core/src/board.rs",
        "crates/afc-core/**/*.rs"
    ));
    assert!(!path_matches_owned_pattern(
        "crates/afc-core/Cargo.toml",
        "crates/afc-core/**/*.rs"
    ));

    // Overlap check catches prefix/glob overlaps and rejects traversals / absolute paths.
    assert!(patterns_overlap("src/alpha/**", "src/alpha/sub.rs").unwrap());
    assert!(!patterns_overlap("src/alpha/**", "src/beta/**").unwrap());
    assert!(patterns_overlap("../secret.txt", "src/alpha").is_err());
    assert!(patterns_overlap("/etc/passwd", "src/alpha").is_err());
    assert!(patterns_overlap("*", "src/alpha").is_err());

    assert!(matches!(
        validate_slice_scope(
            "alpha",
            &["src/alpha/**".to_string()],
            &[
                "src/alpha/mod.txt".to_string(),
                "src/beta/mod.txt".to_string()
            ]
        ),
        Err(AfcError::SliceScopeViolation { slice_id, out_of_scope_paths, .. })
            if slice_id == "alpha" && out_of_scope_paths == vec!["src/beta/mod.txt".to_string()]
    ));
}

#[tokio::test]
async fn read_only_and_scope_guards_work_in_non_git_workspace_and_ignore_cachedir_tag() {
    // Plain non-Git temp directory (zero git init required!).
    let ws = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join("src/allowed")).unwrap();
    std::fs::create_dir_all(ws.path().join("src/forbidden")).unwrap();
    std::fs::create_dir_all(ws.path().join("target/debug")).unwrap();
    std::fs::write(
        ws.path().join("target/CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    )
    .unwrap();
    std::fs::write(ws.path().join("src/allowed/a.txt"), "a-v1\n").unwrap();
    std::fs::write(ws.path().join("src/forbidden/f.txt"), "f-v1\n").unwrap();

    // 1. ReadOnlyGuardExecutor permits build cache writes under CACHEDIR.TAG (`target/`),
    //    but rolls back any workspace mutation and fails closed with ReadOnlyViolation!
    let ro_exec = ReadOnlyGuardExecutor::new(
        ShellExecutor::new(ShellExecutorConfig::new(ws.path())),
        ws.path(),
    )
    .unwrap();
    ro_exec
        .execute("printf 'cache-artifact' > target/debug/build.out")
        .await
        .expect("CACHEDIR.TAG cache writes must not trip ReadOnlyViolation");

    let err = ro_exec
        .execute("printf 'hacked' > src/forbidden/f.txt && touch stray.txt")
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        AfcError::ReadOnlyViolation { ref modified_paths, .. }
            if modified_paths.contains(&"src/forbidden/f.txt".to_string())
            && modified_paths.contains(&"stray.txt".to_string())
    ));
    assert_eq!(
        std::fs::read_to_string(ws.path().join("src/forbidden/f.txt")).unwrap(),
        "f-v1\n"
    );
    assert!(!ws.path().join("stray.txt").exists());

    // 2. ScopeGuardExecutor in warm shared non-Git workspace allows edits inside `src/allowed/**`
    //    and rolls back ONLY out-of-scope edits while preserving valid in-scope edits!
    let scope_exec = ScopeGuardExecutor::new(
        ShellExecutor::new(ShellExecutorConfig::new(ws.path())),
        ws.path(),
        "worker-allowed",
        vec!["src/allowed/**".to_string()],
    )
    .unwrap();
    scope_exec
        .execute("printf 'a-v2\n' > src/allowed/a.txt")
        .await
        .expect("in-scope edit succeeds");

    let scope_err = scope_exec
        .execute("printf 'trespass\n' > src/forbidden/f.txt && touch outside.txt")
        .await
        .unwrap_err();
    assert!(matches!(
        scope_err,
        AfcError::SliceScopeViolation { ref slice_id, ref out_of_scope_paths, .. }
            if slice_id == "worker-allowed"
            && out_of_scope_paths.contains(&"src/forbidden/f.txt".to_string())
            && out_of_scope_paths.contains(&"outside.txt".to_string())
    ));
    // Valid in-scope edit preserved; out-of-scope mutations rolled back cleanly!
    assert_eq!(
        std::fs::read_to_string(ws.path().join("src/allowed/a.txt")).unwrap(),
        "a-v2\n"
    );
    assert_eq!(
        std::fs::read_to_string(ws.path().join("src/forbidden/f.txt")).unwrap(),
        "f-v1\n"
    );
    assert!(!ws.path().join("outside.txt").exists());
}

#[tokio::test]
async fn shared_board_delivers_mid_flight_course_correction_and_auto_releases_claims() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join("src/auth")).unwrap();
    std::fs::write(ws.path().join("src/auth/token.rs"), "pub struct Token;\n").unwrap();

    let secret_canary = "board-active-secret-9911";
    let redactor = SecretRedactor::with_secrets([secret_canary]);
    let board_path = ws.path().join(".afc/board.jsonl");
    let board: Arc<dyn BoardStore> =
        Arc::new(FileBoardStore::with_redactor(&board_path, redactor.clone()));

    // Coordinator posts a targeted brief to @worker-other (should NOT clutter worker-auth)
    // and a targeted note to @worker-auth before worker-auth's first exec finishes.
    board
        .post(NewBoardPost::note(
            "coordinator",
            "@worker-other Unrelated UI task.",
        ))
        .await
        .unwrap();

    // Custom executor that simulates a peer posting a mid-flight discovery to the board
    // WHILE worker-auth is executing Step 1!
    struct MidFlightPeerPostExecutor {
        inner: ShellExecutor,
        board: Arc<dyn BoardStore>,
        posted: AtomicUsize,
        secret: String,
    }
    #[async_trait]
    impl CommandExecutor for MidFlightPeerPostExecutor {
        async fn execute(&self, command: &str) -> AfcResult<Observation> {
            let obs = self.inner.execute(command).await?;
            if self.posted.fetch_add(1, Ordering::SeqCst) == 0 {
                self.board
                    .post(
                        NewBoardPost::note(
                            "scout-api",
                            format!(
                                "@worker-auth Breaking discovery: verify_expiry must return AuthError::Expired (secret={})",
                                self.secret
                            ),
                        )
                        .with_kind(PostKind::Finding),
                    )
                    .await?;
            }
            Ok(obs)
        }
    }

    let model = Arc::new(ScriptedModel::new(vec![(
        "Implement expiry check",
        vec![
            turn_exec("step_1", "cat src/auth/token.rs", 60, 20),
            turn_exec(
                "step_2",
                "printf 'pub enum AuthError { Expired }\n' >> src/auth/token.rs",
                80,
                25,
            ),
            turn_finish(
                "step_3",
                "Implemented AuthError::Expired per scout-api board update.",
                "Verified src/auth/token.rs",
                vec!["src/auth/token.rs"],
                90,
                25,
            ),
        ],
    )]));

    let file_store = FileBoardStore::with_redactor(&board_path, redactor.clone());
    let ignored = file_store.workspace_relative_files(ws.path());

    let exec = MidFlightPeerPostExecutor {
        inner: ShellExecutor::new(
            ShellExecutorConfig::new(ws.path()).with_redactor(redactor.clone()),
        ),
        board: board.clone(),
        posted: AtomicUsize::new(0),
        secret: secret_canary.to_string(),
    };

    let runner = CodeSpaceRunner::new(
        ws.path(),
        "gemini-4-hydrogen",
        model.clone(),
        Arc::new(AlwaysApprove),
    )
    .with_executor(Arc::new(exec))
    .with_redactor(redactor)
    .with_allowed_paths(["src/auth/**"])
    .with_ignored_guard_paths(ignored)
    .with_board(board.clone(), "worker-auth");

    let state = runner
        .run("Implement expiry check in src/auth/token.rs")
        .await
        .expect("worker-auth completes");
    assert_eq!(state.status, RunStatus::Completed);
    assert_eq!(state.steps, 3);

    // Verify Step 2's TurnRequest received scout-api's mid-flight finding inside Step 1's ToolResult["board_updates"],
    // did NOT receive @worker-other's private note, and redacted the active secret!
    let recorded = model.recorded();
    assert_eq!(recorded.len(), 3);
    let step1_tool_result = recorded[1]
        .items
        .iter()
        .find_map(|item| match item {
            TurnItem::ToolResult { call_id, output } if call_id == "step_1" => Some(output),
            _ => None,
        })
        .expect("step_1 ToolResult");
    let updates = step1_tool_result["board_updates"]
        .as_array()
        .expect("board_updates array present");
    assert_eq!(
        updates.len(),
        1,
        "expected only @worker-auth finding, got: {updates:?}"
    );
    assert_eq!(updates[0]["author"], "scout-api");
    assert_eq!(updates[0]["kind"], "finding");
    let body_str = updates[0]["body"].as_str().unwrap();
    assert!(body_str.contains("AuthError::Expired"));
    assert!(!body_str.contains(secret_canary));
    assert!(body_str.contains("[REDACTED]"));

    // Step 2 had no new peer posts, so `board_updates` is omitted cleanly on Step 3's request.
    let step2_tool_result = recorded[2]
        .items
        .iter()
        .find_map(|item| match item {
            TurnItem::ToolResult { call_id, output } if call_id == "step_2" => Some(output),
            _ => None,
        })
        .expect("step_2 ToolResult");
    assert!(step2_tool_result.get("board_updates").is_none());

    // On finish, worker-auth automatically posted PostKind::Finish and released all active path claims!
    assert!(board.active_claims().await.unwrap().is_empty());
    let all_posts = board.read_since(0, 50).await.unwrap();
    assert!(all_posts.iter().any(|p| {
        p.author == "worker-auth"
            && p.kind == PostKind::Finish
            && p.paths == vec!["src/auth/token.rs".to_string()]
    }));
}

#[tokio::test]
async fn concurrent_worktree_peers_coordinate_via_board_and_enforce_shared_token_budget() {
    let repo = init_temp_git_repo();
    let wt_base = tempfile::tempdir().unwrap();
    let board: Arc<dyn BoardStore> = Arc::new(MemoryBoardStore::new());
    let charter = swarm_charter(vec!["gemini-4-hydrogen"]);

    // 1. Overlapping concurrent path claim on the shared board fails closed BEFORE running!
    board
        .claim_paths("peer-lock", &["src/alpha/**".to_string()])
        .await
        .unwrap();
    let blocked_runner = CodeSpaceRunner::new(
        repo.path(),
        "gemini-4-hydrogen",
        Arc::new(FixtureAdapter::new([])),
        Arc::new(AlwaysApprove),
    )
    .with_worktree(true)
    .with_worktree_base(wt_base.path())
    .with_allowed_paths(["src/alpha/mod.txt"])
    .with_board(board.clone(), "worker-alpha");
    let overlap_err = blocked_runner
        .run("Should fail preflight claim")
        .await
        .unwrap_err();
    assert!(matches!(overlap_err, AfcError::SliceScopeViolation { .. }));
    board.release_claims("peer-lock", &[]).await.unwrap();

    // 2. Two disjoint `--worktree --allow-path` peers run concurrently, apply patches back to
    //    `repo`, release board claims, and leave zero stray worktrees!
    let parent_control = RunControl::new();
    let shared_budget = Arc::new(TokenBudget::new(Some(5_000), parent_control.clone()));

    let model_alpha = Arc::new(ScriptedModel::new(vec![(
        "Upgrade alpha",
        vec![
            turn_exec("a1", "printf 'alpha-v2\n' > src/alpha/mod.txt", 80, 20),
            turn_finish(
                "a2",
                "Alpha upgraded to v2",
                "Checked src/alpha/mod.txt",
                vec!["src/alpha/mod.txt"],
                90,
                20,
            ),
        ],
    )]));
    let model_beta = Arc::new(ScriptedModel::new(vec![(
        "Upgrade beta",
        vec![
            turn_exec("b1", "printf 'beta-v2\n' > src/beta/mod.txt", 80, 20),
            turn_finish(
                "b2",
                "Beta upgraded to v2",
                "Checked src/beta/mod.txt",
                vec!["src/beta/mod.txt"],
                90,
                20,
            ),
        ],
    )]));

    let runner_alpha = CodeSpaceRunner::new(
        repo.path(),
        "gemini-4-hydrogen",
        model_alpha,
        Arc::new(AlwaysApprove),
    )
    .with_charter(charter.clone(), CharterAuthorityMode::ClientBundled)
    .with_worktree(true)
    .with_worktree_base(wt_base.path())
    .with_allowed_paths(["src/alpha/**"])
    .with_board(board.clone(), "worker-alpha")
    .with_control(parent_control.child())
    .with_receipt_observer(shared_budget.clone());

    let runner_beta = CodeSpaceRunner::new(
        repo.path(),
        "gemini-4-hydrogen",
        model_beta,
        Arc::new(AlwaysApprove),
    )
    .with_charter(charter, CharterAuthorityMode::ClientBundled)
    .with_worktree(true)
    .with_worktree_base(wt_base.path())
    .with_allowed_paths(["src/beta/**"])
    .with_board(board.clone(), "worker-beta")
    .with_control(parent_control.child())
    .with_receipt_observer(shared_budget.clone());

    let (res_a, res_b) = tokio::join!(
        runner_alpha.run("Upgrade alpha module"),
        runner_beta.run("Upgrade beta module")
    );
    assert_eq!(res_a.unwrap().status, RunStatus::Completed);
    assert_eq!(res_b.unwrap().status, RunStatus::Completed);

    assert_eq!(
        std::fs::read_to_string(repo.path().join("src/alpha/mod.txt")).unwrap(),
        "alpha-v2\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("src/beta/mod.txt")).unwrap(),
        "beta-v2\n"
    );
    assert_eq!(count_dir_entries(wt_base.path()), 0);
    assert!(board.active_claims().await.unwrap().is_empty());
    assert_eq!(shared_budget.receipts().len(), 4);
    assert_eq!(shared_budget.used_tokens(), 420);

    // 3. Shared TokenBudget breach cancels sibling mid-flight, releases crashed worker's board
    //    claims, and tears down all detached worktrees!
    let tight_control = RunControl::new();
    let tight_budget = Arc::new(TokenBudget::new(Some(300), tight_control.clone()));

    let over_budget_model = Arc::new(ScriptedModel::new(vec![(
        "Burn budget",
        vec![turn_finish("ob1", "done", "ok", vec![], 250, 100)], // 350 > 300!
    )]));
    struct ParkedSiblingModel;
    #[async_trait]
    impl ModelClient for ParkedSiblingModel {
        async fn query(&self, req: &TurnRequest) -> AfcResult<TurnResponse> {
            tokio::time::sleep(Duration::from_secs(30)).await;
            let mut r = turn_finish("never", "late", "late", vec![], 10, 10);
            r.model = req.model.clone();
            Ok(r)
        }
    }

    let r1 = CodeSpaceRunner::new(
        repo.path(),
        "gemini-4-hydrogen",
        over_budget_model,
        Arc::new(AlwaysApprove),
    )
    .with_worktree(true)
    .with_worktree_base(wt_base.path())
    .with_allowed_paths(["src/alpha/**"])
    .with_board(board.clone(), "fast-burner")
    .with_control(tight_control.child())
    .with_receipt_observer(tight_budget.clone());

    let r2 = CodeSpaceRunner::new(
        repo.path(),
        "gemini-4-hydrogen",
        Arc::new(ParkedSiblingModel),
        Arc::new(AlwaysApprove),
    )
    .with_worktree(true)
    .with_worktree_base(wt_base.path())
    .with_allowed_paths(["src/beta/**"])
    .with_board(board.clone(), "parked-sibling")
    .with_control(tight_control.child())
    .with_receipt_observer(tight_budget);

    let start = std::time::Instant::now();
    let (e1, e2) = tokio::join!(r1.run("Burn budget"), r2.run("Wait forever"));
    assert!(matches!(e1.unwrap_err(), AfcError::BudgetExceeded { .. }));
    assert_eq!(e2.unwrap().status, RunStatus::Cancelled);
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(count_dir_entries(wt_base.path()), 0);
    assert!(
        board.active_claims().await.unwrap().is_empty(),
        "failed and cancelled workers must release all active board path claims"
    );
}

#[tokio::test]
async fn final_step_finish_only_notice_enforcement_and_keep_alive_heartbeat() {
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
        ScriptedModel::new(vec![(
            "two-step",
            vec![
                turn_exec("c1", "echo hi", 50, 10),
                turn_finish("c2", "Finished on final step", "Verified", vec![], 60, 20),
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

    let has_notice = recorded[1].items.iter().any(|item| match item {
        TurnItem::ToolResult { output, .. } => output.get("step_budget_notice").is_some(),
        _ => false,
    });
    assert!(
        has_notice,
        "penultimate ToolResult must carry step_budget_notice"
    );

    // Defying FinishOnly on final step records usage first and fails closed with InvalidProtocol.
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

    let gem = encode_gemini_request(&req, &GeminiWireOptions::default()).unwrap();
    assert_eq!(
        gem["toolConfig"]["functionCallingConfig"]["allowedFunctionNames"],
        json!(["finish"])
    );

    let oai = encode_responses_request(&req, &OpenAiWireOptions::default()).unwrap();
    assert_eq!(
        oai["tool_choice"],
        json!({"type": "function", "name": "finish"})
    );

    let mut anth_req = req.clone();
    anth_req.model = "claude-sonnet-5-5".to_string();
    let anth = encode_anthropic_request(&anth_req, &AnthropicWireOptions::default()).unwrap();
    let anth_tools = anth["tools"].as_array().unwrap();
    assert_eq!(anth_tools.len(), 1);
    assert_eq!(anth_tools[0]["name"], "finish");

    anth_req.reasoning_effort = None;
    let anth_no_effort =
        encode_anthropic_request(&anth_req, &AnthropicWireOptions::default()).unwrap();
    assert_eq!(
        anth_no_effort["tool_choice"],
        json!({"type": "tool", "name": "finish"})
    );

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

    let wire_json = serde_json::to_string(&GatewayTurnRequest {
        contract_version: afc::core::CONTRACT_VERSION.to_string(),
        session_id: "sess-1".into(),
        request_id: None,
        model: "gemini-4-hydrogen".into(),
        channels: req.channels,
        items: req.items,
        tools: None,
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

    let late_child = parent.child();
    assert!(late_child.is_cancelled());
}

#[cfg(unix)]
mod worktree_completion {
    use super::*;
    use afc::{AgentEvent, EventSink, JsonRunStore, RunState, WorktreeApplication};
    use std::fs;
    use std::path::PathBuf;

    const FILE: &str = "src/alpha/mod.txt";
    const ID: &str = "apply-test";

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Case {
        Applied,
        Scope,
        Conflict,
        Cancelled,
        Cleanup,
    }

    struct Observer {
        case: Case,
        parent: PathBuf,
        board: PathBuf,
        store: Arc<JsonRunStore>,
        control: RunControl,
        terminals: AtomicUsize,
    }

    impl EventSink for Observer {
        fn emit(&self, event: &AgentEvent) {
            match event {
                AgentEvent::FinishProposed { .. } => {
                    if self.case == Case::Cancelled {
                        self.control.cancel();
                    }
                }
                AgentEvent::RunFinished {
                    status, worktree, ..
                } => {
                    self.terminals.fetch_add(1, Ordering::SeqCst);
                    // Check synchronously, before the runner returns or ownership transfers.
                    let expected = match self.case {
                        Case::Applied | Case::Cleanup => "alpha-v2\n",
                        Case::Conflict => "parent edit\n",
                        _ => "alpha-v1\n",
                    };
                    assert_eq!(fs::read_to_string(&self.parent).unwrap(), expected);
                    let state: RunState =
                        serde_json::from_slice(&fs::read(self.store.snapshot_path(ID)).unwrap())
                            .unwrap();
                    assert_eq!(&state.status, status);
                    assert_eq!(&state.worktree, worktree);
                    let log = fs::read_to_string(self.store.events_path(ID)).unwrap();
                    let record: afc::core::RunEventRecord =
                        serde_json::from_str(log.lines().last().unwrap()).unwrap();
                    assert_eq!(&record.event, event);
                }
                _ => return,
            }
            let other = Command::new(env!("CARGO_BIN_EXE_afc"))
                .args(["board", "claim", "--board"])
                .arg(&self.board)
                .args(["--as", "competitor", FILE])
                .output()
                .unwrap();
            assert!(!other.status.success());
            assert!(String::from_utf8_lossy(&other.stderr).contains("worker"));
        }
    }

    async fn check(case: Case) {
        let repo = init_temp_git_repo();
        let temp = tempfile::tempdir().unwrap();
        let wt_base = temp.path().join("worktrees");
        let store = Arc::new(JsonRunStore::new(temp.path()));
        let observer = Arc::new(Observer {
            case,
            parent: repo.path().join(FILE),
            board: temp.path().join("board.jsonl"),
            store: store.clone(),
            control: RunControl::new(),
            terminals: AtomicUsize::new(0),
        });
        let board = Arc::new(FileBoardStore::new(&observer.board));
        if case == Case::Conflict {
            fs::write(&observer.parent, "parent edit\n").unwrap();
        }
        let extra = match case {
            Case::Scope => " && ln -s src/beta node_modules",
            Case::Cleanup => " && git worktree lock .",
            _ => "",
        };
        // The omitted file must be visible in the coordinator's evidence even on conflict.
        let cmd = format!("printf 'alpha-v2\\n' > {FILE} && touch src/alpha/extra{extra}");
        let model = Arc::new(ScriptedModel::new(vec![(
            "Upgrade",
            vec![
                turn_exec("write", &cmd, 80, 20),
                turn_finish("done", "Updated alpha", "Worker checks", vec![FILE], 90, 20),
            ],
        )]));
        let runner = CodeSpaceRunner::new(
            repo.path(),
            "gemini-4-hydrogen",
            model.clone(),
            Arc::new(AlwaysApprove),
        )
        .with_store(store.clone())
        .with_events(observer.clone())
        .with_run_id(ID)
        .with_worktree(true)
        .with_worktree_base(&wt_base)
        .with_allowed_paths(["src/alpha/**"])
        .with_board(board.clone(), "worker")
        .with_control(observer.control.clone());
        let result = runner.run("Upgrade alpha").await;
        let (status, application) = match case {
            Case::Applied => {
                assert_eq!(result.unwrap().status, RunStatus::Completed);
                (RunStatus::Completed, WorktreeApplication::Applied)
            }
            Case::Scope => {
                assert!(
                    matches!(result, Err(AfcError::SliceScopeViolation { out_of_scope_paths, .. })
                    if out_of_scope_paths == ["node_modules"])
                );
                (RunStatus::Failed, WorktreeApplication::ScopeRejected)
            }
            Case::Conflict => {
                assert!(result.unwrap_err().to_string().contains("failed to apply"));
                (RunStatus::Failed, WorktreeApplication::Failed)
            }
            Case::Cancelled => {
                assert_eq!(result.unwrap().status, RunStatus::Cancelled);
                (RunStatus::Cancelled, WorktreeApplication::NotAttempted)
            }
            Case::Cleanup => {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("Retry cleanup only")
                );
                (RunStatus::Failed, WorktreeApplication::Applied)
            }
        };
        let state = store.load_snapshot(ID).await.unwrap();
        assert_eq!(state.status, status);
        assert_eq!(state.receipts.len(), 2);
        let finish = state.finish.as_ref().unwrap();
        assert_eq!(finish.changed_files, [FILE]);
        assert_eq!(finish.verification, "Worker checks");
        let outcome = state.worktree.as_ref().unwrap();
        assert_eq!(outcome.application, application);
        assert_eq!(outcome.cleanup_error.is_some(), case == Case::Cleanup);
        let mut paths = vec!["src/alpha/extra", FILE];
        if case == Case::Scope {
            paths.insert(0, "node_modules");
        }
        assert_eq!(outcome.actual_paths.as_ref().unwrap(), &paths);
        assert_eq!(
            repo.path().join("src/alpha/extra").exists(),
            application == WorktreeApplication::Applied
        );
        assert!(fs::symlink_metadata(repo.path().join("node_modules")).is_err());
        assert_eq!(observer.terminals.load(Ordering::SeqCst), 1);
        let events = store.load_events(ID).await.unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|r| matches!(r.event, AgentEvent::RunFinished { .. }))
                .count(),
            1
        );
        let posts = board.read_since(0, 50).await.unwrap();
        let kind = if case == Case::Applied {
            PostKind::Finish
        } else {
            PostKind::Blocker
        };
        assert_eq!(
            posts.iter().map(|p| p.kind).collect::<Vec<_>>(),
            [PostKind::Claim, kind, PostKind::Release]
        );
        if case == Case::Applied {
            assert_eq!(posts[1].paths, paths);
        } else {
            assert!(posts[1].body.contains(&format!("{status:?}")));
        }
        assert!(board.active_claims().await.unwrap().is_empty());

        let inspect = Command::new(env!("CARGO_BIN_EXE_afc"))
            .arg("inspect")
            .arg(store.snapshot_path(ID))
            .arg("--quiet")
            .output()
            .unwrap();
        let quiet = String::from_utf8(inspect.stdout).unwrap();
        assert_eq!(quiet.lines().count(), 3);
        if case == Case::Applied {
            assert!(
                inspect.status.success()
                    && quiet.contains("Worker checks")
                    && quiet.contains("src/alpha/extra")
            );
        } else {
            assert!(quiet.contains(&format!("{status:?}")) && !quiet.contains("Worker checks"));
        }

        if case == Case::Cleanup {
            assert!(quiet.contains("Retry cleanup only"));
            let retry = runner.run("Upgrade alpha").await.unwrap_err();
            assert!(retry.to_string().contains("already exists"));
            assert_eq!(model.recorded().len(), 2);
            assert_eq!(store.load_snapshot(ID).await.unwrap(), state);
            assert_eq!(store.load_events(ID).await.unwrap(), events);
            for args in [
                &["worktree", "unlock"][..],
                &["worktree", "remove", "--force"],
            ] {
                assert!(
                    Command::new("git")
                        .current_dir(repo.path())
                        .args(args)
                        .arg(&state.cwd)
                        .status()
                        .unwrap()
                        .success()
                );
            }
            assert_eq!(fs::read_to_string(&observer.parent).unwrap(), "alpha-v2\n");
        }
        assert_eq!(count_dir_entries(&wt_base), 0);
        board
            .claim_paths("competitor", &[FILE.into()])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn nested_cwd_cannot_silently_skip_parent_files() {
        let repo = init_temp_git_repo();
        let model = Arc::new(ScriptedModel::new(vec![]));
        let board = Arc::new(MemoryBoardStore::new());
        let err = CodeSpaceRunner::new(
            repo.path().join("src"),
            "gemini-4-hydrogen",
            model.clone(),
            Arc::new(AlwaysApprove),
        )
        .with_worktree(true)
        .with_allowed_paths(["alpha/**"])
        .with_board(board.clone(), "worker")
        .run("Upgrade alpha")
        .await
        .unwrap_err();
        assert!(err.to_string().contains("repository root"));
        assert!(model.recorded().is_empty());
        assert!(board.active_claims().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn committed_worker_edit_is_applied_once_against_original_base() {
        let repo = init_temp_git_repo();
        let model = Arc::new(ScriptedModel::new(vec![(
            "Upgrade",
            vec![
                turn_exec(
                    "edit",
                    "echo changed > src/alpha/mod.txt && git commit -am change",
                    10,
                    5,
                ),
                turn_finish("done", "Updated alpha", "Worker checks", vec![FILE], 12, 4),
            ],
        )]));
        let runner = CodeSpaceRunner::new(
            repo.path(),
            "gemini-4-hydrogen",
            model.clone(),
            Arc::new(AlwaysApprove),
        )
        .with_worktree(true)
        .with_allowed_paths([FILE])
        .with_run_id(ID);
        let state = runner.run("Upgrade alpha").await.unwrap();
        assert_eq!(
            state.worktree.unwrap().application,
            WorktreeApplication::Applied
        );
        assert_eq!(
            fs::read_to_string(repo.path().join(FILE)).unwrap(),
            "changed\n"
        );
        assert!(
            runner
                .run("Upgrade alpha")
                .await
                .unwrap_err()
                .to_string()
                .contains("already exists")
        );
        assert_eq!(model.recorded().len(), 2);
    }

    #[tokio::test]
    async fn parent_is_visible_at_completion() {
        check(Case::Applied).await;
    }
    #[tokio::test]
    async fn rejects_unreported_symlink() {
        check(Case::Scope).await;
    }
    #[tokio::test]
    async fn conflicting_parent_preserves_all_files() {
        check(Case::Conflict).await;
    }
    #[tokio::test]
    async fn cancellation_at_proposal_keeps_parent_intact() {
        check(Case::Cancelled).await;
    }
    #[tokio::test]
    async fn cleanup_failure_cannot_reapply() {
        check(Case::Cleanup).await;
    }
}
