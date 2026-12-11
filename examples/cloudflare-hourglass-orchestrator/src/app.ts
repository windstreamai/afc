import { authenticateBearerRequest, sha256Hex } from "./auth.ts";
import {
  computeCharterReceipt,
  defaultDeploymentCharter,
  permitsModel,
  validateCharterSpec,
} from "./charter.ts";
import { buildCleanWorkBranch, resolveGitHubIntake, validateBranchRefName } from "./github.ts";
import { createHourglassSandboxSession, type HourglassSandboxSession } from "./hourglass.ts";
import { JobLedgerClient } from "./ledger-do.ts";
import {
  executeGovernedTurn,
  GatewayProtocolError,
  inferModelVendorFamily,
  inferProviderFromModel,
  validateSessionId,
} from "./protocol.ts";
import { MultiProviderCompleter } from "./providers.ts";
import { normalizeConfinedWorkspacePath } from "./sandbox-do.ts";
import type {
  CharterSpec,
  JobRecord,
  ModelCompleter,
  OrchestratorEnv,
  PipelineStagesConfig,
  ProviderName,
  ReasoningEffort,
  ResumeJobContext,
  StageModelSpec,
  SubmitJobRequest,
} from "./types.ts";
import { CONTRACT_VERSION, ORCHESTRATOR_RECEIPT_VERSION } from "./types.ts";
import {
  type CodingWorkflowParams,
  createLocalHeuristicFixtureCompleter,
  InlineWorkflowStepRunner,
  runAutonomousCodingPipeline,
} from "./workflow.ts";

export const MAX_JOB_SUBMIT_BYTES = 2 * 1024 * 1024;

export interface ExecutionContextLike {
  waitUntil(promise: Promise<unknown>): void;
}

export interface OrchestratorAppDeps {
  completer?: ModelCompleter;
  fetchImpl?: typeof fetch;
  createSandbox?: (
    jobId: string,
    env: OrchestratorEnv,
    requestedBackend?: "container" | "hourglass_http" | "local_git",
  ) => HourglassSandboxSession;
}

function jsonResponse(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json; charset=utf-8" },
  });
}

function errorResponse(err: unknown): Response {
  if (err instanceof GatewayProtocolError) {
    return jsonResponse(err.status, err.toBody());
  }
  return jsonResponse(500, {
    contract_version: CONTRACT_VERSION,
    error_code: "internal_error",
    message: err instanceof Error ? err.message : "internal gateway error",
    retryable: false,
  });
}

export function resolveServerCharter(env: OrchestratorEnv): CharterSpec {
  if (env.CHARTER_JSON && env.CHARTER_JSON.trim().length > 0) {
    const parsed = JSON.parse(env.CHARTER_JSON) as CharterSpec;
    validateCharterSpec(parsed);
    return parsed;
  }
  const base = defaultDeploymentCharter();
  const extraModels = [
    ...(env.ALLOWED_MODELS ? env.ALLOWED_MODELS.split(",") : []),
    env.DEFAULT_SCOUT_MODEL,
    env.DEFAULT_BUILDER_MODEL,
    env.DEFAULT_REVIEWER_MODEL,
  ]
    .map((m) => (typeof m === "string" ? m.trim() : ""))
    .filter((m) => m.length > 0);
  if (extraModels.length > 0) {
    base.allowed_models = [...new Set([...(base.allowed_models ?? []), ...extraModels])];
  }
  return base;
}

