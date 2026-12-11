import { SecretRedactor, sha256Hex } from "./auth.ts";
import { runAfcStageLoop } from "./afc-loop.ts";
import { loadBoundedAncestorAgentsMd } from "./charter.ts";
import {
  type ChangedWorkspaceFilePayload,
  fetchGitHubTarballStream,
  parseOwnerRepo,
  publishGitHubDelivery,
} from "./github.ts";
import { createHourglassSandboxSession, type HourglassSandboxSession } from "./hourglass.ts";
import { JobLedgerClient } from "./ledger-do.ts";
import { GatewayProtocolError } from "./protocol.ts";
import { MultiProviderCompleter } from "./providers.ts";
import { publishTrailEvidence } from "./trail.ts";
import type {
  CallerAuthority,
  CharterSpec,
  GitHubDeliveryReceipt,
  ModelCompleter,
  ModelCompletionInput,
  ModelCompletionOutput,
  OrchestratorEnv,
  PipelineStagesConfig,
  ResolvedGitHubIntake,
  ResumeJobContext,
  StageReceipt,
  TrailEvidenceReceipt,
  TurnItem,
  WorkspaceFileInput,
} from "./types.ts";

export interface WorkflowStepConfig {
  retries?: {
    limit: number;
    delay: string | number;
    backoff?: "constant" | "linear" | "exponential";
  };
  timeout?: string | number;
}

export interface WorkflowStepRunner {
  do<T>(name: string, callback: () => Promise<T>): Promise<T>;
  do<T>(name: string, config: WorkflowStepConfig, callback: () => Promise<T>): Promise<T>;
}

export class InlineWorkflowStepRunner implements WorkflowStepRunner {
  readonly executedSteps: string[] = [];

  async do<T>(
    name: string,
    configOrCb: WorkflowStepConfig | (() => Promise<T>),
    maybeCb?: () => Promise<T>,
  ): Promise<T> {
    this.executedSteps.push(name);
    const cb = typeof configOrCb === "function" ? configOrCb : maybeCb!;
    return await cb();
  }
}

const IO_STEP_CONFIG: WorkflowStepConfig = {
  retries: { limit: 1, delay: "3 seconds", backoff: "constant" },
  timeout: "15 minutes",
};

const STAGE_STEP_CONFIG: WorkflowStepConfig = {
  retries: { limit: 1, delay: "3 seconds", backoff: "constant" },
  timeout: "30 minutes",
};

export interface CodingWorkflowParams {
  job_id: string;
  epoch: number;
  authority: CallerAuthority;
  task: string;
  files: WorkspaceFileInput[];
  github_intake?: ResolvedGitHubIntake | null;
  resume_context?: ResumeJobContext | null;
  charter: CharterSpec;
  stages: PipelineStagesConfig;
  max_review_rounds: number;
  sandbox_backend?: "container" | "hourglass_http" | "local_git";
  metadata?: Record<string, string>;
}

export interface PipelineRuntimeDeps {
  completer?: ModelCompleter;
  fetchImpl?: typeof fetch;
  createSandbox?: (
    jobId: string,
    env: OrchestratorEnv,
    requestedBackend?: "container" | "hourglass_http" | "local_git",
  ) => HourglassSandboxSession;
}

/**
 * Fail-closed parser for reviewer verdicts.
 * The reviewer MUST explicitly declare `VERDICT: APPROVE` or `VERDICT: REQUEST_CHANGES`
 * in `finish.summary`; ambiguous prose never silently approves a candidate diff.
 */
export function parseReviewVerdict(summary: string): "approve" | "request_changes" {
  const match = /(?:^|\n)\s*VERDICT\s*:\s*(APPROVE|APPROVED|REQUEST_CHANGES|REJECT)\b/i.exec(summary);
  if (!match || !match[1]) {
    throw new GatewayProtocolError(
      502,
      "invalid_review_verdict",
      "reviewer finish.summary must include an explicit 'VERDICT: APPROVE' or 'VERDICT: REQUEST_CHANGES' line",
    );
  }
  const token = match[1].toUpperCase();
  return token === "APPROVE" || token === "APPROVED" ? "approve" : "request_changes";
}

function collectActiveSecrets(env: OrchestratorEnv): string[] {
  return [
    env.GATEWAY_API_KEY,
    env.AFC_GATEWAY_TOKEN,
    env.OPENAI_API_KEY,
    env.ANTHROPIC_API_KEY,
    env.GEMINI_API_KEY,
    env.GITHUB_TOKEN,
    env.HOURGLASS_API_KEY,
    env.HOURGLASS_BRIDGE_API_KEY,
    env.TRAIL_STORE_TOKEN,
  ].filter((v): v is string => typeof v === "string" && v.trim().length > 0);
}

function scrubFinishPayload(
  finish: StageReceipt["finish"],
  redactor: SecretRedactor,
): StageReceipt["finish"] {
  return {
    summary: redactor.redact(finish.summary),
    verification: redactor.redact(finish.verification),
    ...(finish.changed_files ? { changed_files: finish.changed_files } : {}),
  };
}

/**
 * Deterministic multi-stage fixture completer (`ALLOW_FIXTURE_PROVIDER=1`) for offline
 * `wrangler dev --local` demonstrations and smoke tests. Drives all 4 stages through
 * genuine multi-turn `exec` + `finish` tool calls (`scout -> builder -> reviewer -> fixer -> reviewer`).
 */
