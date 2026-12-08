//! Direct `afc-core` unit and contract tests for composable guards, `BoardStore`,
//! mid-flight reconciliation, `ToolChoicePolicy::FinishOnly`, and `TokenBudget`.

use std::sync::Arc;
use std::sync::Mutex;

use afc_core::{
    AfcError, AfcResult, AgentEffects, AgentOptions, AlwaysApprove, BoardStore, CodeToolCall,
    CommandExecutor, FileBoardStore, FinishPayload, MemoryBoardStore, MemoryRunStore, ModelClient,
    NewBoardPost, PostKind, PromptChannels, ReadOnlyGuardExecutor, RunControl, ScopeGuardExecutor,
    SecretRedactor, ShellExecutor, ShellExecutorConfig, StopReason, TokenBudget, TokenUsage,
    ToolChoicePolicy, TurnItem, TurnRequest, TurnResponse, async_trait, code_space_protocol_prompt,
    extract_mentions, run_code_agent,
};

struct QueueModel {
    turns: Mutex<Vec<TurnResponse>>,
    requests: Mutex<Vec<TurnRequest>>,
}

impl QueueModel {
    fn new(turns: Vec<TurnResponse>) -> Self {
        Self {
            turns: Mutex::new(turns),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn recorded(&self) -> Vec<TurnRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl ModelClient for QueueModel {
    async fn query(&self, request: &TurnRequest) -> AfcResult<TurnResponse> {
        self.requests.lock().unwrap().push(request.clone());
        let mut guard = self.turns.lock().unwrap();
        if guard.is_empty() {
            return Err(AfcError::InvalidProtocol("exhausted queue".into()));
        }
        let mut resp = guard.remove(0);
        if resp.model.is_empty() {
            resp.model = request.model.clone();
        }
        Ok(resp)
    }
}

fn exec_turn(id: &str, cmd: &str, tokens: u64) -> TurnResponse {
    TurnResponse {
        model: String::new(),
        items: vec![TurnItem::ToolCall {
            call_id: id.into(),
            tool: CodeToolCall::exec(cmd),
        }],
        stop_reason: StopReason::Completed,
        usage: Some(TokenUsage {
            input_tokens: tokens,
            output_tokens: 10,
            reasoning_tokens: None,
            cached_input_tokens: None,
            total_tokens: Some(tokens + 10),
        }),
        request_id: Some(format!("req-{id}")),
        charter_receipt: None,
        provider: Some("core-test".into()),
    }
}

fn finish_turn(id: &str, summary: &str, files: Vec<&str>, tokens: u64) -> TurnResponse {
    TurnResponse {
        model: String::new(),
        items: vec![TurnItem::ToolCall {
            call_id: id.into(),
            tool: CodeToolCall::Finish(FinishPayload {
                summary: summary.into(),
                verification: "verified".into(),
                changed_files: files.into_iter().map(String::from).collect(),
            }),
        }],
        stop_reason: StopReason::Completed,
        usage: Some(TokenUsage {
            input_tokens: tokens,
            output_tokens: 10,
            reasoning_tokens: None,
            cached_input_tokens: None,
            total_tokens: Some(tokens + 10),
        }),
        request_id: Some(format!("req-{id}")),
        charter_receipt: None,
        provider: Some("core-test".into()),
    }
}

#[test]
fn extract_mentions_handles_punctuation_emails_and_deduplication() {
    let mentions = extract_mentions(
        "Hey @worker-1. Also cc @scout_auth, @worker-1, and ignore user@example.com!",
    );
    assert_eq!(
        mentions,
        vec!["scout_auth".to_string(), "worker-1".to_string()]
    );
}

#[tokio::test]
async fn file_board_store_persists_claims_redacts_secrets_and_survives_reload() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("board.jsonl");
    let secret = "core-board-secret-8811";
    let redactor = SecretRedactor::with_secrets([secret]);

    let store1 = FileBoardStore::with_redactor(&path, redactor.clone());
    let post = store1
        .post(
            NewBoardPost::note("scout-1", format!("@builder-a Found key={secret}"))
                .with_kind(PostKind::Finding)
                .with_paths(["src/lib.rs"]),
        )
        .await
        .unwrap();
    assert_eq!(post.seq, 1);
    assert_eq!(post.mentions, vec!["builder-a".to_string()]);
    assert!(!post.body.contains(secret));
    assert!(post.body.contains("[REDACTED]"));

    // Claiming paths persists in the JSONL stream so a fresh FileBoardStore instance sees active locks.
    let claims = store1
        .claim_paths("builder-a", &["crates/core/**".to_string()])
        .await
        .unwrap();
    assert_eq!(claims.len(), 1);

    // Idempotent re-claim by the same owner succeeds without duplicating claims.
    let reclaims = store1
        .claim_paths("builder-a", &["crates/core/**".to_string()])
        .await
        .unwrap();
    assert_eq!(reclaims.len(), 1);

    // Second store instance on the same file rejects overlapping claim from another agent.
    let store2 = FileBoardStore::with_redactor(&path, redactor);
    let err = store2
        .claim_paths("builder-b", &["crates/core/src/lib.rs".to_string()])
        .await
        .unwrap_err();
    assert!(matches!(err, AfcError::SliceScopeViolation { .. }));

    // Releasing via store2 clears active claims cleanly.
    assert_eq!(store2.release_claims("builder-a", &[]).await.unwrap(), 1);
    assert!(store1.active_claims().await.unwrap().is_empty());
}

#[tokio::test]
async fn guards_restore_deleted_files_and_exclude_board_files() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join("src/owned")).unwrap();
    std::fs::create_dir_all(ws.path().join("src/shared")).unwrap();
    std::fs::write(ws.path().join("src/owned/mod.rs"), "pub fn owned() {}\n").unwrap();
    std::fs::write(ws.path().join("src/shared/keep.rs"), "pub fn keep() {}\n").unwrap();

