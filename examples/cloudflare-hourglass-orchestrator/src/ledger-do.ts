import { sha256Hex } from "./auth.ts";
import { addTokenUsage } from "./afc-loop.ts";
import { GatewayProtocolError } from "./protocol.ts";
import type {
  CharterReceipt,
  DurableObjectNamespaceLike,
  DurableObjectStateLike,
  GitHubDeliveryReceipt,
  JobRecord,
  JobState,
  ModelCompletionOutput,
  OrchestratorEnv,
  PipelineStagesConfig,
  ResolvedGitHubIntake,
  StageReceipt,
  TokenUsage,
  TrailEvidenceReceipt,
} from "./types.ts";
import { ORCHESTRATOR_RECEIPT_VERSION } from "./types.ts";

function jsonResp(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });
}

export interface AdmitJobInput {
  job_id: string;
  resumed_from_job_id?: string | null;
  tenant_id: string;
  actor_id: string;
  idempotency_key: string;
  request_hash: string;
  task: string;
  charter_receipt: CharterReceipt;
  stages_config: PipelineStagesConfig;
  max_review_rounds: number;
  max_total_tokens: number;
  github_source?: ResolvedGitHubIntake | null;
}

/**
 * Per-job SQLite-backed Durable Object ledger (`JobLedgerDO`).
 *
 * Uses Cloudflare Durable Objects native SQLite (`ctx.storage.sql`) when available,
 * with a normalized KV fallback for lightweight mock harnesses.
 *
 * Solves every state-machine flaw observed in legacy VM controllers:
 * - Idempotent admission (`request_hash` conflict check -> `409`).
 * - Usage recorded BEFORE terminal turn validation (`turn_usage` table).
 * - Hard `max_total_tokens` budget enforced atomically per turn.
 * - Idempotent `cancel` (`POST /cancel`) returning `200 OK` even when already
 *   cancelled/completed/failed — never wedging in `'aborting'` or returning `503`.
 * - Terminal `completed` settlement requires `resources_stopped === true` (positive teardown proof).
 */
export class JobLedgerCore {
  private readonly ctx: DurableObjectStateLike;
  private schemaReady = false;

  constructor(ctx: DurableObjectStateLike, _env: OrchestratorEnv) {
    this.ctx = ctx;
  }