export function createLocalHeuristicFixtureCompleter(): ModelCompleter {
  return {
    supportsReasoningEffort(_provider, _model, effort) {
      return effort === "low" || effort === "medium" || effort === "high";
    },
    async complete(input: ModelCompletionInput): Promise<ModelCompletionOutput> {
      const stage = input.metadata?.stage ?? "scout";
      const round = Number(input.metadata?.round ?? "1");
      const toolResults = input.items.filter(
        (item): item is Extract<TurnItem, { type: "tool_result" }> => item.type === "tool_result",
      );
      const stepIdx = toolResults.length;
      const callPrefix = `${stage}_r${round}_s${stepIdx + 1}`;

      const wrap = (items: TurnItem[]): ModelCompletionOutput => ({
        model: input.model,
        provider: "fixture",
        stop_reason: "completed",
        items,
        usage: {
          input_tokens: 180 + stepIdx * 40,
          output_tokens: 65,
          reasoning_tokens: 25,
          total_tokens: 245 + stepIdx * 40,
        },
        request_id: `req_fixture_${callPrefix}`,
      });

      if (stage === "scout") {
        if (stepIdx === 0) {
          return wrap([
            {
              type: "tool_call",
              call_id: `${callPrefix}_ls`,
              tool: { name: "exec", arguments: { command: "ls", timeout_secs: 15 } },
            },
          ]);
        }
        if (stepIdx === 1) {
          return wrap([
            {
              type: "tool_call",
              call_id: `${callPrefix}_cat`,
              tool: { name: "exec", arguments: { command: "cat src/math.js", timeout_secs: 15 } },
            },
          ]);
        }
        return wrap([
          {
            type: "tool_call",
            call_id: `${callPrefix}_finish`,
            tool: {
              name: "finish",
              arguments: {
                summary:
                  "Inspected workspace layout and src/math.js. Ready for builder to implement add(a, b) supporting positive and negative numbers.",
                verification: "Executed ls and cat src/math.js read-only with zero file modifications.",
                changed_files: [],
              },
            },
          },
        ]);
      }

      if (stage === "builder") {
        if (stepIdx === 0) {
          // Intentionally leaves a subtle negative-input guard bug on round 1 so the cross-provider
          // reviewer catches it via `node --test` and exercises the warm-sandbox fixer loop.
          return wrap([
            {
              type: "tool_call",
              call_id: `${callPrefix}_write`,
              tool: {
                name: "exec",
                arguments: {
                  command:
                    "cat <<'EOF' > src/math.js\nexport function add(a, b) {\n  if (b <= 0) return 0;\n  return a + b;\n}\nEOF",
                  timeout_secs: 20,
                },
              },
            },
          ]);
        }
        if (stepIdx === 1) {
          return wrap([
            {
              type: "tool_call",
              call_id: `${callPrefix}_smoke`,
              tool: {
                name: "exec",
                arguments: { command: "git status", timeout_secs: 15 },
              },
            },
          ]);
        }
        return wrap([
          {
            type: "tool_call",
            call_id: `${callPrefix}_finish`,
            tool: {
              name: "finish",
              arguments: {
                summary: "Implemented add(a, b) in src/math.js.",
                verification: "Verified modified file presence with git status.",
                changed_files: ["src/math.js"],
              },
            },
          },
        ]);
      }

      if (stage === "reviewer") {
        if (stepIdx === 0) {
          return wrap([
            {
              type: "tool_call",
              call_id: `${callPrefix}_diff`,
              tool: {
                name: "exec",
                arguments: { command: "git diff hourglass-baseline", timeout_secs: 20 },
              },
            },
          ]);
        }
        if (stepIdx === 1) {
          return wrap([
            {
              type: "tool_call",
              call_id: `${callPrefix}_test`,
              tool: {
                name: "exec",
                arguments: { command: "node --test", timeout_secs: 30 },
              },
            },
          ]);
        }
        const lastOut = toolResults.at(-1)?.output as { exit_code?: number; output?: string } | undefined;
        const passed = lastOut?.exit_code === 0;
        if (!passed) {
          return wrap([
            {
              type: "tool_call",
              call_id: `${callPrefix}_finish`,
              tool: {
                name: "finish",
                arguments: {
                  summary:
                    "VERDICT: REQUEST_CHANGES\nsrc/math.js contains an erroneous `if (b <= 0) return 0;` guard that breaks negative addends (`add(2, -3)` returned 0 instead of -1). Remove the guard so `return a + b;` handles all finite numbers.",
                  verification: `Ran git diff hourglass-baseline and node --test (exit_code=${String(lastOut?.exit_code ?? 1)}).`,
                  changed_files: [],
                },
              },
            },
          ]);
        }
        return wrap([
          {
            type: "tool_call",
            call_id: `${callPrefix}_finish`,
            tool: {
              name: "finish",
              arguments: {
                summary:
                  "VERDICT: APPROVE\nDiff in src/math.js cleanly implements `add(a, b)` for positive, zero, and negative inputs, and the full test suite passes.",
                verification: "Ran git diff hourglass-baseline and node --test (exit_code=0).",
                changed_files: [],
              },
            },
          },
        ]);
      }

      // `fixer` stage: runs in the same warm sandbox and repairs the exact reviewer finding.
      if (stepIdx === 0) {
        return wrap([
          {
            type: "tool_call",
            call_id: `${callPrefix}_fix`,
            tool: {
              name: "exec",
              arguments: {
                command:
                  "cat <<'EOF' > src/math.js\nexport function add(a, b) {\n  return a + b;\n}\nEOF",
                timeout_secs: 20,
              },
            },
          },
        ]);
      }
      if (stepIdx === 1) {
        return wrap([
          {
            type: "tool_call",
            call_id: `${callPrefix}_retest`,
            tool: {
              name: "exec",
              arguments: { command: "node --test", timeout_secs: 30 },
            },
          },
        ]);
      }
      return wrap([
        {
          type: "tool_call",
          call_id: `${callPrefix}_finish`,
          tool: {
            name: "finish",
            arguments: {
              summary: "Removed erroneous `b <= 0` guard in src/math.js so negative numbers sum properly.",
              verification: "Executed node --test in warm sandbox; all assertions passed (exit_code=0).",
              changed_files: ["src/math.js"],
            },
          },
        },
      ]);
    },
  };
}

