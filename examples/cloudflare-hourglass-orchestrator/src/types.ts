export const CONTRACT_VERSION = "afc.code.turn.v1" as const;
export const EXEC_CONTRACT_VERSION = "afc.exec.v1" as const;
export const ORCHESTRATOR_RECEIPT_VERSION = "afc.hourglass.job.v1" as const;

export type ReasoningEffort = "low" | "medium" | "high";
export type ProviderName = "openai" | "anthropic" | "gemini" | "gateway" | "fixture";

export interface PromptChannels {
  charter?: string;
  protocol: string;
  project_context?: string;
}

export interface FinishPayload {
  summary: string;
  verification: string;
  changed_files?: string[];
}

export type CodeToolCall =
  | {
      name: "exec";
      arguments: {
        command: string;
        timeout_secs?: number;
      };
    }
  | {
      name: "finish";
      arguments: FinishPayload;
    };

export type TurnItem =
  | {
      type: "text";
      role: "system" | "user" | "assistant";
      content: string;
    }
  | {
      type: "assistant_text";
      text: string;
      phase?: "commentary" | "final_answer";
    }
  | {
      type: "tool_call";
      call_id: string;
      tool: CodeToolCall;
    }
  | {
      type: "tool_result";
      call_id: string;
      output: unknown;
    }
  | {
      type: "opaque_reasoning";
      provider: string;
      id?: string;
      summary?: string[];
      opaque_state?: string;
    };

export type StopReason =
  | "completed"
  | "max_tokens"
  | "refusal"
  | "content_filter"
  | "incomplete"
  | { other: string };

export interface TokenUsage {
  input_tokens: number;
  output_tokens: number;
  reasoning_tokens?: number;
  cached_input_tokens?: number;
  total_tokens?: number;
}

export interface CharterSpec {
  id: string;
  revision: string;
  identity: string;
  principles?: string[];
  traits?: Record<string, string>;
  coding_guidance?: string[];
  allowed_models?: string[];
  metadata?: Record<string, string>;
}

export interface CharterReceipt {
  id: string;
  revision: string;
  sha256: string;
}

export interface GatewayTurnRequest {
  contract_version: string;
  session_id: string;
  model: string;
  channels: PromptChannels;
  items: TurnItem[];
  max_output_tokens: number;
  reasoning_effort?: ReasoningEffort;
  metadata?: Record<string, string>;
}

export interface GatewayTurnResponse {
  contract_version: typeof CONTRACT_VERSION;
  model: string;
  provider: string;
  stop_reason: StopReason;
  items: TurnItem[];
  usage?: TokenUsage;
  request_id: string;
  charter_receipt: CharterReceipt;
}

export interface GatewayErrorBody {
  contract_version: typeof CONTRACT_VERSION;
  error_code: string;
  message: string;
  retryable: boolean;
}

export interface CallerAuthority {
  tenant_id: string;
  actor_id: string;
  attributes?: Record<string, string>;
}

export interface ModelCompletionInput {
  provider: ProviderName;
  model: string;
  channels: PromptChannels;
  items: TurnItem[];
  max_output_tokens: number;
  reasoning_effort?: ReasoningEffort;
  metadata?: Record<string, string>;
}

export interface ModelCompletionOutput {
  model: string;
  provider: string;
  stop_reason: StopReason;
  items: TurnItem[];
  usage: TokenUsage;
  request_id: string;
  charter_receipt?: CharterReceipt;
  billing?: Record<string, unknown>;
}

export interface StageRunLeaseContext {
  sessionId: string;
  workloadId: string;
  model: string;
  maxSteps: number;
  maxOutputTokens: number;
}

export interface ClosedStageRunLease {
  run_id: string;
  charter_receipt?: CharterReceipt | null;
  receipt?: Record<string, unknown> | null;
}

export interface ModelCompleter {
  supportsReasoningEffort(provider: ProviderName, model: string, effort: ReasoningEffort): boolean;
  openStageRun?(ctx: StageRunLeaseContext): Promise<void>;
  closeStageRun?(
    sessionId: string,
    state: "completed" | "aborted",
    closeReason?: string,
  ): Promise<ClosedStageRunLease | null>;
  complete(input: ModelCompletionInput): Promise<ModelCompletionOutput>;
}