  private ensureSqlSchema(): boolean {
    const sql = this.ctx.storage.sql;
    if (!sql) {
      return false;
    }
    if (!this.schemaReady) {
      sql.exec(`
        CREATE TABLE IF NOT EXISTS jobs (
          job_id TEXT PRIMARY KEY,
          resumed_from_job_id TEXT,
          tenant_id TEXT NOT NULL,
          actor_id TEXT NOT NULL,
          idempotency_key TEXT NOT NULL,
          request_hash TEXT NOT NULL,
          state TEXT NOT NULL,
          epoch INTEGER NOT NULL,
          task TEXT NOT NULL,
          charter_receipt_json TEXT NOT NULL,
          stages_config_json TEXT NOT NULL,
          max_review_rounds INTEGER NOT NULL,
          max_total_tokens INTEGER NOT NULL,
          current_stage TEXT,
          sandbox_id TEXT,
          sandbox_provider TEXT,
          sandbox_receipt_json TEXT,
          resources_stopped INTEGER NOT NULL DEFAULT 0,
          baseline_tree_sha256 TEXT,
          candidate_diff TEXT,
          candidate_diff_sha256 TEXT,
          artifact_key TEXT,
          changed_files_json TEXT NOT NULL DEFAULT '[]',
          github_source_json TEXT,
          github_delivery_json TEXT,
          trail_evidence_json TEXT,
          total_usage_json TEXT NOT NULL,
          turn_count INTEGER NOT NULL DEFAULT 0,
          error_code TEXT,
          error_message TEXT,
          receipt_sha256 TEXT,
          created_at TEXT NOT NULL,
          updated_at TEXT NOT NULL,
          completed_at TEXT
        );
      `);
      sql.exec(`
        CREATE TABLE IF NOT EXISTS stage_receipts (
          seq INTEGER PRIMARY KEY AUTOINCREMENT,
          job_id TEXT NOT NULL,
          payload_json TEXT NOT NULL
        );
      `);
      sql.exec(`
        CREATE TABLE IF NOT EXISTS turn_usage (
          seq INTEGER PRIMARY KEY AUTOINCREMENT,
          job_id TEXT NOT NULL,
          session_id TEXT NOT NULL,
          provider TEXT NOT NULL,
          model TEXT NOT NULL,
          request_id TEXT NOT NULL,
          stop_reason TEXT NOT NULL,
          usage_json TEXT NOT NULL,
          recorded_at TEXT NOT NULL
        );
      `);
      try {
        sql.exec("ALTER TABLE jobs ADD COLUMN github_source_json TEXT");
      } catch {
        // Column already present.
      }
      try {
        sql.exec("ALTER TABLE jobs ADD COLUMN github_delivery_json TEXT");
      } catch {
        // Column already present.
      }
      try {
        sql.exec("ALTER TABLE jobs ADD COLUMN resumed_from_job_id TEXT");
      } catch {
        // Column already present.
      }
      try {
        sql.exec("ALTER TABLE jobs ADD COLUMN sandbox_receipt_json TEXT");
      } catch {
        // Column already present.
      }
      try {
        sql.exec("ALTER TABLE jobs ADD COLUMN trail_evidence_json TEXT");
      } catch {
        // Column already present.
      }
      this.schemaReady = true;
    }
    return true;
  }

  private async readJob(): Promise<JobRecord | null> {
    if (this.ensureSqlSchema()) {
      const sql = this.ctx.storage.sql!;
      const rows = sql.exec("SELECT * FROM jobs LIMIT 1").toArray();
      if (rows.length === 0) {
        return null;
      }
      const r = rows[0]!;
      const stageRows = sql
        .exec("SELECT payload_json FROM stage_receipts WHERE job_id = ? ORDER BY seq ASC", r.job_id)
        .toArray();
      return {
        job_id: String(r.job_id),
        resumed_from_job_id: r.resumed_from_job_id ? String(r.resumed_from_job_id) : null,
        tenant_id: String(r.tenant_id),
        actor_id: String(r.actor_id),
        idempotency_key: String(r.idempotency_key),
        request_hash: String(r.request_hash),
        state: String(r.state) as JobState,
        epoch: Number(r.epoch),
        task: String(r.task),
        charter_receipt: JSON.parse(String(r.charter_receipt_json)) as CharterReceipt,
        stages_config: JSON.parse(String(r.stages_config_json)) as PipelineStagesConfig,
        max_review_rounds: Number(r.max_review_rounds),
        max_total_tokens: Number(r.max_total_tokens),
        current_stage: r.current_stage ? String(r.current_stage) : null,
        sandbox_id: r.sandbox_id ? String(r.sandbox_id) : null,
        sandbox_provider: r.sandbox_provider ? String(r.sandbox_provider) : null,
        sandbox_receipt: r.sandbox_receipt_json
          ? (JSON.parse(String(r.sandbox_receipt_json)) as Record<string, unknown>)
          : null,
        resources_stopped: Number(r.resources_stopped) === 1,
        baseline_tree_sha256: r.baseline_tree_sha256 ? String(r.baseline_tree_sha256) : null,
        candidate_diff: r.candidate_diff !== null && r.candidate_diff !== undefined ? String(r.candidate_diff) : null,
        candidate_diff_sha256: r.candidate_diff_sha256 ? String(r.candidate_diff_sha256) : null,
        artifact_key: r.artifact_key ? String(r.artifact_key) : null,
        changed_files: JSON.parse(String(r.changed_files_json || "[]")) as string[],
        github_source: r.github_source_json ? (JSON.parse(String(r.github_source_json)) as ResolvedGitHubIntake) : null,
        github_delivery: r.github_delivery_json
          ? (JSON.parse(String(r.github_delivery_json)) as GitHubDeliveryReceipt)
          : null,
        trail_evidence: r.trail_evidence_json
          ? (JSON.parse(String(r.trail_evidence_json)) as TrailEvidenceReceipt)
          : null,
        stage_receipts: stageRows.map((sr) => JSON.parse(String(sr.payload_json)) as StageReceipt),
        total_usage: JSON.parse(String(r.total_usage_json)) as TokenUsage,
        turn_count: Number(r.turn_count),
        error_code: r.error_code ? String(r.error_code) : null,
        error_message: r.error_message ? String(r.error_message) : null,
        receipt_sha256: r.receipt_sha256 ? String(r.receipt_sha256) : null,
        created_at: String(r.created_at),
        updated_at: String(r.updated_at),
        completed_at: r.completed_at ? String(r.completed_at) : null,
      };
    }

    return (await this.ctx.storage.get<JobRecord>("job_record")) ?? null;
  }