function normalizeStageSpec(
  partial: Partial<StageModelSpec> | undefined,
  fallbackProvider: ProviderName,
  fallbackModel: string,
  fallbackEffort: ReasoningEffort,
  fallbackMaxSteps: number,
  preferGateway: boolean = false,
): StageModelSpec {
  const model = (partial?.model ?? fallbackModel).trim();
  const provider =
    partial?.provider ??
    (partial?.model ? inferProviderFromModel(model, undefined, preferGateway) : fallbackProvider);
  const effort = partial?.effort ?? fallbackEffort;
  if (effort !== "low" && effort !== "medium" && effort !== "high") {
    throw new GatewayProtocolError(400, "invalid_protocol", "stage effort must be 'low', 'medium', or 'high'");
  }
  const maxSteps = partial?.max_steps ?? fallbackMaxSteps;
  if (!Number.isInteger(maxSteps) || maxSteps < 1 || maxSteps > 64) {
    throw new GatewayProtocolError(400, "invalid_protocol", "stage max_steps must be an integer in 1..=64");
  }
  const maxOutputTokens = partial?.max_output_tokens ?? 8192;
  if (!Number.isInteger(maxOutputTokens) || maxOutputTokens < 1 || maxOutputTokens > 16_384) {
    throw new GatewayProtocolError(
      400,
      "invalid_protocol",
      "stage max_output_tokens must be an integer in 1..=16384",
    );
  }
  return {
    provider,
    model,
    effort,
    max_steps: maxSteps,
    max_output_tokens: maxOutputTokens,
  };
}

function resolveStagesConfig(body: SubmitJobRequest, env: OrchestratorEnv): PipelineStagesConfig {
  const hasManagedGateway = Boolean(env.AFC_GATEWAY_URL?.trim() && env.AFC_GATEWAY_TOKEN?.trim());
  const scoutProvider =
    (env.DEFAULT_SCOUT_PROVIDER as ProviderName | undefined) ?? (hasManagedGateway ? "gateway" : "gemini");
  const scoutModel = env.DEFAULT_SCOUT_MODEL ?? "gemini-4-neon";
  const builderProvider =
    (env.DEFAULT_BUILDER_PROVIDER as ProviderName | undefined) ?? (hasManagedGateway ? "gateway" : "gemini");
  const builderModel = env.DEFAULT_BUILDER_MODEL ?? "gemini-4-neon";
  const reviewerProvider =
    (env.DEFAULT_REVIEWER_PROVIDER as ProviderName | undefined) ?? (hasManagedGateway ? "gateway" : "anthropic");
  const reviewerModel = env.DEFAULT_REVIEWER_MODEL ?? "claude-sonnet-5-5";

  const scout = normalizeStageSpec(body.stages?.scout, scoutProvider, scoutModel, "low", 8, hasManagedGateway);
  const builder = normalizeStageSpec(body.stages?.builder, builderProvider, builderModel, "high", 16, hasManagedGateway);
  const reviewer = normalizeStageSpec(body.stages?.reviewer, reviewerProvider, reviewerModel, "high", 10, hasManagedGateway);
  const fixer = body.stages?.fixer
    ? normalizeStageSpec(body.stages.fixer, builder.provider, builder.model, "high", 12, hasManagedGateway)
    : { ...builder, max_steps: 12 };

  const builderFamily = inferModelVendorFamily(builder.model, builder.provider);
  const reviewerFamily = inferModelVendorFamily(reviewer.model, reviewer.provider);

  // Enforce adversarial separation between builder and reviewer.
  if (builderFamily === reviewerFamily && builder.model === reviewer.model) {
    throw new GatewayProtocolError(
      400,
      "cross_provider_review_required",
      "reviewer stage must use an independent model/provider from builder stage",
    );
  }
  if (
    builder.provider !== "fixture" &&
    builderFamily !== "fixture" &&
    builderFamily === reviewerFamily &&
    body.metadata?.allow_same_provider_review !== "true"
  ) {
    throw new GatewayProtocolError(
      400,
      "cross_provider_review_required",
      `reviewer vendor family ('${reviewerFamily}') must differ from builder vendor family ('${builderFamily}')`,
    );
  }

  return { scout, builder, reviewer, fixer };
}