export interface StageModelSpec {
  provider: ProviderName;
  model: string;
  effort?: ReasoningEffort;
  max_steps?: number;
  max_output_tokens?: number;
}

export interface PipelineStagesConfig {
  scout: StageModelSpec;
  builder: StageModelSpec;
  reviewer: StageModelSpec;
  fixer?: StageModelSpec;
}

export interface WorkspaceFileInput {
  path: string;
  content: string;
}

export interface GitHubJobSource {
  repo: string;
  issue_number?: number;
  base_branch: string;
  work_branch?: string;
  push_branch?: boolean;
  open_pull_request?: boolean;
  draft_pull_request?: boolean;
  pr_title?: string;
}

export interface ResolvedGitHubIntake {
  repo: string;
  issue_number: number | null;
  issue_title: string | null;
  issue_url: string | null;
  base_branch: string;
  base_sha: string;
  work_branch: string;
  push_branch: boolean;
  open_pull_request: boolean;
  draft_pull_request: boolean;
  pr_title: string | null;
}

export interface GitHubDeliveryReceipt {
  repo: string;
  issue_number: number | null;
  base_branch: string;
  base_sha: string;
  work_branch: string;
  commit_sha: string | null;
  pull_request_number: number | null;
  pull_request_url: string | null;
}

export interface ResumeJobContext {
  prior_job_id: string;
  candidate_r2_key: string | null;
  inline_candidate_diff?: string | null;
  scout_summary: string;
  last_implementation_summary: string;
  last_verification_summary: string;
  pending_review_findings: string | null;
}

export interface SubmitJobRequest {
  idempotency_key: string;
  resume_from_job_id?: string;
  task?: string;
  files?: WorkspaceFileInput[];
  github?: GitHubJobSource;
  charter?: CharterSpec;
  stages?: Partial<PipelineStagesConfig>;
  max_review_rounds?: number;
  max_total_tokens?: number;
  sandbox_backend?: "container" | "hourglass_http" | "local_git";
  metadata?: Record<string, string>;
}

export type JobState =
  | "queued"
  | "running"
  | "completed"
  | "failed"
  | "cancelled";

export type StageName = "scout" | "builder" | "reviewer" | "fixer";

export interface TrailEvidenceReceipt {
  repository: string;
  head_sha: string;
  run_id: string;
  manifest_sha256: string;
  run_key: string;
  viewer_url: string;
}

export interface StageReceipt {
  stage: StageName;
  round: number;
  provider: string;
  model: string;
  steps_used: number;
  finish: FinishPayload;
  review_verdict?: "approve" | "request_changes";
  usage: TokenUsage;
  gateway_run_id?: string | null;
  gateway_charter_receipt?: CharterReceipt | null;
  gateway_run_receipt?: Record<string, unknown> | null;
  started_at: string;
  completed_at: string;
}

export interface JobRecord {
  job_id: string;
  resumed_from_job_id?: string | null;
  tenant_id: string;
  actor_id: string;
  idempotency_key: string;
  request_hash: string;
  state: JobState;
  epoch: number;
  task: string;
  charter_receipt: CharterReceipt;
  stages_config: PipelineStagesConfig;
  max_review_rounds: number;
  max_total_tokens: number;
  current_stage: string | null;
  sandbox_id: string | null;
  sandbox_provider: string | null;
  sandbox_receipt?: Record<string, unknown> | null;
  resources_stopped: boolean;
  baseline_tree_sha256: string | null;
  candidate_diff: string | null;
  candidate_diff_sha256: string | null;
  artifact_key: string | null;
  changed_files: string[];
  github_source?: ResolvedGitHubIntake | null;
  github_delivery?: GitHubDeliveryReceipt | null;
  trail_evidence?: TrailEvidenceReceipt | null;
  stage_receipts: StageReceipt[];
  total_usage: TokenUsage;
  turn_count: number;
  error_code: string | null;
  error_message: string | null;
  receipt_sha256: string | null;
  created_at: string;
  updated_at: string;
  completed_at: string | null;
}