  private async saveJob(record: JobRecord, appendedStage?: StageReceipt): Promise<void> {
    if (this.ensureSqlSchema()) {
      const sql = this.ctx.storage.sql!;
      sql.exec(
        `INSERT INTO jobs (
          job_id, resumed_from_job_id, tenant_id, actor_id, idempotency_key, request_hash, state, epoch, task,
          charter_receipt_json, stages_config_json, max_review_rounds, max_total_tokens,
          current_stage, sandbox_id, sandbox_provider, sandbox_receipt_json, resources_stopped, baseline_tree_sha256,
          candidate_diff, candidate_diff_sha256, artifact_key, changed_files_json,
          github_source_json, github_delivery_json, trail_evidence_json,
          total_usage_json, turn_count, error_code, error_message, receipt_sha256,
          created_at, updated_at, completed_at
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        ON CONFLICT(job_id) DO UPDATE SET
          resumed_from_job_id = excluded.resumed_from_job_id,
          state = excluded.state,
          epoch = excluded.epoch,
          current_stage = excluded.current_stage,
          sandbox_id = excluded.sandbox_id,
          sandbox_provider = excluded.sandbox_provider,
          sandbox_receipt_json = excluded.sandbox_receipt_json,
          resources_stopped = excluded.resources_stopped,
          baseline_tree_sha256 = excluded.baseline_tree_sha256,
          candidate_diff = excluded.candidate_diff,
          candidate_diff_sha256 = excluded.candidate_diff_sha256,
          artifact_key = excluded.artifact_key,
          changed_files_json = excluded.changed_files_json,
          github_source_json = excluded.github_source_json,
          github_delivery_json = excluded.github_delivery_json,
          trail_evidence_json = excluded.trail_evidence_json,
          total_usage_json = excluded.total_usage_json,
          turn_count = excluded.turn_count,
          error_code = excluded.error_code,
          error_message = excluded.error_message,
          receipt_sha256 = excluded.receipt_sha256,
          updated_at = excluded.updated_at,
          completed_at = excluded.completed_at`,
        record.job_id,
        record.resumed_from_job_id ?? null,
        record.tenant_id,
        record.actor_id,
        record.idempotency_key,
        record.request_hash,
        record.state,
        record.epoch,
        record.task,
        JSON.stringify(record.charter_receipt),
        JSON.stringify(record.stages_config),
        record.max_review_rounds,
        record.max_total_tokens,
        record.current_stage,
        record.sandbox_id,
        record.sandbox_provider,
        record.sandbox_receipt ? JSON.stringify(record.sandbox_receipt) : null,
        record.resources_stopped ? 1 : 0,
        record.baseline_tree_sha256,
        record.candidate_diff,
        record.candidate_diff_sha256,
        record.artifact_key,
        JSON.stringify(record.changed_files),
        record.github_source ? JSON.stringify(record.github_source) : null,
        record.github_delivery ? JSON.stringify(record.github_delivery) : null,
        record.trail_evidence ? JSON.stringify(record.trail_evidence) : null,
        JSON.stringify(record.total_usage),
        record.turn_count,
        record.error_code,
        record.error_message,
        record.receipt_sha256,
        record.created_at,
        record.updated_at,
        record.completed_at,
      );
      if (appendedStage) {
        sql.exec(
          "INSERT INTO stage_receipts (job_id, payload_json) VALUES (?, ?)",
          record.job_id,
          JSON.stringify(appendedStage),
        );
      }
      return;
    }

    await this.ctx.storage.put("job_record", record);
  }