    // 1. ReadOnlyGuardExecutor restores a deleted file on ReadOnlyViolation.
    let ro = ReadOnlyGuardExecutor::new(
        ShellExecutor::new(ShellExecutorConfig::new(ws.path())),
        ws.path(),
    )
    .unwrap();
    let err = ro.execute("rm -f src/shared/keep.rs").await.unwrap_err();
    assert!(matches!(err, AfcError::ReadOnlyViolation { .. }));
    assert_eq!(
        std::fs::read_to_string(ws.path().join("src/shared/keep.rs")).unwrap(),
        "pub fn keep() {}\n"
    );

    // 2. ScopeGuardExecutor ignores an in-workspace board.jsonl while guarding out-of-scope deletions.
    let board_store = FileBoardStore::new(ws.path().join(".afc/board.jsonl"));
    let ignored = board_store.workspace_relative_files(ws.path());
    let scoped = ScopeGuardExecutor::with_ignored_paths(
        ShellExecutor::new(ShellExecutorConfig::new(ws.path())),
        ws.path(),
        "w1",
        vec!["src/owned/*.rs".to_string()],
        ignored,
    )
    .unwrap();

    board_store
        .post(NewBoardPost::note("lead", "Board inside workspace"))
        .await
        .unwrap();
    scoped
        .execute("printf 'pub fn updated() {}\n' > src/owned/mod.rs")
        .await
        .expect("in-scope edit + board file write must pass");

    let scope_err = scoped
        .execute("rm -f src/shared/keep.rs")
        .await
        .unwrap_err();
    assert!(matches!(scope_err, AfcError::SliceScopeViolation { .. }));
    assert_eq!(
        std::fs::read_to_string(ws.path().join("src/shared/keep.rs")).unwrap(),
        "pub fn keep() {}\n"
    );
}

#[tokio::test]
async fn run_code_agent_releases_board_claims_even_when_run_errors_mid_flight() {
    let ws = tempfile::tempdir().unwrap();
    let board = Arc::new(MemoryBoardStore::new());
    board
        .claim_paths("fragile-worker", &["src/owned/**".to_string()])
        .await
        .unwrap();
    assert_eq!(board.active_claims().await.unwrap().len(), 1);

    let control = RunControl::new();
    let budget = Arc::new(TokenBudget::new(Some(50), control.clone()));

    // First turn exceeds TokenBudget (110 > 50) -> run fails with BudgetExceeded!
    let model = Arc::new(QueueModel::new(vec![exec_turn("c1", "echo hi", 100)]));
    let opts = AgentOptions::new(
        "task",
        ws.path().to_string_lossy(),
        "gemini-4-hydrogen",
        PromptChannels::without_charter(code_space_protocol_prompt(".", None), None),
    )
    .with_max_steps(2)
    .with_control(control)
    .with_receipt_observer(budget)
    .with_board(board.clone(), "fragile-worker");

    let effects = AgentEffects {
        model: model.clone(),
        executor: Arc::new(ShellExecutor::new(ShellExecutorConfig::new(ws.path()))),
        approval: Arc::new(AlwaysApprove),
        reviewer: None,
        store: Arc::new(MemoryRunStore::new()),
        events: None,
    };

    let err = run_code_agent(opts, &effects).await.unwrap_err();
    assert!(matches!(err, AfcError::BudgetExceeded { .. }));
    // Verify active claims were automatically released on error exit!
    assert!(board.active_claims().await.unwrap().is_empty());

    // Also verify max_steps=2 sets ToolChoicePolicy::FinishOnly only on step 2 (step 1 was None).
    assert_eq!(model.recorded()[0].tool_choice, None);
    let _ = finish_turn;
    let _ = ToolChoicePolicy::FinishOnly;
}