export function createOrchestratorApp(deps: OrchestratorAppDeps = {}) {
  return {
    async fetch(
      request: Request,
      env: OrchestratorEnv,
      executionCtx?: ExecutionContextLike,
    ): Promise<Response> {
      const url = new URL(request.url);

      if (request.method === "GET" && url.pathname === "/health") {
        return jsonResponse(200, {
          ok: true,
          service: "afc-hourglass-orchestrator",
          contract_version: CONTRACT_VERSION,
          receipt_version: ORCHESTRATOR_RECEIPT_VERSION,
        });
      }

      if (!env.GATEWAY_API_KEY || env.GATEWAY_API_KEY.trim().length === 0) {
        return errorResponse(
          new GatewayProtocolError(503, "gateway_unconfigured", "GATEWAY_API_KEY is not configured"),
        );
      }

      const authority = await authenticateBearerRequest(request, env.GATEWAY_API_KEY);
      if (!authority) {
        return errorResponse(
          new GatewayProtocolError(401, "unauthorized", "valid Bearer authorization token required"),
        );
      }

      const completer =
        deps.completer ??
        new MultiProviderCompleter({
          env,
          fetchImpl: deps.fetchImpl,
          fixtureCompleter: createLocalHeuristicFixtureCompleter(),
        });
      const serverCharter = resolveServerCharter(env);

      try {
        // 1. Direct AFC Governed Turn Gateway (`POST /v1/turns`)
        if (request.method === "POST" && url.pathname === "/v1/turns") {
          const rawBytes = new Uint8Array(await request.arrayBuffer());
          const response = await executeGovernedTurn(rawBytes, {
            authority,
            charter: serverCharter,
            completer,
            recordUsage: async (auth, sessionId, completion) => {
              const ledgerKey = `session:${auth.tenant_id}:${sessionId}`;
              const sessionLedger = new JobLedgerClient(env.JOB_LEDGER, ledgerKey);
              await sessionLedger.recordStandaloneTurnUsage(sessionId, completion);
            },
          });
          return jsonResponse(200, response);
        }

        // 2. Query durable per-session turn usage (`GET /v1/sessions/:session_id/usage`)
        const sessionUsageMatch = /^\/v1\/sessions\/([^/]+)\/usage$/.exec(url.pathname);
        if (request.method === "GET" && sessionUsageMatch) {
          const sessionId = decodeURIComponent(sessionUsageMatch[1]!);
          validateSessionId(sessionId);
          const ledgerKey = `session:${authority.tenant_id}:${sessionId}`;
          const sessionLedger = new JobLedgerClient(env.JOB_LEDGER, ledgerKey);
          const usageReport = await sessionLedger.getStandaloneUsage();
          return jsonResponse(200, { session_id: sessionId, ...usageReport });
        }

        // 3. Submit Autonomous Hourglass Coding Job (`POST /v1/jobs`)
        if (request.method === "POST" && url.pathname === "/v1/jobs") {
          const rawBytes = new Uint8Array(await request.arrayBuffer());
          if (rawBytes.byteLength > MAX_JOB_SUBMIT_BYTES) {
            throw new GatewayProtocolError(
              413,
              "request_too_large",
              `job submission (${rawBytes.byteLength} bytes) exceeds ${MAX_JOB_SUBMIT_BYTES}-byte limit`,
            );
          }

          let body: SubmitJobRequest;
          try {
            body = JSON.parse(new TextDecoder("utf-8").decode(rawBytes)) as SubmitJobRequest;
          } catch {
            throw new GatewayProtocolError(400, "invalid_json", "request body must be valid JSON");
          }

          if (!body || typeof body !== "object" || Array.isArray(body)) {
            throw new GatewayProtocolError(400, "invalid_protocol", "job submission must be a JSON object");
          }
          validateSessionId(body.idempotency_key);

          let priorJob: JobRecord | null = null;
          let resumeContext: ResumeJobContext | null = null;
          if (body.resume_from_job_id !== undefined && body.resume_from_job_id !== null) {
            if (typeof body.resume_from_job_id !== "string" || !/^[A-Za-z0-9_-]{4,80}$/.test(body.resume_from_job_id)) {
              throw new GatewayProtocolError(400, "invalid_protocol", "resume_from_job_id must be a valid job identifier");
            }
            const priorLedger = new JobLedgerClient(env.JOB_LEDGER, body.resume_from_job_id);
            const found = await priorLedger.get();
            if (!found || found.tenant_id !== authority.tenant_id) {
              throw new GatewayProtocolError(404, "job_not_found", `prior job '${body.resume_from_job_id}' not found`);
            }
            if (found.state === "queued" || found.state === "running") {
              throw new GatewayProtocolError(
                409,
                "resume_source_active",
                `prior job '${body.resume_from_job_id}' is still ${found.state}`,
              );
            }
            const candidateR2Key = found.artifact_key ?? `jobs/${found.job_id}/candidate.diff`;
            let hasR2Diff = false;
            let resolvedDiffText: string | null = null;
            if (env.ARTIFACTS) {
              const r2Obj = await env.ARTIFACTS.get(candidateR2Key);
              if (r2Obj) {
                resolvedDiffText = await r2Obj.text();
                hasR2Diff = true;
              }
            }
            if (!resolvedDiffText && found.candidate_diff) {
              resolvedDiffText = found.candidate_diff;
            }
            if (!resolvedDiffText || resolvedDiffText.trim().length === 0) {
              throw new GatewayProtocolError(
                422,
                "resume_diff_unavailable",
                `prior job '${body.resume_from_job_id}' has no checkpointed candidate diff to resume`,
              );
            }

            const scoutReceipt = found.stage_receipts.find((r) => r.stage === "scout");
            const implReceipts = found.stage_receipts.filter((r) => r.stage === "builder" || r.stage === "fixer");
            const firstBuilder = found.stage_receipts.find((r) => r.stage === "builder");
            const lastImpl = implReceipts.at(-1);
            const lastReceipt = found.stage_receipts.at(-1);
            const pendingReviewFindings =
              lastReceipt && lastReceipt.stage === "reviewer" && lastReceipt.review_verdict === "request_changes"
                ? lastReceipt.finish.summary
                : null;
            const combinedImplSummary =
              firstBuilder && lastImpl && firstBuilder !== lastImpl
                ? `${firstBuilder.finish.summary}\n\nPrior fixes:\n${lastImpl.finish.summary}`
                : (lastImpl?.finish.summary ?? "");

            priorJob = found;
            resumeContext = {
              prior_job_id: found.job_id,
              candidate_r2_key: hasR2Diff ? candidateR2Key : null,
              ...(hasR2Diff ? {} : { inline_candidate_diff: resolvedDiffText }),
              scout_summary: scoutReceipt?.finish.summary ?? "",
              last_implementation_summary: combinedImplSummary,
              last_verification_summary: lastImpl?.finish.verification ?? "",
              pending_review_findings: pendingReviewFindings,
            };
          }

          const hasGitHub = body.github !== undefined && body.github !== null;
          const effectiveHasGitHub = hasGitHub || Boolean(priorJob?.github_source);
          if (!effectiveHasGitHub && !priorJob && (typeof body.task !== "string" || body.task.trim().length === 0)) {
            throw new GatewayProtocolError(
              400,
              "invalid_protocol",
              "task must be a non-empty string when github source is omitted",
            );
          }
          if (body.task !== undefined && typeof body.task !== "string") {
            throw new GatewayProtocolError(400, "invalid_protocol", "task must be a string when provided");
          }

          const rawFiles = body.files ?? [];
          if (!Array.isArray(rawFiles) || (!effectiveHasGitHub && rawFiles.length === 0) || rawFiles.length > 512) {
            throw new GatewayProtocolError(
              400,
              "invalid_protocol",
              effectiveHasGitHub
                ? "files overlay must contain 0..512 workspace file entries"
                : "files must contain 1..512 workspace file entries",
            );
          }
          const normalizedFiles = rawFiles.map((f) => {
            if (!f || typeof f.path !== "string" || typeof f.content !== "string") {
              throw new GatewayProtocolError(400, "invalid_protocol", "each file requires string path and content");
            }
            let safePath: string;
            try {
              safePath = normalizeConfinedWorkspacePath(f.path).slice("/workspace/".length);
            } catch {
              throw new GatewayProtocolError(400, "invalid_path", `invalid workspace path '${f.path}'`);
            }
            return { path: safePath, content: f.content };
          });

          const effectiveCharter = body.charter ?? serverCharter;
          try {
            validateCharterSpec(effectiveCharter);
          } catch (err) {
            throw new GatewayProtocolError(
              400,
              "invalid_charter",
              err instanceof Error ? err.message : "invalid charter specification",
            );
          }

          const stages = resolveStagesConfig(body, env);
          for (const [stageName, spec] of Object.entries(stages) as Array<[string, StageModelSpec | undefined]>) {
            if (!spec) continue;
            // Server charter always retains model allowlist veto authority.
            if (!permitsModel(serverCharter, spec.model) || !permitsModel(effectiveCharter, spec.model)) {
              throw new GatewayProtocolError(
                403,
                "charter_denied",
                `stage '${stageName}' model '${spec.model}' is not permitted by authoritative charter`,
              );
            }
            if (spec.effort && !completer.supportsReasoningEffort(spec.provider, spec.model, spec.effort)) {
              throw new GatewayProtocolError(
                400,
                "unsupported_reasoning_effort",
                `stage '${stageName}' model '${spec.model}' cannot honor reasoning_effort='${spec.effort}'`,
              );
            }
            if (spec.provider === "fixture" && env.ALLOW_FIXTURE_PROVIDER !== "1") {
              throw new GatewayProtocolError(
                403,
                "provider_disabled",
                "fixture provider requires ALLOW_FIXTURE_PROVIDER=1",
              );
            }
          }

          const maxReviewRounds = body.max_review_rounds ?? 2;
          if (!Number.isInteger(maxReviewRounds) || maxReviewRounds < 1 || maxReviewRounds > 5) {
            throw new GatewayProtocolError(400, "invalid_protocol", "max_review_rounds must be an integer in 1..=5");
          }

          const maxTotalTokens = body.max_total_tokens ?? 1_500_000;
          if (!Number.isInteger(maxTotalTokens) || maxTotalTokens < 100 || maxTotalTokens > 10_000_000) {
            throw new GatewayProtocolError(
              400,
              "invalid_protocol",
              "max_total_tokens must be an integer in 100..=10000000",
            );
          }

          const { receipt: charterReceipt } = await computeCharterReceipt(effectiveCharter);
          const jobId = `job_${(await sha256Hex(`${authority.tenant_id}:${body.idempotency_key}`)).slice(0, 24)}`;
          const requestHash = await sha256Hex(
            JSON.stringify({
              resume_from_job_id: priorJob?.job_id ?? null,
              task: body.task?.trim() ?? null,
              github: body.github ?? null,
              files: normalizedFiles,
              charter_sha256: charterReceipt.sha256,
              stages,
              max_review_rounds: maxReviewRounds,
              max_total_tokens: maxTotalTokens,
              sandbox_backend: body.sandbox_backend ?? null,
            }),
          );

          const ledger = new JobLedgerClient(env.JOB_LEDGER, jobId);
          const preExisting = await ledger.get();
          if (preExisting) {
            if (preExisting.tenant_id !== authority.tenant_id || preExisting.request_hash !== requestHash) {
              throw new GatewayProtocolError(
                409,
                "idempotency_conflict",
                "idempotency_key already exists with different request parameters",
              );
            }
            return jsonResponse(200, { job: preExisting, replayed: true });
          }

          let resolvedGitHub = null;
          let resolvedTask = body.task?.trim() ?? "";
          if (priorJob?.github_source) {
            const src = priorJob.github_source;
            if (body.github && body.github.repo.trim() !== src.repo) {
              throw new GatewayProtocolError(
                400,
                "invalid_protocol",
                `github.repo '${body.github.repo}' does not match resumed job repository '${src.repo}'`,
              );
            }
            const workBranch = body.github?.work_branch
              ? validateBranchRefName(body.github.work_branch, "github.work_branch")
              : buildCleanWorkBranch(src.issue_number, src.issue_title ?? priorJob.task, jobId);
            if (workBranch === src.base_branch) {
              throw new GatewayProtocolError(
                400,
                "invalid_github_branch",
                "github.work_branch must differ from github.base_branch",
              );
            }
            resolvedGitHub = {
              ...src,
              work_branch: workBranch,
              open_pull_request: body.github?.open_pull_request ?? src.open_pull_request,
              draft_pull_request: body.github?.draft_pull_request ?? src.draft_pull_request,
              pr_title: body.github?.pr_title?.trim() || src.pr_title,
            };
            resolvedTask = body.task?.trim()
              ? `${priorJob.task}\n\nAdditional instructions:\n${body.task.trim()}`
              : priorJob.task;
          } else if (body.github) {
            const ghResolved = await resolveGitHubIntake(
              body.github,
              jobId,
              body.task,
              env,
              deps.fetchImpl,
            );
            resolvedGitHub = ghResolved.intake;
            resolvedTask = ghResolved.composedTask;
          } else if (priorJob) {
            resolvedTask = body.task?.trim()
              ? `${priorJob.task}\n\nAdditional instructions:\n${body.task.trim()}`
              : priorJob.task;
          }

          const admitted = await ledger.admit({
            job_id: jobId,
            resumed_from_job_id: priorJob?.job_id ?? null,
            tenant_id: authority.tenant_id,
            actor_id: authority.actor_id,
            idempotency_key: body.idempotency_key,
            request_hash: requestHash,
            task: resolvedTask,
            charter_receipt: charterReceipt,
            stages_config: stages,
            max_review_rounds: maxReviewRounds,
            max_total_tokens: maxTotalTokens,
            github_source: resolvedGitHub,
          });

          if (admitted.replayed) {
            return jsonResponse(200, { job: admitted.job, replayed: true });
          }

          const workflowParams: CodingWorkflowParams = {
            job_id: jobId,
            epoch: admitted.job.epoch,
            authority,
            task: resolvedTask,
            files: normalizedFiles,
            github_intake: resolvedGitHub,
            resume_context: resumeContext,
            charter: effectiveCharter,
            stages,
            max_review_rounds: maxReviewRounds,
            sandbox_backend: body.sandbox_backend,
            metadata: body.metadata,
          };

          if (env.CODING_WORKFLOW && body.metadata?.execution_mode !== "inline") {
            try {
              await env.CODING_WORKFLOW.create({
                id: jobId,
                params: workflowParams,
              });
            } catch (dispatchErr) {
              // Deterministic dispatch errors immediately transition `queued -> failed` instead of stranding in `running`.
              const failedJob = await ledger.settle(admitted.job.epoch, {
                outcome: "failed",
                error_code: "workflow_dispatch_failed",
                error_message:
                  dispatchErr instanceof Error ? dispatchErr.message : "failed to create workflow instance",
              });
              return jsonResponse(502, {
                contract_version: CONTRACT_VERSION,
                error_code: "workflow_dispatch_failed",
                message: failedJob.error_message,
                retryable: true,
                job: failedJob,
              });
            }
          } else {
            const runPromise = runAutonomousCodingPipeline(
              workflowParams,
              env,
              new InlineWorkflowStepRunner(),
              {
                completer,
                fetchImpl: deps.fetchImpl,
                createSandbox: deps.createSandbox,
              },
            );
            if (body.metadata?.await_inline === "true") {
              await runPromise;
              const updated = await ledger.get();
              return jsonResponse(202, { job: updated ?? admitted.job, replayed: false });
            }
            if (executionCtx) {
              executionCtx.waitUntil(runPromise);
            } else {
              void runPromise;
            }
          }

          return jsonResponse(202, { job: admitted.job, replayed: false });
        }

        // 4. Inspect Job State (`GET /v1/jobs/:id`)
        const jobGetMatch = /^\/v1\/jobs\/([A-Za-z0-9_-]+)$/.exec(url.pathname);
        if (request.method === "GET" && jobGetMatch) {
          const jobId = jobGetMatch[1]!;
          const ledger = new JobLedgerClient(env.JOB_LEDGER, jobId);
          const job = await ledger.get();
          if (!job || job.tenant_id !== authority.tenant_id) {
            throw new GatewayProtocolError(404, "job_not_found", `job '${jobId}' not found`);
          }
          return jsonResponse(200, { job });
        }

        // 5. Fetch Candidate Unified Diff (`GET /v1/jobs/:id/diff`)
        const jobDiffMatch = /^\/v1\/jobs\/([A-Za-z0-9_-]+)\/diff$/.exec(url.pathname);
        if (request.method === "GET" && jobDiffMatch) {
          const jobId = jobDiffMatch[1]!;
          const ledger = new JobLedgerClient(env.JOB_LEDGER, jobId);
          const job = await ledger.get();
          if (!job || job.tenant_id !== authority.tenant_id) {
            throw new GatewayProtocolError(404, "job_not_found", `job '${jobId}' not found`);
          }
          const candidateR2Key = job.artifact_key ?? `jobs/${jobId}/candidate.diff`;
          if (env.ARTIFACTS) {
            const obj = await env.ARTIFACTS.get(candidateR2Key);
            if (obj) {
              return new Response(await obj.text(), {
                status: 200,
                headers: { "content-type": "text/x-diff; charset=utf-8" },
              });
            }
          }
          if (job.candidate_diff !== null) {
            return new Response(job.candidate_diff, {
              status: 200,
              headers: { "content-type": "text/x-diff; charset=utf-8" },
            });
          }
          throw new GatewayProtocolError(404, "diff_not_available", `candidate diff not available for '${jobId}'`);
        }

        // 6. Idempotent Job Cancellation (`POST /v1/jobs/:id/cancel`)
        const jobCancelMatch = /^\/v1\/jobs\/([A-Za-z0-9_-]+)\/cancel$/.exec(url.pathname);
        if (request.method === "POST" && jobCancelMatch) {
          const jobId = jobCancelMatch[1]!;
          const ledger = new JobLedgerClient(env.JOB_LEDGER, jobId);
          const existing = await ledger.get();
          if (!existing || existing.tenant_id !== authority.tenant_id) {
            throw new GatewayProtocolError(404, "job_not_found", `job '${jobId}' not found`);
          }

          const { job, idempotent } = await ledger.cancel();

          // Best-effort proactive sandbox teardown so cancelled jobs immediately release compute.
          if (!job.resources_stopped && (job.sandbox_provider === "cloudflare-container" || job.sandbox_provider === "hourglass-http")) {
            try {
              const backendMode = job.sandbox_provider === "hourglass-http" ? "hourglass_http" : "container";
              const sandbox = deps.createSandbox
                ? deps.createSandbox(jobId, env, backendMode)
                : createHourglassSandboxSession(
                    jobId,
                    env,
                    backendMode,
                    deps.fetchImpl,
                    job.sandbox_id ?? undefined,
                  );
              const proof = await sandbox.teardownWithProof();
              if (proof.verified_stopped) {
                await ledger.recordTeardown(true, proof.receipt ?? null);
                job.resources_stopped = true;
              }
            } catch {
              // The active workflow's `finally` block also executes `teardownWithProof()`.
            }
          }

          return jsonResponse(200, { job, idempotent });
        }

        throw new GatewayProtocolError(404, "not_found", `route '${request.method} ${url.pathname}' not found`);
      } catch (err) {
        return errorResponse(err);
      }
    },
  };
}