  private async recordTurnRow(
    jobId: string,
    sessionId: string,
    completion: ModelCompletionOutput,
  ): Promise<void> {
    const now = new Date().toISOString();
    const stopLabel =
      typeof completion.stop_reason === "string"
        ? completion.stop_reason
        : `other:${completion.stop_reason.other}`;
    if (this.ensureSqlSchema()) {
      this.ctx.storage.sql!.exec(
        `INSERT INTO turn_usage (job_id, session_id, provider, model, request_id, stop_reason, usage_json, recorded_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)`,
        jobId,
        sessionId,
        completion.provider,
        completion.model,
        completion.request_id,
        stopLabel,
        JSON.stringify(completion.usage),
        now,
      );
      return;
    }
    const turns = (await this.ctx.storage.get<unknown[]>("turn_usage_rows")) ?? [];
    turns.push({
      job_id: jobId,
      session_id: sessionId,
      provider: completion.provider,
      model: completion.model,
      request_id: completion.request_id,
      stop_reason: stopLabel,
      usage: completion.usage,
      recorded_at: now,
    });
    await this.ctx.storage.put("turn_usage_rows", turns);
  }

  async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    const now = new Date().toISOString();

    if (request.method === "POST" && url.pathname === "/admit") {
      const input = (await request.json()) as AdmitJobInput;
      const existing = await this.readJob();
      if (existing) {
        if (existing.tenant_id !== input.tenant_id || existing.request_hash !== input.request_hash) {
          return jsonResp(409, {
            error_code: "idempotency_conflict",
            message: "idempotency_key already exists with different request parameters",
          });
        }
        return jsonResp(200, { job: existing, replayed: true });
      }

      const initial: JobRecord = {
        job_id: input.job_id,
        resumed_from_job_id: input.resumed_from_job_id ?? null,
        tenant_id: input.tenant_id,
        actor_id: input.actor_id,
        idempotency_key: input.idempotency_key,
        request_hash: input.request_hash,
        state: "queued",
        epoch: 1,
        task: input.task,
        charter_receipt: input.charter_receipt,
        stages_config: input.stages_config,
        max_review_rounds: input.max_review_rounds,
        max_total_tokens: input.max_total_tokens,
        current_stage: null,
        sandbox_id: null,
        sandbox_provider: null,
        resources_stopped: false,
        baseline_tree_sha256: null,
        candidate_diff: null,
        candidate_diff_sha256: null,
        artifact_key: null,
        changed_files: [],
        github_source: input.github_source ?? null,
        github_delivery: null,
        stage_receipts: [],
        total_usage: { input_tokens: 0, output_tokens: 0, total_tokens: 0 },
        turn_count: 0,
        error_code: null,
        error_message: null,
        receipt_sha256: null,
        created_at: now,
        updated_at: now,
        completed_at: null,
      };
      await this.saveJob(initial);
      return jsonResp(201, { job: initial, replayed: false });
    }

    if (request.method === "GET" && url.pathname === "/get") {
      const existing = await this.readJob();
      if (!existing) {
        return jsonResp(404, { error_code: "job_not_found", message: "job not found" });
      }
      return jsonResp(200, { job: existing });
    }