export interface SqlCursorLike {
  toArray(): Record<string, unknown>[];
}

export interface SqlStorageLike {
  exec(query: string, ...bindings: unknown[]): SqlCursorLike;
}

export interface DurableObjectContainerLike {
  readonly running: boolean;
  start(options?: {
    env?: Record<string, string>;
    entrypoint?: string[];
    enableInternet?: boolean;
  }): Promise<void> | void;
  destroy(): Promise<void> | void;
  monitor?(): Promise<unknown>;
  getTcpPort(port: number): {
    fetch(input: RequestInfo | URL, init?: RequestInit): Promise<Response>;
  };
}

export interface DurableObjectStateLike {
  waitUntil?(promise: Promise<unknown>): void;
  storage: {
    sql?: SqlStorageLike;
    get<T = unknown>(key: string): Promise<T | undefined>;
    put(key: string, value: unknown): Promise<void>;
    setAlarm(scheduledTime: number | Date): Promise<void>;
  };
  container?: DurableObjectContainerLike;
}

export interface DurableObjectStubLike {
  fetch(input: RequestInfo | URL, init?: RequestInit): Promise<Response>;
}

export interface DurableObjectNamespaceLike {
  idFromName(name: string): unknown;
  get(id: unknown): DurableObjectStubLike;
}

export interface R2BucketLike {
  put(
    key: string,
    value: string | Uint8Array | ArrayBuffer,
    options?: { httpMetadata?: { contentType?: string }; customMetadata?: Record<string, string> },
  ): Promise<unknown>;
  get(key: string): Promise<{ text(): Promise<string>; arrayBuffer(): Promise<ArrayBuffer> } | null>;
}

export interface WorkflowInstanceLike {
  id: string;
}

export interface WorkflowBindingLike {
  create(options: { id: string; params: unknown }): Promise<WorkflowInstanceLike>;
}

export interface OrchestratorEnv {
  GATEWAY_API_KEY?: string;
  OPENAI_API_KEY?: string;
  OPENAI_BASE_URL?: string;
  ANTHROPIC_API_KEY?: string;
  ANTHROPIC_BASE_URL?: string;
  GEMINI_API_KEY?: string;
  GEMINI_BASE_URL?: string;
  GITHUB_TOKEN?: string;
  GITHUB_API_BASE_URL?: string;
  CF_AI_GATEWAY_BASE_URL?: string;
  AFC_GATEWAY_URL?: string;
  AFC_GATEWAY_TOKEN?: string;
  AFC_RUN_MAX_BUDGET_CENTS?: string;
  HOURGLASS_URL?: string;
  HOURGLASS_API_KEY?: string;
  HOURGLASS_PROVIDER?: string;
  HOURGLASS_IMAGE?: string;
  HOURGLASS_BRIDGE_URL?: string;
  HOURGLASS_BRIDGE_API_KEY?: string;
  TRAIL_STORE_URL?: string;
  TRAIL_STORE_TOKEN?: string;
  ALLOWED_MODELS?: string;
  ALLOW_LOCAL_GIT_SANDBOX?: string;
  ALLOW_FIXTURE_PROVIDER?: string;
  DEFAULT_SCOUT_PROVIDER?: string;
  DEFAULT_SCOUT_MODEL?: string;
  DEFAULT_BUILDER_PROVIDER?: string;
  DEFAULT_BUILDER_MODEL?: string;
  DEFAULT_REVIEWER_PROVIDER?: string;
  DEFAULT_REVIEWER_MODEL?: string;
  CHARTER_JSON?: string;
  JOB_LEDGER: DurableObjectNamespaceLike;
  SANDBOX_CONTAINER?: DurableObjectNamespaceLike;
  CODING_WORKFLOW?: WorkflowBindingLike;
  ARTIFACTS?: R2BucketLike;
}
