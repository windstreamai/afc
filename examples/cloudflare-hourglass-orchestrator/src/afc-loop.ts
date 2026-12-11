import { SecretRedactor, truncateUtf8 } from "./auth.ts";
import {
  codeSpaceProtocolPrompt,
  executeGovernedTurn,
  GatewayProtocolError,
  INTERNAL_STAGE_MAX_REQUEST_BYTES,
  parseTurnOutput,
} from "./protocol.ts";
import type {
  CallerAuthority,
  CharterReceipt,
  CharterSpec,
  FinishPayload,
  ModelCompleter,
  ModelCompletionOutput,
  StageModelSpec,
  StageName,
  TokenUsage,
  TurnItem,
} from "./types.ts";
import { CONTRACT_VERSION } from "./types.ts";

export interface SandboxExecResult {
  exit_code: number;
  output: string;
  timed_out: boolean;
  duration_ms: number;
}

export interface StageSandboxExecutor {
  exec(command: string, timeoutSecs?: number): Promise<SandboxExecResult>;
  keepAlive?(): Promise<void>;
}

export interface RunAfcStageOptions {
  jobId: string;
  stage: StageName;
  round: number;
  spec: StageModelSpec;
  rolePrompt: string;
  userPrompt: string;
  projectContext?: string;
  authority: CallerAuthority;
  charter: CharterSpec;
  completer: ModelCompleter;
  sandbox: StageSandboxExecutor;
  redactor: SecretRedactor;
  checkActive: () => Promise<void>;
  onTurnUsage: (sessionId: string, completion: ModelCompletionOutput) => Promise<void>;
}

export interface RunAfcStageOutcome {
  stage: StageName;
  round: number;
  provider: string;
  model: string;
  stepsUsed: number;
  finish: FinishPayload;
  usage: TokenUsage;
  charterReceipt: CharterReceipt;
  gatewayRunId?: string | null;
  gatewayCharterReceipt?: CharterReceipt | null;
  gatewayRunReceipt?: Record<string, unknown> | null;
  history: TurnItem[];
}

export function addTokenUsage(a: TokenUsage, b?: TokenUsage): TokenUsage {
  if (!b) {
    return { ...a };
  }
  const input_tokens = a.input_tokens + b.input_tokens;
  const output_tokens = a.output_tokens + b.output_tokens;
  const reasoning = (a.reasoning_tokens ?? 0) + (b.reasoning_tokens ?? 0);
  const cached = (a.cached_input_tokens ?? 0) + (b.cached_input_tokens ?? 0);
  return {
    input_tokens,
    output_tokens,
    ...(reasoning > 0 ? { reasoning_tokens: reasoning } : {}),
    ...(cached > 0 ? { cached_input_tokens: cached } : {}),
    total_tokens: input_tokens + output_tokens,
  };
}

/**
 * Executes one bounded `code` space AFC loop (`exec` + `finish`) for a pipeline stage.
 * Every turn passes through `executeGovernedTurn` so Charter model allowlists, 3-channel
 * prompt separation, usage-before-validation accounting, and 1:1 `call_id` history
 * invariants are enforced identically on every internal and external turn.
 */