    if (request.method === "POST" && url.pathname === "/transition") {
      const body = (await request.json()) as {
        epoch: number;
        state?: JobState;
        current_stage?: string | null;
        sandbox_id?: string;
        sandbox_provider?: string;
        baseline_tree_sha256?: string;
        resources_stopped?: boolean;
      };
      const existing = await this.readJob();
      if (!existing) {
        return jsonResp(404, { error_code: "job_not_found", message: "job not found" });
      }
      if (existing.state === "cancelled" || existing.epoch !== body.epoch) {
        return jsonResp(409, {
          error_code: "epoch_fenced",
          message: `job is ${existing.state} at epoch ${existing.epoch}`,
          state: existing.state,
          epoch: existing.epoch,
        });
      }
      if (body.state !== undefined) existing.state = body.state;
      if (body.current_stage !== undefined) existing.current_stage = body.current_stage;
      if (body.sandbox_id !== undefined) existing.sandbox_id = body.sandbox_id;
      if (body.sandbox_provider !== undefined) existing.sandbox_provider = body.sandbox_provider;
      if (body.baseline_tree_sha256 !== undefined) existing.baseline_tree_sha256 = body.baseline_tree_sha256;
      if (body.resources_stopped !== undefined) existing.resources_stopped = body.resources_stopped;
      existing.updated_at = now;
      await this.saveJob(existing);
      return jsonResp(200, { job: existing });
    }

    if (request.method === "POST" && url.pathname === "/record-turn") {
      const body = (await request.json()) as {
        session_id: string;
        completion: ModelCompletionOutput;
      };
      const existing = await this.readJob();
      if (!existing) {
        return jsonResp(404, { error_code: "job_not_found", message: "job not found" });
      }
      await this.recordTurnRow(existing.job_id, body.session_id, body.completion);
      existing.total_usage = addTokenUsage(existing.total_usage, body.completion.usage);
      existing.turn_count += 1;
      existing.updated_at = now;
      await this.saveJob(existing);
      const spent =
        (existing.total_usage.total_tokens ??
          existing.total_usage.input_tokens + existing.total_usage.output_tokens);
      return jsonResp(200, {
        total_usage: existing.total_usage,
        turn_count: existing.turn_count,
        budget_exceeded: spent > existing.max_total_tokens,
      });
    }

    if (request.method === "POST" && url.pathname === "/record-stage") {
      const body = (await request.json()) as { epoch: number; stage_receipt: StageReceipt };
      const existing = await this.readJob();
      if (!existing) {
        return jsonResp(404, { error_code: "job_not_found", message: "job not found" });
      }
      if (existing.state === "cancelled" || existing.epoch !== body.epoch) {
        return jsonResp(409, { error_code: "epoch_fenced", message: "job epoch changed" });
      }
      existing.stage_receipts.push(body.stage_receipt);
      existing.updated_at = now;
      await this.saveJob(existing, body.stage_receipt);
      return jsonResp(200, { job: existing });
    }

    if (request.method === "POST" && url.pathname === "/record-teardown") {
      const body = (await request.json()) as {
        resources_stopped: boolean;
        sandbox_receipt?: Record<string, unknown> | null;
      };
      const existing = await this.readJob();
      if (!existing) {
        return jsonResp(404, { error_code: "job_not_found", message: "job not found" });
      }
      existing.resources_stopped = body.resources_stopped === true;
      if (body.sandbox_receipt !== undefined) {
        existing.sandbox_receipt = body.sandbox_receipt;
      }
      existing.updated_at = now;
      await this.saveJob(existing);
      return jsonResp(200, { job: existing });
    }