/**
 * Executes the 4-stage Hourglass autonomous coding loop (`scout -> builder -> reviewer -> fixer`)
 * with checkpointed Workflow steps, read-only stage digest enforcement, cross-provider adversarial
 * review in the same warm sandbox, R2 candidate diff persistence, and mandatory two-phase teardown proof.
 */
export async function runAutonomousCodingPipeline(
  params: CodingWorkflowParams,
  env: OrchestratorEnv,
  step: WorkflowStepRunner,
  deps: PipelineRuntimeDeps = {},
): Promise<void> {
  const ledger = new JobLedgerClient(env.JOB_LEDGER, params.job_id);
  const redactor = new SecretRedactor(collectActiveSecrets(env));
  const completer =
    deps.completer ??
    new MultiProviderCompleter({
      env,
      fetchImpl: deps.fetchImpl,
      fixtureCompleter: createLocalHeuristicFixtureCompleter(),
    });
  const sandbox = deps.createSandbox
    ? deps.createSandbox(params.job_id, env, params.sandbox_backend)
    : createHourglassSandboxSession(
        params.job_id,
        env,
        params.sandbox_backend,
        deps.fetchImpl,
      );
  const inlineProjectContext = loadBoundedAncestorAgentsMd(params.files);

  let pipelineError: unknown = null;
  let lastImplementationSummary = "";
  let lastVerificationSummary = "";
  let capturedArtifact: {
    diff: string;
    diff_sha256: string;
    changed_files: string[];
    artifact_key: string | null;
    changed_file_payloads: ChangedWorkspaceFilePayload[];
  } | null = null;

  try {
    const baselineInfo = await step.do("provision-and-stage-sandbox", IO_STEP_CONFIG, async () => {
      await ledger.assertActive(params.epoch);
      let staged: { baselineTreeSha256: string };
      if (params.github_intake) {
        if (!sandbox.stageBaselineFromTarball) {
          throw new GatewayProtocolError(
            501,
            "archive_staging_unsupported",
            `sandbox backend '${sandbox.providerLabel}' cannot unpack GitHub repository tarballs`,
          );
        }
        const tarballStream = await fetchGitHubTarballStream(
          params.github_intake.repo,
          params.github_intake.base_sha,
          env,
          deps.fetchImpl,
        );
        staged = await sandbox.stageBaselineFromTarball(tarballStream, params.files);
      } else {
        staged = await sandbox.stageBaseline(params.files);
      }

      const hydratedProjectContext =
        inlineProjectContext ?? (sandbox.readOptionalAgentsMd ? await sandbox.readOptionalAgentsMd() : undefined);

      if (params.resume_context) {
        if (!sandbox.applyCandidatePatch) {
          throw new GatewayProtocolError(
            501,
            "patch_resume_unsupported",
            `sandbox backend '${sandbox.providerLabel}' cannot apply resumed candidate patches`,
          );
        }
        let resumeDiff: string | null = null;
        if (params.resume_context.candidate_r2_key && env.ARTIFACTS) {
          const obj = await env.ARTIFACTS.get(params.resume_context.candidate_r2_key);
          if (obj) {
            resumeDiff = await obj.text();
          }
        }
        if (!resumeDiff && params.resume_context.inline_candidate_diff) {
          resumeDiff = params.resume_context.inline_candidate_diff;
        }
        if (!resumeDiff || resumeDiff.trim().length === 0) {
          throw new GatewayProtocolError(
            422,
            "resume_diff_unavailable",
            `checkpointed candidate diff for '${params.resume_context.prior_job_id}' is unavailable`,
          );
        }
        await sandbox.applyCandidatePatch(resumeDiff);
        if (env.ARTIFACTS) {
          const seeded = await sandbox.captureDiffFromBaseline();
          await env.ARTIFACTS.put(`jobs/${params.job_id}/candidate.diff`, redactor.redact(seeded.diff), {
            httpMetadata: { contentType: "text/x-diff; charset=utf-8" },
            customMetadata: {
              job_id: params.job_id,
              diff_sha256: await sha256Hex(redactor.redact(seeded.diff)),
              stage: "resume-seed",
              resumed_from: params.resume_context.prior_job_id,
            },
          });
        }
      }

      const initialStage = params.resume_context
        ? params.resume_context.pending_review_findings
          ? "fixer:r1"
          : "reviewer:r1"
        : "scout";

      await ledger.transition(params.epoch, {
        state: "running",
        current_stage: initialStage,
        sandbox_id: sandbox.sandboxId,
        sandbox_provider: sandbox.providerLabel,
        baseline_tree_sha256: staged.baselineTreeSha256,
        resources_stopped: false,
      });
      return {
        baselineTreeSha256: staged.baselineTreeSha256,
        projectContext: hydratedProjectContext ?? null,
      };
    });

    const projectContext = baselineInfo.projectContext ?? undefined;
    const fixerSpec = params.stages.fixer ?? params.stages.builder;
    let scoutSummary = params.resume_context?.scout_summary ?? "";
    let fixerRoundOffset = 0;

    if (!params.resume_context) {
      // Stage 1: Read-only Scout (enforced by workspace digest verification + automatic rollback).
      scoutSummary = await step.do("stage-1-scout", STAGE_STEP_CONFIG, async () => {
        await ledger.assertActive(params.epoch);
        const startedAt = new Date().toISOString();
        const outcome = await runAfcStageLoop({
          jobId: params.job_id,
          stage: "scout",
          round: 1,
          spec: params.stages.scout,
          rolePrompt:
            "You are the read-only SCOUT stage. Batch your file reads into 2-5 cohesive `exec` commands, run existing target unit tests once to establish baseline health, and immediately call `finish` with a grounded implementation brief. Even when a task restricts writes to specific directories, you MUST perform read-only cross-boundary discovery: (1) search `/workspace` with `rg` for cross-directory callers, parsers, consumers, and negative tests referencing modified interfaces, constants, or serialized record schemas; (2) inspect sibling build, packaging, and ignore manifests in touched directories plus repository CI definitions (`.github/workflows/`, package/test scripts, `AGENTS.md`) so the builder preserves all cross-module contracts and packaging rules. Do NOT modify, create, or delete any files in `/workspace`.",
          userPrompt: `Task:\n${params.task}\n\nInspect the target files, sibling build/ignore manifests, repo-wide callers/consumers of modified contracts, and relevant baseline unit tests in /workspace (read-only, batching multiple reads per exec call), then summarize exact files, cross-boundary data contracts, packaging rules, edge cases, and verification commands for the builder.`,
          projectContext,
          authority: params.authority,
          charter: params.charter,
          completer,
          sandbox,
          redactor,
          checkActive: async () => {
            await ledger.assertActive(params.epoch);
          },
          onTurnUsage: async (sid, completion) => {
            await ledger.recordTurnUsage(sid, completion);
          },
        });

        const postScoutDigest = await sandbox.snapshotWorkspaceDigest();
        if (postScoutDigest !== baselineInfo.baselineTreeSha256) {
          await sandbox.restoreLastCheckpoint();
          throw new GatewayProtocolError(
            422,
            "readonly_stage_violation",
            "scout stage mutated workspace files; mutations were rolled back",
          );
        }

        await ledger.assertActive(params.epoch);
        const receipt: StageReceipt = {
          stage: "scout",
          round: 1,
          provider: outcome.provider,
          model: outcome.model,
          steps_used: outcome.stepsUsed,
          finish: scrubFinishPayload(outcome.finish, redactor),
          usage: outcome.usage,
          ...(outcome.gatewayRunId ? { gateway_run_id: outcome.gatewayRunId } : {}),
          ...(outcome.gatewayCharterReceipt ? { gateway_charter_receipt: outcome.gatewayCharterReceipt } : {}),
          ...(outcome.gatewayRunReceipt ? { gateway_run_receipt: outcome.gatewayRunReceipt } : {}),
          started_at: startedAt,
          completed_at: new Date().toISOString(),
        };
        await ledger.recordStage(params.epoch, receipt);
        return outcome.finish.summary;
      });

      // Stage 2: Builder implements and verifies inside `/workspace`.
      const builderOut = await step.do("stage-2-builder", STAGE_STEP_CONFIG, async () => {
        await ledger.assertActive(params.epoch);
        await sandbox.restoreLastCheckpoint();
        await ledger.transition(params.epoch, { current_stage: "builder" });
        const startedAt = new Date().toISOString();
        const outcome = await runAfcStageLoop({
          jobId: params.job_id,
          stage: "builder",
          round: 1,
          spec: params.stages.builder,
          rolePrompt:
            "You are the BUILDER stage. Implement every requirement cleanly in `/workspace` within the task's permitted write scope while honoring all cross-boundary callers/contracts, sibling build/packaging/ignore manifests, and repository CI policies surfaced by `scout`. Use neutral synthetic placeholders in test fixtures (never realistic credential strings or Basic-Auth `user:password@host` URLs), run all relevant automated test suites (including any packaging or build-context tests in touched directories) via `exec`, ensure `git status --short` has no stray untracked artifacts, and call `finish` only after verification succeeds.",
          userPrompt: `Task:\n${params.task}\n\nScout findings (cross-boundary contracts, packaging manifests, and verification commands):\n${scoutSummary}\n\nImplement the change completely within the permitted write scope, update any in-scope sibling build/ignore manifests if new runtime/install files are added, verify cross-boundary contracts and automated tests, and call finish.`,
          projectContext,
          authority: params.authority,
          charter: params.charter,
          completer,
          sandbox,
          redactor,
          checkActive: async () => {
            await ledger.assertActive(params.epoch);
          },
          onTurnUsage: async (sid, completion) => {
            await ledger.recordTurnUsage(sid, completion);
          },
        });

        await sandbox.checkpointCommit("builder-r1");
        if (env.ARTIFACTS) {
          const interim = await sandbox.captureDiffFromBaseline();
          await env.ARTIFACTS.put(`jobs/${params.job_id}/candidate.diff`, redactor.redact(interim.diff), {
            httpMetadata: { contentType: "text/x-diff; charset=utf-8" },
            customMetadata: { job_id: params.job_id, diff_sha256: await sha256Hex(redactor.redact(interim.diff)), stage: "builder-r1" },
          });
        }
        await ledger.assertActive(params.epoch);
        const scrubbedFinish = scrubFinishPayload(outcome.finish, redactor);
        const receipt: StageReceipt = {
          stage: "builder",
          round: 1,
          provider: outcome.provider,
          model: outcome.model,
          steps_used: outcome.stepsUsed,
          finish: scrubbedFinish,
          usage: outcome.usage,
          ...(outcome.gatewayRunId ? { gateway_run_id: outcome.gatewayRunId } : {}),
          ...(outcome.gatewayCharterReceipt ? { gateway_charter_receipt: outcome.gatewayCharterReceipt } : {}),
          ...(outcome.gatewayRunReceipt ? { gateway_run_receipt: outcome.gatewayRunReceipt } : {}),
          started_at: startedAt,
          completed_at: new Date().toISOString(),
        };
        await ledger.recordStage(params.epoch, receipt);
        return { summary: scrubbedFinish.summary, verification: scrubbedFinish.verification };
      });
      lastImplementationSummary = builderOut.summary;
      lastVerificationSummary = builderOut.verification;
    } else {
      lastImplementationSummary = params.resume_context.last_implementation_summary;
      lastVerificationSummary = params.resume_context.last_verification_summary;
      if (params.resume_context.pending_review_findings) {
        fixerRoundOffset = 1;
        const pendingFindings = params.resume_context.pending_review_findings;
        const resumeFixOut = await step.do("stage-2-resume-fixer", STAGE_STEP_CONFIG, async () => {
          await ledger.assertActive(params.epoch);
          await sandbox.restoreLastCheckpoint();
          await ledger.transition(params.epoch, { current_stage: "fixer:r1" });
          const startedAt = new Date().toISOString();
          const outcome = await runAfcStageLoop({
            jobId: params.job_id,
            stage: "fixer",
            round: 1,
            spec: fixerSpec,
            rolePrompt:
              "You are the FIXER stage operating in a warm `/workspace` pre-populated with the prior checkpointed candidate diff against `hourglass-baseline`. Resolve every blocking and non-blocking finding cited by the prior adversarial review within the permitted write scope while preserving cross-boundary contracts, sibling packaging/ignore manifests, and neutral synthetic test-fixture hygiene. Re-run the full relevant automated test suites via `exec`, ensure `git status --short` has no stray untracked files, and call `finish`.",
            userPrompt:
              `Task:\n${params.task}\n\n` +
              `Scout cross-boundary & packaging context:\n${scoutSummary}\n\n` +
              `Prior implementation summary:\n${lastImplementationSummary}\n\n` +
              `Prior adversarial reviewer findings to resolve:\n${pendingFindings}\n\n` +
              `Inspect the pre-applied candidate changes in /workspace (e.g. \`git status --short\` / \`git diff hourglass-baseline --stat\`), resolve every cited defect cleanly, and verify all relevant tests pass before calling finish.`,
            projectContext,
            authority: params.authority,
            charter: params.charter,
            completer,
            sandbox,
            redactor,
            checkActive: async () => {
              await ledger.assertActive(params.epoch);
            },
            onTurnUsage: async (sid, completion) => {
              await ledger.recordTurnUsage(sid, completion);
            },
          });

          await sandbox.checkpointCommit("fixer-r1");
          if (env.ARTIFACTS) {
            const interim = await sandbox.captureDiffFromBaseline();
            await env.ARTIFACTS.put(`jobs/${params.job_id}/candidate.diff`, redactor.redact(interim.diff), {
              httpMetadata: { contentType: "text/x-diff; charset=utf-8" },
              customMetadata: { job_id: params.job_id, diff_sha256: await sha256Hex(redactor.redact(interim.diff)), stage: "fixer-r1" },
            });
          }
          await ledger.assertActive(params.epoch);
          const scrubbedFinish = scrubFinishPayload(outcome.finish, redactor);
          const receipt: StageReceipt = {
            stage: "fixer",
            round: 1,
            provider: outcome.provider,
            model: outcome.model,
            steps_used: outcome.stepsUsed,
            finish: scrubbedFinish,
            usage: outcome.usage,
            started_at: startedAt,
            completed_at: new Date().toISOString(),
          };
          await ledger.recordStage(params.epoch, receipt);
          return { summary: scrubbedFinish.summary, verification: scrubbedFinish.verification };
        });
        lastImplementationSummary = lastImplementationSummary
          ? `${lastImplementationSummary}\n\nFinal review fixes:\n${resumeFixOut.summary}`
          : resumeFixOut.summary;
        lastVerificationSummary = resumeFixOut.verification;
      }
    }

    // Stage 3 & Stage 4: Cross-provider adversarial Reviewer + conditional warm-sandbox Fixer loop.
    const maxRounds = Math.max(1, params.max_review_rounds);
    let approved = false;

    for (let round = 1; round <= maxRounds; round++) {
      const reviewOutcome = await step.do(`stage-3-reviewer-r${round}`, STAGE_STEP_CONFIG, async () => {
        await ledger.transition(params.epoch, { current_stage: `reviewer:r${round}` });
        const preReviewDigest = await sandbox.snapshotWorkspaceDigest();
        const candidateSnapshot = await sandbox.captureDiffFromBaseline();
        const scrubbedDiff = redactor.redact(candidateSnapshot.diff);
        const MAX_INLINE_REVIEW_DIFF_CHARS = 32_000;
        const diffPreview =
          scrubbedDiff.length > MAX_INLINE_REVIEW_DIFF_CHARS
            ? `${scrubbedDiff.slice(0, MAX_INLINE_REVIEW_DIFF_CHARS)}\n...[diff preview truncated at ${MAX_INLINE_REVIEW_DIFF_CHARS} chars; run \`git diff hourglass-baseline -- <path>\` via exec to inspect remaining hunks]`
            : scrubbedDiff;
        const changedFilesList =
          candidateSnapshot.changed_files.length > 0
            ? candidateSnapshot.changed_files.map((p) => `- ${p}`).join("\n")
            : "(no changed files detected against hourglass-baseline)";
        const startedAt = new Date().toISOString();

        const outcome = await runAfcStageLoop({
          jobId: params.job_id,
          stage: "reviewer",
          round,
          spec: params.stages.reviewer,
          rolePrompt:
            "You are the read-only ADVERSARIAL REVIEWER stage running on an independent model. Your mandate is to actively hunt defects, omitted sub-requirements, broken cross-boundary contracts/callers, omitted sibling build/packaging/ignore manifest entries, violated structural invariants, edge-case bugs, and repository CI policy hazards — NEVER rubber-stamp or sandbag by merely re-running the builder's happy-path test command. The candidate diff is pre-loaded below so you can spend your `exec` turns on deep verification rather than boilerplate diff discovery. Do NOT modify, create, or leave behind any tracked or untracked files inside `/workspace` (any adversarial probe script MUST run in memory via `python3 -c` / `node -e` using `/tmp` `TemporaryDirectory` outside `/workspace`). Begin `finish.summary` with `VERDICT: APPROVE` or `VERDICT: REQUEST_CHANGES`.",
          userPrompt:
            `Task:\n${params.task}\n\n` +
            `Scout cross-boundary & packaging context:\n${scoutSummary}\n\n` +
            `Review round ${round} of ${maxRounds}.\n` +
            `Builder/Fixer implementation summary:\n${lastImplementationSummary}\n\n` +
            `Builder/Fixer claimed verification:\n${lastVerificationSummary}\n\n` +
            `Changed files against hourglass-baseline (${candidateSnapshot.changed_files.length}):\n${changedFilesList}\n\n` +
            `Candidate unified diff:\n\`\`\`diff\n${diffPreview}\n\`\`\`\n\n` +
            `Mandatory adversarial audit checklist (execute via batched \`exec\` calls before calling \`finish\`):\n` +
            `1. Write Scope & Preserved Invariants: Inspect \`git status --short\` and any truncated diff hunks (\`git diff hourglass-baseline -- <path>\`). Fail (\`VERDICT: REQUEST_CHANGES\`) if any out-of-scope path was modified, stray files exist, or required structural invariants (such as default build stages, environment settings, or backward-compatible signatures) were broken.\n` +
            `2. Item-by-Item Specification Matrix: Verify every deliverable, CLI/API flag, file path, symlink, target stage, digest/checksum rule, and error condition in the Task against the actual source files. Any omitted requirement, silent stub, or wrong identifier MUST result in \`VERDICT: REQUEST_CHANGES\`.\n` +
            `3. Cross-Boundary Contract & Packaging Manifest Audit: Run \`rg\` across \`/workspace\` for modified constants, exports, or serialized record schemas to verify all cross-directory consumers/parsers and negative tests remain satisfied, and check sibling build/packaging/ignore manifests in touched directories so newly added runtime or install files are not excluded from builds.\n` +
            `4. Independent Test & Adversarial Boundary Probe: Run the full relevant automated test suites AND execute at least one independent in-memory adversarial boundary probe (e.g. \`python3 -c\` or \`node -e\` operating only in \`/tmp\`, never touching \`/workspace\`) testing real execution paths, malformed inputs, edge cases, determinism, or failure handling beyond mocked happy-path tests.\n` +
            `5. Repository CI & Fixture Hygiene: Check repository CI workflow/config rules surfaced in the workspace and verify added code/tests contain neutral synthetic placeholders rather than realistic credential strings or Basic-Auth \`user:password@host\` URLs.\n\n` +
            `Do NOT edit any files in \`/workspace\`. Start \`finish.summary\` with \`VERDICT: APPROVE\` ONLY if all 5 checks pass with zero defects; otherwise start with \`VERDICT: REQUEST_CHANGES\` and list exact file/line defects and reproduction evidence for the fixer.`,
          projectContext,
          authority: params.authority,
          charter: params.charter,
          completer,
          sandbox,
          redactor,
          checkActive: async () => {
            await ledger.assertActive(params.epoch);
          },
          onTurnUsage: async (sid, completion) => {
            await ledger.recordTurnUsage(sid, completion);
          },
        });

        const postReviewDigest = await sandbox.snapshotWorkspaceDigest();
        if (postReviewDigest !== preReviewDigest) {
          await sandbox.restoreLastCheckpoint();
          throw new GatewayProtocolError(
            422,
            "readonly_stage_violation",
            `reviewer stage (round ${round}) mutated workspace files; mutations were rolled back`,
          );
        }

        const verdict = parseReviewVerdict(outcome.finish.summary);
        await ledger.assertActive(params.epoch);
        const receipt: StageReceipt = {
          stage: "reviewer",
          round,
          provider: outcome.provider,
          model: outcome.model,
          steps_used: outcome.stepsUsed,
          finish: scrubFinishPayload(outcome.finish, redactor),
          review_verdict: verdict,
          usage: outcome.usage,
          ...(outcome.gatewayRunId ? { gateway_run_id: outcome.gatewayRunId } : {}),
          ...(outcome.gatewayCharterReceipt ? { gateway_charter_receipt: outcome.gatewayCharterReceipt } : {}),
          ...(outcome.gatewayRunReceipt ? { gateway_run_receipt: outcome.gatewayRunReceipt } : {}),
          started_at: startedAt,
          completed_at: new Date().toISOString(),
        };
        await ledger.recordStage(params.epoch, receipt);
        return { verdict, summary: outcome.finish.summary };
      });

      if (reviewOutcome.verdict === "approve") {
        approved = true;
        break;
      }

      if (round >= maxRounds) {
        throw new GatewayProtocolError(
          422,
          "review_changes_unresolved",
          `candidate diff still required changes after ${maxRounds} review round(s): ${reviewOutcome.summary.slice(0, 320)}`,
        );
      }

      // Stage 4: Fixer runs in the SAME warm Hourglass sandbox without re-provisioning.
      const fixerRound = round + fixerRoundOffset;
      const fixerOut = await step.do(`stage-4-fixer-r${fixerRound}`, STAGE_STEP_CONFIG, async () => {
        await ledger.assertActive(params.epoch);
        await sandbox.restoreLastCheckpoint();
        await ledger.transition(params.epoch, { current_stage: `fixer:r${fixerRound}` });
        const startedAt = new Date().toISOString();

        const outcome = await runAfcStageLoop({
          jobId: params.job_id,
          stage: "fixer",
          round: fixerRound,
          spec: fixerSpec,
          rolePrompt:
            "You are the FIXER stage operating in the existing warm `/workspace` sandbox. Resolve every defect cited by the adversarial reviewer within the permitted write scope while preserving cross-boundary contracts, sibling packaging/ignore manifests, and neutral synthetic test-fixture hygiene. Re-run the full relevant automated test suites via `exec`, ensure `git status --short` has no stray untracked files, and call `finish`.",
          userPrompt:
            `Task:\n${params.task}\n\n` +
            `Scout cross-boundary & packaging context:\n${scoutSummary}\n\n` +
            `Adversarial reviewer findings (round ${round}):\n${reviewOutcome.summary}\n\n` +
            `Resolve every cited defect in /workspace and verify all relevant tests pass before calling finish.`,
          projectContext,
          authority: params.authority,
          charter: params.charter,
          completer,
          sandbox,
          redactor,
          checkActive: async () => {
            await ledger.assertActive(params.epoch);
          },
          onTurnUsage: async (sid, completion) => {
            await ledger.recordTurnUsage(sid, completion);
          },
        });

        await sandbox.checkpointCommit(`fixer-r${fixerRound}`);
        if (env.ARTIFACTS) {
          const interim = await sandbox.captureDiffFromBaseline();
          await env.ARTIFACTS.put(`jobs/${params.job_id}/candidate.diff`, redactor.redact(interim.diff), {
            httpMetadata: { contentType: "text/x-diff; charset=utf-8" },
            customMetadata: { job_id: params.job_id, diff_sha256: await sha256Hex(redactor.redact(interim.diff)), stage: `fixer-r${fixerRound}` },
          });
        }
        await ledger.assertActive(params.epoch);
        const scrubbedFinish = scrubFinishPayload(outcome.finish, redactor);
        const receipt: StageReceipt = {
          stage: "fixer",
          round: fixerRound,
          provider: outcome.provider,
          model: outcome.model,
          steps_used: outcome.stepsUsed,
          finish: scrubbedFinish,
          usage: outcome.usage,
          ...(outcome.gatewayRunId ? { gateway_run_id: outcome.gatewayRunId } : {}),
          ...(outcome.gatewayCharterReceipt ? { gateway_charter_receipt: outcome.gatewayCharterReceipt } : {}),
          ...(outcome.gatewayRunReceipt ? { gateway_run_receipt: outcome.gatewayRunReceipt } : {}),
          started_at: startedAt,
          completed_at: new Date().toISOString(),
        };
        await ledger.recordStage(params.epoch, receipt);
        return { summary: scrubbedFinish.summary, verification: scrubbedFinish.verification };
      });
      lastImplementationSummary = params.resume_context?.last_implementation_summary
        ? `${params.resume_context.last_implementation_summary}\n\nFinal review fixes:\n${fixerOut.summary}`
        : fixerOut.summary;
      lastVerificationSummary = fixerOut.verification;
    }

    if (!approved) {
      throw new GatewayProtocolError(422, "review_changes_unresolved", "candidate was not approved by reviewer");
    }

    capturedArtifact = await step.do("capture-candidate-and-persist-r2", IO_STEP_CONFIG, async () => {
      await ledger.assertActive(params.epoch);
      const captured = await sandbox.captureDiffFromBaseline();
      const scrubbedDiff = redactor.redact(captured.diff);
      const retainedDiffSha256 = await sha256Hex(scrubbedDiff);
      let artifactKey: string | null = null;
      if (env.ARTIFACTS) {
        artifactKey = `jobs/${params.job_id}/candidate.diff`;
        await env.ARTIFACTS.put(artifactKey, scrubbedDiff, {
          httpMetadata: { contentType: "text/x-diff; charset=utf-8" },
          customMetadata: {
            job_id: params.job_id,
            diff_sha256: retainedDiffSha256,
          },
        });
      }
      const changedPayloads =
        params.github_intake && params.github_intake.push_branch !== false && sandbox.collectChangedFilePayloads
          ? await sandbox.collectChangedFilePayloads()
          : [];
      for (const file of changedPayloads) {
        if (file.content_base64) {
          const binary = atob(file.content_base64);
          const bytes = Uint8Array.from(binary, (c) => c.charCodeAt(0));
          const content = new TextDecoder().decode(bytes);
          if (redactor.redact(content) !== content) {
            throw new GatewayProtocolError(422, "candidate_contains_secret", "candidate file contains a secret and cannot be delivered");
          }
        }
      }
      const inlineDiff =
        artifactKey && scrubbedDiff.length > 256_000 ? null : scrubbedDiff;
      return {
        diff: inlineDiff ?? "",
        diff_sha256: retainedDiffSha256,
        changed_files: captured.changed_files,
        artifact_key: artifactKey,
        changed_file_payloads: changedPayloads,
      };
    });
  } catch (err) {
    pipelineError = err;
  } finally {
    let teardownReceipt: Record<string, unknown> | null = null;
    try {
      const proof = await step.do("teardown-sandbox-with-proof", IO_STEP_CONFIG, async () => {
        const teardownProof = await sandbox.teardownWithProof();
        await ledger.recordTeardown(teardownProof.verified_stopped, teardownProof.receipt ?? null);
        return teardownProof;
      });
      teardownReceipt = proof.receipt ?? null;
    } catch (teardownErr) {
      await ledger.recordTeardown(false);
      if (!pipelineError) {
        pipelineError = teardownErr;
      }
    }

    const requireTrail = params.metadata?.require_trail_evidence === "true";
    if (!pipelineError && requireTrail && (!env.TRAIL_STORE_URL?.trim() || !env.TRAIL_STORE_TOKEN?.trim())) {
      pipelineError = new GatewayProtocolError(422, "trail_evidence_unavailable", "required Trail configuration is missing");
    }
    if (!pipelineError && requireTrail) {
      try {
        const repo = params.github_intake?.repo ?? params.metadata?.trail_repository?.trim();
        const anchor = params.github_intake?.base_sha ?? params.metadata?.trail_head_sha?.trim();
        if (!repo || !anchor || !/^[0-9a-f]{40}$/i.test(anchor)) {
          throw new GatewayProtocolError(422, "trail_evidence_unavailable", "required Trail source identity is missing or invalid");
        }
        parseOwnerRepo(repo);
      } catch (err) {
        pipelineError = err;
      }
    }
    let githubDelivery: GitHubDeliveryReceipt | null = null;
    if (!pipelineError && capturedArtifact && params.github_intake && params.github_intake.push_branch !== false) {
      try {
        githubDelivery = await step.do("publish-github-delivery", IO_STEP_CONFIG, async () => {
          await ledger.assertActive(params.epoch);
          return await publishGitHubDelivery({
            intake: params.github_intake!,
            changedFiles: capturedArtifact!.changed_file_payloads,
            builderSummary: lastImplementationSummary || "Implemented verified changes.",
            verificationSummary: lastVerificationSummary || "Verified via automated test suite.",
            env,
            fetchImpl: deps.fetchImpl,
          });
        });
      } catch (deliveryErr) {
        pipelineError = deliveryErr;
      }
    }

    let trailEvidence: TrailEvidenceReceipt | null = null;
    if (!pipelineError && capturedArtifact && env.TRAIL_STORE_URL && env.TRAIL_STORE_TOKEN) {
      try {
        trailEvidence = await step.do("publish-trail-evidence", IO_STEP_CONFIG, async () => {
          const snapshot = await ledger.get();
          if (!snapshot) {
            return null;
          }
          let candidateDiff = capturedArtifact!.diff;
          if (!candidateDiff && capturedArtifact!.artifact_key) {
            const artifact = await env.ARTIFACTS?.get(capturedArtifact!.artifact_key);
            if (!artifact) throw new GatewayProtocolError(422, "candidate_diff_unavailable", "retained candidate diff is unavailable");
            candidateDiff = await artifact.text();
          }
          if (await sha256Hex(candidateDiff) !== capturedArtifact!.diff_sha256) {
            throw new GatewayProtocolError(422, "candidate_diff_digest_mismatch", "retained candidate diff digest does not match");
          }
          return await publishTrailEvidence({
            job: snapshot,
            candidateDiff,
            changedFiles: capturedArtifact!.changed_files,
            sandboxReceipt: teardownReceipt,
            githubIntake: params.github_intake,
            githubDelivery,
            metadata: params.metadata,
            env,
            fetchImpl: deps.fetchImpl,
          });
        });
      } catch (trailErr) {
        if (requireTrail) {
          pipelineError = trailErr;
        }
      }
    }

    if (!pipelineError && requireTrail && !trailEvidence) {
      pipelineError = new GatewayProtocolError(422, "trail_evidence_unavailable", "required Trail evidence was not published");
    }
    if (!pipelineError && capturedArtifact) {
      await ledger.settle(params.epoch, {
        outcome: "completed",
        candidate_diff: capturedArtifact.diff,
        candidate_diff_sha256: capturedArtifact.diff_sha256,
        artifact_key: capturedArtifact.artifact_key,
        changed_files: capturedArtifact.changed_files,
        github_delivery: githubDelivery,
        trail_evidence: trailEvidence,
      });
    } else if (pipelineError) {
      const rawMessage =
        pipelineError instanceof Error ? pipelineError.message : "unexpected autonomous pipeline error";
      const errCode =
        pipelineError instanceof GatewayProtocolError
          ? pipelineError.errorCode
          : rawMessage.includes("did not call finish within")
            ? "step_limit_exceeded"
            : rawMessage.includes("mutated workspace files")
              ? "readonly_stage_violation"
              : "internal_pipeline_error";
      try {
        await ledger.settle(params.epoch, {
          outcome: "failed",
          error_code: errCode,
          error_message: redactor.redact(rawMessage),
        });
      } catch {
        // If epoch already advanced due to concurrent cancellation, `/cancel` has already sealed terminal state.
      }
    }
  }
}