export async function runAfcStageLoop(options: RunAfcStageOptions): Promise<RunAfcStageOutcome> {
  const maxSteps = options.spec.max_steps ?? 12;
  const maxOutputTokens = options.spec.max_output_tokens ?? 8192;
  const sessionId = `${options.jobId}:${options.stage}:r${options.round}`;

  const history: TurnItem[] = [
    {
      type: "text",
      role: "user",
      content: options.userPrompt,
    },
  ];

  let aggregatedUsage: TokenUsage = { input_tokens: 0, output_tokens: 0, total_tokens: 0 };
  let lastReceipt: CharterReceipt | null = null;
  let resolvedProvider: string = options.spec.provider;
  let stageCompleted = false;
  let pendingOutcome: Omit<RunAfcStageOutcome, "gatewayRunId" | "gatewayCharterReceipt" | "gatewayRunReceipt"> | null =
    null;

  const useGatewayRunLease =
    options.spec.provider === "gateway" && typeof options.completer.openStageRun === "function";
  if (useGatewayRunLease) {
    await options.completer.openStageRun!({
      sessionId,
      workloadId: options.jobId,
      model: options.spec.model,
      maxSteps,
      maxOutputTokens,
    });
  }

  let closedLease: {
    run_id: string;
    charter_receipt?: CharterReceipt | null;
    receipt?: Record<string, unknown> | null;
  } | null = null;
  let stageError: unknown;

  try {
    for (let step = 1; step <= maxSteps; step++) {
      await options.checkActive();

      const turnRequest = {
        contract_version: CONTRACT_VERSION,
        session_id: sessionId,
        model: options.spec.model,
        channels: {
          protocol: codeSpaceProtocolPrompt(options.rolePrompt),
          ...(options.projectContext ? { project_context: options.projectContext } : {}),
        },
        items: history,
        max_output_tokens: maxOutputTokens,
        ...(options.spec.effort ? { reasoning_effort: options.spec.effort } : {}),
        metadata: {
          job_id: options.jobId,
          stage: options.stage,
          round: String(options.round),
          step: String(step),
          max_steps: String(maxSteps),
          provider: options.spec.provider,
          ...(step === maxSteps && maxSteps > 1 ? { force_finish: "true" } : {}),
        },
      };

      const heartbeat =
        typeof options.sandbox.keepAlive === "function"
          ? setInterval(() => {
              void options.sandbox.keepAlive?.().catch(() => {});
            }, 4000)
          : null;

      let response;
      try {
        response = await executeGovernedTurn(JSON.stringify(turnRequest), {
          authority: options.authority,
          charter: options.charter,
          completer: options.completer,
          providerOverride: options.spec.provider,
          maxRequestBytes: INTERNAL_STAGE_MAX_REQUEST_BYTES,
          recordUsage: async (_auth, sid, completion) => {
            aggregatedUsage = addTokenUsage(aggregatedUsage, completion.usage);
            await options.onTurnUsage(sid, completion);
          },
        });
      } finally {
        if (heartbeat !== null) {
          clearInterval(heartbeat);
        }
      }

      lastReceipt = response.charter_receipt;
      resolvedProvider = response.provider;

      // Append all validated assistant turn items to history.
      for (const item of response.items) {
        history.push(item);
      }

      const { calls } = parseTurnOutput(response.items);

      // Check for terminal `finish` (already guaranteed to be sole call by `parseTurnOutput`).
      if (calls.length === 1 && calls[0]!.tool.name === "finish") {
        stageCompleted = true;
        pendingOutcome = {
          stage: options.stage,
          round: options.round,
          provider: resolvedProvider,
          model: response.model,
          stepsUsed: step,
          finish: calls[0]!.tool.arguments,
          usage: aggregatedUsage,
          charterReceipt: lastReceipt,
          history,
        };
        break;
      }

      // Execute all `exec` calls sequentially in `/workspace`, recording 1:1 `tool_result` items
      // even if cancellation occurs mid-batch.
      let cancelledError: unknown = null;
      for (const call of calls) {
        if (call.tool.name !== "exec") {
          continue;
        }
        if (cancelledError) {
          history.push({
            type: "tool_result",
            call_id: call.call_id,
            output: {
              status: "cancelled",
              output: "command skipped because job was cancelled",
              exit_code: 130,
              timed_out: false,
            },
          });
          continue;
        }

        try {
          await options.checkActive();
        } catch (err) {
          cancelledError = err;
          history.push({
            type: "tool_result",
            call_id: call.call_id,
            output: {
              status: "cancelled",
              output: "command skipped because job was cancelled",
              exit_code: 130,
              timed_out: false,
            },
          });
          continue;
        }

        const execHeartbeat =
          typeof options.sandbox.keepAlive === "function"
            ? setInterval(() => {
                void options.sandbox.keepAlive?.().catch(() => {});
              }, 4000)
            : null;
        let execResult;
        try {
          const boundedTimeoutSecs = Math.max(
            5,
            Math.min(180, call.tool.arguments.timeout_secs ?? 90),
          );
          execResult = await options.sandbox.exec(
            call.tool.arguments.command,
            boundedTimeoutSecs,
          );
        } finally {
          if (execHeartbeat !== null) {
            clearInterval(execHeartbeat);
          }
        }
        const scrubbed = options.redactor.redact(execResult.output);
        const truncated = truncateUtf8(scrubbed);
        const remainingTurns = maxSteps - step;
        const budgetNotice =
          remainingTurns === 1
            ? `FINAL TURN NEXT (${step}/${maxSteps} steps used): do NOT call exec again; you MUST call finish as your sole tool call on the next turn.`
            : remainingTurns <= 3
              ? `${remainingTurns} turns remaining in this stage (${step}/${maxSteps} used): wrap up verification and prepare to call finish.`
              : undefined;

        history.push({
          type: "tool_result",
          call_id: call.call_id,
          output: {
            output: truncated.text,
            exit_code: execResult.exit_code,
            timed_out: execResult.timed_out,
            truncated: truncated.truncated,
            duration_ms: execResult.duration_ms,
            ...(budgetNotice ? { step_budget_notice: budgetNotice } : {}),
          },
        });
      }

      if (cancelledError) {
        throw cancelledError;
      }
    }

    if (!pendingOutcome) {
      throw new GatewayProtocolError(
        422,
        "step_limit_exceeded",
        `stage '${options.stage}' (round ${options.round}) did not call finish within ${maxSteps} steps`,
      );
    }
  } catch (err) {
    stageError = err;
    throw err;
  } finally {
    if (useGatewayRunLease && typeof options.completer.closeStageRun === "function") {
      try {
        closedLease = await options.completer.closeStageRun(
          sessionId,
          stageCompleted ? "completed" : "aborted",
          stageCompleted ? "completed" : "aborted",
        );
      } catch (closeErr) {
        if (!stageError) throw closeErr;
        const failure = new GatewayProtocolError(502, "gateway_settlement_unconfirmed", `Gateway run settlement failed: ${closeErr instanceof Error ? closeErr.message : "unknown error"}`);
        Object.defineProperty(failure, "cause", { value: stageError });
        Object.defineProperty(failure, "closeError", { value: closeErr });
        throw failure;
      }
    }
  }

  return {
    ...pendingOutcome,
    ...(closedLease
      ? {
          gatewayRunId: closedLease.run_id,
          gatewayCharterReceipt: closedLease.charter_receipt ?? null,
          gatewayRunReceipt: closedLease.receipt ?? null,
        }
      : {}),
  };
}