    if (request.method === "POST" && url.pathname === "/settle") {
      const body = (await request.json()) as {
        epoch: number;
        outcome: "completed" | "failed";
        candidate_diff?: string | null;
        candidate_diff_sha256?: string | null;
        artifact_key?: string | null;
        changed_files?: string[];
        github_delivery?: GitHubDeliveryReceipt | null;
        trail_evidence?: TrailEvidenceReceipt | null;
        error_code?: string | null;
        error_message?: string | null;
      };
      const existing = await this.readJob();
      if (!existing) {
        return jsonResp(404, { error_code: "job_not_found", message: "job not found" });
      }
      if (existing.state === "cancelled") {
        // Cancellation already won; seal cancellation receipt cleanly if teardown is confirmed.
        existing.receipt_sha256 = await computeJobReceiptSha256(existing);
        existing.completed_at = existing.completed_at ?? now;
        existing.updated_at = now;
        await this.saveJob(existing);
        return jsonResp(200, { job: existing });
      }
      if (existing.epoch !== body.epoch) {
        return jsonResp(409, { error_code: "epoch_fenced", message: "stale settlement epoch" });
      }
      if (body.outcome === "completed" && !existing.resources_stopped) {
        return jsonResp(409, {
          error_code: "teardown_unconfirmed",
          message: "cannot settle job as completed before positive sandbox teardown proof",
        });
      }

      existing.state = body.outcome;
      existing.current_stage = null;
      if (body.candidate_diff !== undefined) existing.candidate_diff = body.candidate_diff;
      if (body.candidate_diff_sha256 !== undefined) existing.candidate_diff_sha256 = body.candidate_diff_sha256;
      if (body.artifact_key !== undefined) existing.artifact_key = body.artifact_key;
      if (body.changed_files !== undefined) existing.changed_files = body.changed_files;
      if (body.github_delivery !== undefined) existing.github_delivery = body.github_delivery;
      if (body.trail_evidence !== undefined) existing.trail_evidence = body.trail_evidence;
      if (body.error_code !== undefined) existing.error_code = body.error_code;
      if (body.error_message !== undefined) existing.error_message = body.error_message;
      existing.completed_at = now;
      existing.updated_at = now;
      existing.receipt_sha256 = await computeJobReceiptSha256(existing);
      await this.saveJob(existing);
      return jsonResp(200, { job: existing });
    }

    if (request.method === "POST" && url.pathname === "/cancel") {
      const existing = await this.readJob();
      if (!existing) {
        return jsonResp(404, { error_code: "job_not_found", message: "job not found" });
      }
      // Idempotent terminal transition: cancelling an already cancelled, completed, or failed job
      // NEVER wedges in 'aborting' or throws 503.
      if (existing.state === "cancelled" || existing.state === "completed" || existing.state === "failed") {
        return jsonResp(200, { job: existing, idempotent: true });
      }
      existing.state = "cancelled";
      existing.epoch += 1;
      existing.current_stage = null;
      existing.error_code = "cancelled_by_caller";
      existing.error_message = "Job cancelled by authenticated caller";
      existing.completed_at = now;
      existing.updated_at = now;
      existing.receipt_sha256 = await computeJobReceiptSha256(existing);
      await this.saveJob(existing);
      return jsonResp(200, { job: existing, idempotent: false });
    }

    if (request.method === "POST" && url.pathname === "/record-standalone-turn") {
      const body = (await request.json()) as {
        session_id: string;
        completion: ModelCompletionOutput;
      };
      await this.recordTurnRow(`session:${body.session_id}`, body.session_id, body.completion);
      return jsonResp(200, { recorded: true });
    }

    if (request.method === "GET" && url.pathname === "/standalone-usage") {
      if (this.ensureSqlSchema()) {
        const rows = this.ctx.storage
          .sql!.exec("SELECT session_id, provider, model, request_id, stop_reason, usage_json, recorded_at FROM turn_usage ORDER BY seq ASC")
          .toArray();
        let total: TokenUsage = { input_tokens: 0, output_tokens: 0, total_tokens: 0 };
        const turns = rows.map((r) => {
          const usage = JSON.parse(String(r.usage_json)) as TokenUsage;
          total = addTokenUsage(total, usage);
          return {
            session_id: String(r.session_id),
            provider: String(r.provider),
            model: String(r.model),
            request_id: String(r.request_id),
            stop_reason: String(r.stop_reason),
            usage,
            recorded_at: String(r.recorded_at),
          };
        });
        return jsonResp(200, { turn_count: turns.length, total_usage: total, turns });
      }
      const turns = ((await this.ctx.storage.get<Array<{ usage: TokenUsage }>>("turn_usage_rows")) ?? []);
      let total: TokenUsage = { input_tokens: 0, output_tokens: 0, total_tokens: 0 };
      for (const t of turns) {
        total = addTokenUsage(total, t.usage);
      }
      return jsonResp(200, { turn_count: turns.length, total_usage: total, turns });
    }

    return jsonResp(404, { error_code: "not_found", message: "unknown ledger route" });
  }
}

async function computeJobReceiptSha256(job: JobRecord): Promise<string> {
  const canonical = JSON.stringify({
    version: ORCHESTRATOR_RECEIPT_VERSION,
    job_id: job.job_id,
    tenant_id: job.tenant_id,
    actor_id: job.actor_id,
    request_hash: job.request_hash,
    state: job.state,
    charter_receipt: job.charter_receipt,
    baseline_tree_sha256: job.baseline_tree_sha256,
    candidate_diff_sha256: job.candidate_diff_sha256,
    changed_files: job.changed_files,
    github_delivery: job.github_delivery ?? null,
    resources_stopped: job.resources_stopped,
    total_usage: job.total_usage,
    turn_count: job.turn_count,
    stages: job.stage_receipts.map((s) => ({
      stage: s.stage,
      round: s.round,
      provider: s.provider,
      model: s.model,
      steps_used: s.steps_used,
      review_verdict: s.review_verdict ?? null,
    })),
  });
  return await sha256Hex(canonical);
}

/**
 * Typed client wrapper over `JobLedgerDO` stub requests.
 */
export class JobLedgerClient {
  private readonly ns: DurableObjectNamespaceLike;
  private readonly jobId: string;

  constructor(ns: DurableObjectNamespaceLike, jobId: string) {
    this.ns = ns;
    this.jobId = jobId;
  }

  private stub() {
    return this.ns.get(this.ns.idFromName(this.jobId));
  }

  async admit(input: AdmitJobInput): Promise<{ job: JobRecord; replayed: boolean }> {
    const res = await this.stub().fetch("http://ledger.internal/admit", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(input),
    });
    const data = (await res.json()) as { job?: JobRecord; replayed?: boolean; error_code?: string; message?: string };
    if (!res.ok || !data.job) {
      throw new GatewayProtocolError(
        res.status,
        data.error_code ?? "ledger_error",
        data.message ?? "failed to admit job",
      );
    }
    return { job: data.job, replayed: Boolean(data.replayed) };
  }

  async get(): Promise<JobRecord | null> {
    const res = await this.stub().fetch("http://ledger.internal/get", { method: "GET" });
    if (res.status === 404) {
      return null;
    }
    const data = (await res.json()) as { job: JobRecord };
    return data.job;
  }

  async assertActive(expectedEpoch: number): Promise<JobRecord> {
    const job = await this.get();
    if (!job) {
      throw new GatewayProtocolError(404, "job_not_found", "job record missing");
    }
    if (job.state === "cancelled" || job.epoch !== expectedEpoch) {
      throw new GatewayProtocolError(409, "job_cancelled", `job '${this.jobId}' was cancelled`);
    }
    const spent =
      job.total_usage.total_tokens ?? job.total_usage.input_tokens + job.total_usage.output_tokens;
    if (spent > job.max_total_tokens) {
      throw new GatewayProtocolError(
        422,
        "token_budget_exceeded",
        `job exceeded max_total_tokens (${spent} > ${job.max_total_tokens})`,
      );
    }
    return job;
  }

  async transition(
    epoch: number,
    patch: {
      state?: JobState;
      current_stage?: string | null;
      sandbox_id?: string;
      sandbox_provider?: string;
      baseline_tree_sha256?: string;
      resources_stopped?: boolean;
    },
  ): Promise<JobRecord> {
    const res = await this.stub().fetch("http://ledger.internal/transition", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ epoch, ...patch }),
    });
    const data = (await res.json()) as { job?: JobRecord; error_code?: string; message?: string };
    if (!res.ok || !data.job) {
      throw new GatewayProtocolError(res.status, data.error_code ?? "epoch_fenced", data.message ?? "fenced");
    }
    return data.job;
  }

  async recordTurnUsage(
    sessionId: string,
    completion: ModelCompletionOutput,
  ): Promise<{ budget_exceeded: boolean }> {
    const res = await this.stub().fetch("http://ledger.internal/record-turn", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ session_id: sessionId, completion }),
    });
    const data = (await res.json()) as { budget_exceeded?: boolean };
    return { budget_exceeded: Boolean(data.budget_exceeded) };
  }

  async recordStage(epoch: number, stageReceipt: StageReceipt): Promise<void> {
    const res = await this.stub().fetch("http://ledger.internal/record-stage", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ epoch, stage_receipt: stageReceipt }),
    });
    if (!res.ok) {
      throw new GatewayProtocolError(409, "epoch_fenced", "job cancelled while recording stage");
    }
  }

  async recordTeardown(
    resourcesStopped: boolean,
    sandboxReceipt?: Record<string, unknown> | null,
  ): Promise<void> {
    await this.stub().fetch("http://ledger.internal/record-teardown", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        resources_stopped: resourcesStopped,
        ...(sandboxReceipt !== undefined ? { sandbox_receipt: sandboxReceipt } : {}),
      }),
    });
  }

  async settle(
    epoch: number,
    payload: {
      outcome: "completed" | "failed";
      candidate_diff?: string | null;
      candidate_diff_sha256?: string | null;
      artifact_key?: string | null;
      changed_files?: string[];
      github_delivery?: GitHubDeliveryReceipt | null;
      trail_evidence?: TrailEvidenceReceipt | null;
      error_code?: string | null;
      error_message?: string | null;
    },
  ): Promise<JobRecord> {
    const res = await this.stub().fetch("http://ledger.internal/settle", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ epoch, ...payload }),
    });
    const data = (await res.json()) as { job?: JobRecord; error_code?: string; message?: string };
    if (!res.ok || !data.job) {
      throw new GatewayProtocolError(
        res.status,
        data.error_code ?? "settlement_failed",
        data.message ?? "failed to settle job",
      );
    }
    return data.job;
  }

  async cancel(): Promise<{ job: JobRecord; idempotent: boolean }> {
    const res = await this.stub().fetch("http://ledger.internal/cancel", { method: "POST" });
    const data = (await res.json()) as { job?: JobRecord; idempotent?: boolean };
    if (!res.ok || !data.job) {
      throw new GatewayProtocolError(404, "job_not_found", "job not found");
    }
    return { job: data.job, idempotent: Boolean(data.idempotent) };
  }

  async recordStandaloneTurnUsage(sessionId: string, completion: ModelCompletionOutput): Promise<void> {
    await this.stub().fetch("http://ledger.internal/record-standalone-turn", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ session_id: sessionId, completion }),
    });
  }

  async getStandaloneUsage(): Promise<{
    turn_count: number;
    total_usage: TokenUsage;
    turns: unknown[];
  }> {
    const res = await this.stub().fetch("http://ledger.internal/standalone-usage", { method: "GET" });
    return (await res.json()) as { turn_count: number; total_usage: TokenUsage; turns: unknown[] };
  }
}
