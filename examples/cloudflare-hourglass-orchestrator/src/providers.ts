import { EXEC_TOOL_JSON_SCHEMA, FINISH_TOOL_JSON_SCHEMA, GatewayProtocolError, modelsMatch } from "./protocol.ts";
import type {
  CharterReceipt,
  ClosedStageRunLease,
  CodeToolCall,
  ModelCompleter,
  ModelCompletionInput,
  ModelCompletionOutput,
  OrchestratorEnv,
  PromptChannels,
  ProviderName,
  ReasoningEffort,
  StageRunLeaseContext,
  StopReason,
  TokenUsage,
  TurnItem,
} from "./types.ts";
import { CONTRACT_VERSION } from "./types.ts";

interface ActiveGatewayRunLease {
  sessionId: string;
  workloadId: string;
  model: string;
  runId: string;
  runToken: string;
  turnsEndpoint: string;
  completeEndpoint: string;
  charterReceipt: CharterReceipt | null;
}

function normalizeGatewayTurnItem(raw: Record<string, unknown>): TurnItem {
  const type = String(raw.type ?? "");
  if (type === "text") {
    const role = raw.role === "assistant" ? "assistant" : raw.role === "system" ? "system" : "user";
    return {
      type: "text",
      role,
      content: String(raw.content ?? ""),
    };
  }
  if (type === "assistant_text") {
    const phase =
      raw.phase === "commentary" || raw.phase === "final_answer" ? raw.phase : undefined;
    return {
      type: "assistant_text",
      text: String(raw.text ?? ""),
      ...(phase ? { phase } : {}),
    };
  }
  if (type === "tool_call") {
    const toolObj = (raw.tool ?? {}) as Record<string, unknown>;
    return {
      type: "tool_call",
      call_id: String(raw.call_id ?? ""),
      tool: parseToolCallArguments(String(toolObj.name ?? ""), toolObj.arguments ?? {}),
    };
  }
  if (type === "tool_result") {
    return {
      type: "tool_result",
      call_id: String(raw.call_id ?? ""),
      output: raw.output ?? null,
    };
  }
  if (type === "opaque_reasoning") {
    const summaries = Array.isArray(raw.summary)
      ? raw.summary.filter((s): s is string => typeof s === "string")
      : undefined;
    return {
      type: "opaque_reasoning",
      provider: String(raw.provider ?? "gateway"),
      ...(typeof raw.id === "string" && raw.id.length > 0 ? { id: raw.id } : {}),
      ...(summaries && summaries.length > 0 ? { summary: summaries } : {}),
      ...(typeof raw.opaque_state === "string" && raw.opaque_state.length > 0
        ? { opaque_state: raw.opaque_state }
        : {}),
    };
  }
  throw new GatewayProtocolError(502, "invalid_model_output", `gateway returned unknown TurnItem type '${type}'`);
}

export interface HttpProviderCompleterOptions {
  env: OrchestratorEnv;
  fetchImpl?: typeof fetch;
  maxRetries?: number;
  baseBackoffMs?: number;
  sleep?: (ms: number) => Promise<void>;
}

const defaultSleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

function orderedChannelBlocks(channels: PromptChannels): Array<{ label: string; text: string }> {
  const out: Array<{ label: string; text: string }> = [];
  if (channels.charter) {
    out.push({ label: "charter", text: channels.charter });
  }
  out.push({ label: "protocol", text: channels.protocol });
  if (channels.project_context) {
    out.push({ label: "project_context", text: channels.project_context });
  }
  return out;
}

function parseToolCallArguments(name: string, rawArgs: unknown): CodeToolCall {
  let parsed: Record<string, unknown>;
  if (typeof rawArgs === "string") {
    try {
      parsed = JSON.parse(rawArgs) as Record<string, unknown>;
    } catch {
      throw new GatewayProtocolError(502, "invalid_model_output", `tool '${name}' arguments were not valid JSON`);
    }
  } else if (rawArgs && typeof rawArgs === "object" && !Array.isArray(rawArgs)) {
    parsed = rawArgs as Record<string, unknown>;
  } else {
    throw new GatewayProtocolError(502, "invalid_model_output", `tool '${name}' arguments must be an object`);
  }

  if (name === "exec") {
    return {
      name: "exec",
      arguments: {
        command: typeof parsed.command === "string" ? parsed.command : "",
        ...(parsed.timeout_secs !== undefined && parsed.timeout_secs !== null
          ? { timeout_secs: Number(parsed.timeout_secs) }
          : {}),
      },
    };
  }
  if (name === "finish") {
    return {
      name: "finish",
      arguments: {
        summary: typeof parsed.summary === "string" ? parsed.summary : "",
        verification: typeof parsed.verification === "string" ? parsed.verification : "",
        ...(Array.isArray(parsed.changed_files)
          ? { changed_files: parsed.changed_files.map((v) => String(v)) }
          : {}),
      },
    };
  }
  throw new GatewayProtocolError(
    502,
    "invalid_model_output",
    `upstream model invoked unknown tool '${name}'`,
  );
}

function resolveProviderBaseUrl(
  provider: "openai" | "anthropic" | "gemini",
  env: OrchestratorEnv,
): string {
  const cfGateway = env.CF_AI_GATEWAY_BASE_URL?.trim().replace(/\/+$/, "");
  if (provider === "openai") {
    return (
      env.OPENAI_BASE_URL?.trim().replace(/\/+$/, "") ||
      (cfGateway ? `${cfGateway}/openai` : "https://api.openai.com")
    );
  }
  if (provider === "anthropic") {
    return (
      env.ANTHROPIC_BASE_URL?.trim().replace(/\/+$/, "") ||
      (cfGateway ? `${cfGateway}/anthropic` : "https://api.anthropic.com")
    );
  }
  return (
    env.GEMINI_BASE_URL?.trim().replace(/\/+$/, "") ||
    (cfGateway ? `${cfGateway}/google-ai-studio` : "https://generativelanguage.googleapis.com")
  );
}

/**
 * Multi-provider upstream adapter supporting OpenAI Responses API, Anthropic Messages API,
 * and Google Gemini `generateContent` API (optionally routed via Cloudflare AI Gateway),
 * with transport-only exponential backoff retries.
 */
export class MultiProviderCompleter implements ModelCompleter {
  private readonly env: OrchestratorEnv;
  private readonly fetchImpl: typeof fetch;
  private readonly maxRetries: number;
  private readonly baseBackoffMs: number;
  private readonly sleep: (ms: number) => Promise<void>;
  private readonly fixtureCompleter?: ModelCompleter;
  private readonly activeGatewayLeases = new Map<string, ActiveGatewayRunLease>();

  constructor(options: HttpProviderCompleterOptions & { fixtureCompleter?: ModelCompleter }) {
    this.env = options.env;
    const rawFetch = options.fetchImpl;
    this.fetchImpl = rawFetch ? ((input, init) => rawFetch(input, init)) : ((input, init) => globalThis.fetch(input, init));
    this.maxRetries = options.maxRetries ?? 2;
    this.baseBackoffMs = options.baseBackoffMs ?? 250;
    this.sleep = options.sleep ?? defaultSleep;
    this.fixtureCompleter = options.fixtureCompleter;
  }

  supportsReasoningEffort(provider: ProviderName, model: string, effort: ReasoningEffort): boolean {
    if (provider === "fixture") {
      return this.fixtureCompleter?.supportsReasoningEffort(provider, model, effort) ?? true;
    }
    const lower = model.toLowerCase();
    // Pre-reasoning legacy models fail closed rather than silently ignoring effort.
    if (lower.includes("gpt-4o-mini") || lower.includes("claude-3-haiku")) {
      return false;
    }
    return effort === "low" || effort === "medium" || effort === "high";
  }

  private requireGatewayConfig(): { gatewayUrl: string; gatewayToken: string } {
    const gatewayUrl = this.env.AFC_GATEWAY_URL?.trim().replace(/\/+$/, "");
    const gatewayToken = this.env.AFC_GATEWAY_TOKEN?.trim();
    if (!gatewayUrl || !gatewayToken) {
      throw new GatewayProtocolError(
        503,
        "missing_provider_credential",
        "AFC_GATEWAY_URL and AFC_GATEWAY_TOKEN are required for gateway provider",
      );
    }
    return { gatewayUrl, gatewayToken };
  }

  async openStageRun(ctx: StageRunLeaseContext): Promise<void> {
    const { gatewayUrl, gatewayToken } = this.requireGatewayConfig();
    const configuredBudgetCents = Number(this.env.AFC_RUN_MAX_BUDGET_CENTS ?? "");
    const maxBudgetCents =
      Number.isSafeInteger(configuredBudgetCents) && configuredBudgetCents > 0
        ? configuredBudgetCents
        : undefined;
    const { data } = await this.fetchJson(
      `${gatewayUrl}/v1/runs`,
      {
        method: "POST",
        headers: {
          authorization: `Bearer ${gatewayToken}`,
          "content-type": "application/json",
          accept: "application/json",
        },
        body: JSON.stringify({
          idempotency_key: ctx.sessionId,
          session_id: ctx.sessionId,
          workload_id: ctx.workloadId,
          model: ctx.model,
          max_steps: ctx.maxSteps,
          max_output_tokens: ctx.maxOutputTokens,
          ...(maxBudgetCents !== undefined ? { max_budget_cents: maxBudgetCents } : {}),
        }),
      },
      "afc-gateway",
    );

    const runId = typeof data.run_id === "string" ? data.run_id.trim() : "";
    const runToken = typeof data.run_token === "string" ? data.run_token.trim() : "";
    if (!runId || !runToken) {
      throw new GatewayProtocolError(
        502,
        "invalid_gateway_lease",
        "AFC gateway /v1/runs response missing run_id or run_token",
      );
    }
    const turnsEndpoint =
      typeof data.turns_endpoint === "string" && data.turns_endpoint.trim().length > 0
        ? data.turns_endpoint.trim()
        : `${gatewayUrl}/v1/turns`;
    const completeEndpoint =
      typeof data.complete_endpoint === "string" && data.complete_endpoint.trim().length > 0
        ? data.complete_endpoint.trim()
        : `${gatewayUrl}/v1/runs/${encodeURIComponent(runId)}/complete`;
    const rawCharter = data.charter_receipt as Record<string, unknown> | undefined;
    const charterReceipt: CharterReceipt | null =
      rawCharter &&
      typeof rawCharter.id === "string" &&
      typeof rawCharter.revision === "string" &&
      typeof rawCharter.sha256 === "string"
        ? { id: rawCharter.id, revision: rawCharter.revision, sha256: rawCharter.sha256 }
        : null;

    this.activeGatewayLeases.set(ctx.sessionId, {
      sessionId: ctx.sessionId,
      workloadId: ctx.workloadId,
      model: ctx.model,
      runId,
      runToken,
      turnsEndpoint,
      completeEndpoint,
      charterReceipt,
    });
  }

  async closeStageRun(
    sessionId: string,
    state: "completed" | "aborted",
    closeReason?: string,
  ): Promise<ClosedStageRunLease | null> {
    const lease = this.activeGatewayLeases.get(sessionId);
    if (!lease) {
      return null;
    }
    const { gatewayToken } = this.requireGatewayConfig();
    let data: Record<string, unknown>;
    let attempt = 0;
    while (true) {
      try {
        ({ data } = await this.fetchJson(
          lease.completeEndpoint,
          {
            method: "POST",
            headers: {
              authorization: `Bearer ${gatewayToken}`,
              "content-type": "application/json",
              accept: "application/json",
            },
            body: JSON.stringify({
              state,
              close_reason: closeReason ?? state,
            }),
          },
          "afc-gateway",
        ));
        break;
      } catch (err) {
        if (!(err instanceof GatewayProtocolError) || !err.retryable || attempt >= this.maxRetries) {
          const failure = new GatewayProtocolError(502, "gateway_settlement_unconfirmed", "Gateway run settlement could not be confirmed");
          Object.defineProperty(failure, "cause", { value: err });
          throw failure;
        }
        await this.sleep(Math.min(30_000, this.baseBackoffMs * 2 ** attempt++));
      }
    }
    const receipt =
      data.receipt && typeof data.receipt === "object" && !Array.isArray(data.receipt)
        ? (data.receipt as Record<string, unknown>)
        : data;
    if (receipt.run_id !== lease.runId || receipt.state !== state ||
        typeof receipt.receipt_sha256 !== "string" || !/^[0-9a-f]{64}$/.test(receipt.receipt_sha256)) {
      throw new GatewayProtocolError(502, "invalid_gateway_receipt", "Gateway settlement receipt is missing or does not match the run and state");
    }
    this.activeGatewayLeases.delete(sessionId);
    return {
      run_id: lease.runId,
      charter_receipt: lease.charterReceipt,
      receipt,
    };
  }

  async complete(input: ModelCompletionInput): Promise<ModelCompletionOutput> {
    if (input.provider === "fixture") {
      if (this.env.ALLOW_FIXTURE_PROVIDER !== "1" || !this.fixtureCompleter) {
        throw new GatewayProtocolError(403, "provider_disabled", "fixture provider is not enabled");
      }
      return await this.fixtureCompleter.complete(input);
    }

    let attempt = 0;
    while (true) {
      try {
        if (input.provider === "gateway") {
          return await this.completeGateway(input);
        }
        if (input.provider === "openai") {
          return await this.completeOpenAi(input);
        }
        if (input.provider === "anthropic") {
          return await this.completeAnthropic(input);
        }
        if (input.provider === "gemini") {
          return await this.completeGemini(input);
        }
        throw new GatewayProtocolError(400, "unknown_provider", `unsupported provider '${input.provider}'`);
      } catch (err) {
        const isRetryable = err instanceof GatewayProtocolError && err.retryable;
        if (!isRetryable || attempt >= this.maxRetries) {
          throw err;
        }
        const delayMs = Math.min(30_000, this.baseBackoffMs * 2 ** attempt);
        attempt++;
        await this.sleep(delayMs);
      }
    }
  }

  private async fetchJson(
    url: string,
    init: RequestInit,
    providerLabel: string,
  ): Promise<{ status: number; headers: Headers; data: Record<string, unknown> }> {
    let response: Response;
    try {
      response = await this.fetchImpl(url, init);
    } catch (err) {
      throw new GatewayProtocolError(
        502,
        "upstream_transport_error",
        `${providerLabel} transport error: ${err instanceof Error ? err.message : "network failure"}`,
        true,
      );
    }

    let parsed: Record<string, unknown> = {};
    try {
      parsed = (await response.json()) as Record<string, unknown>;
    } catch {
      // Handled via status check below.
    }

    if (!response.ok) {
      const retryable = response.status === 429 || response.status >= 500;
      const errCode =
        response.status === 401 || response.status === 403
          ? "upstream_auth_error"
          : response.status === 429
            ? "upstream_rate_limited"
            : response.status >= 500
              ? "upstream_5xx"
              : "upstream_4xx";
      const errObj = parsed.error as Record<string, unknown> | string | undefined;
      const detail =
        typeof parsed.message === "string" && parsed.message.trim().length > 0
          ? parsed.message
          : typeof errObj === "string"
            ? errObj
            : errObj && typeof errObj.message === "string"
              ? errObj.message
              : "";
      const suffix = detail ? `: ${detail.slice(0, 280)}` : "";
      throw new GatewayProtocolError(
        response.status >= 500 ? 502 : response.status,
        errCode,
        `${providerLabel} returned HTTP ${response.status}${suffix}`,
        retryable,
      );
    }

    return { status: response.status, headers: response.headers, data: parsed };
  }

  private async completeGateway(input: ModelCompletionInput): Promise<ModelCompletionOutput> {
    const sessionId =
      typeof input.metadata?.session_id === "string" && input.metadata.session_id.trim().length > 0
        ? input.metadata.session_id.trim()
        : `turn_${crypto.randomUUID().replace(/-/g, "").slice(0, 16)}`;
    const hasStageLease = this.activeGatewayLeases.has(sessionId);
    if (!hasStageLease) {
      await this.openStageRun({
        sessionId,
        workloadId: input.metadata?.job_id ?? sessionId,
        model: input.model,
        maxSteps: Number(input.metadata?.max_steps ?? "1") || 1,
        maxOutputTokens: input.max_output_tokens,
      });
    }

    const lease = this.activeGatewayLeases.get(sessionId)!;
    let turnSucceeded = false;
    let turnError: unknown;
    try {
      const outboundItems = input.items.map((item) =>
        normalizeGatewayTurnItem(item as unknown as Record<string, unknown>),
      );
      const forceFinish = input.metadata?.force_finish === "true";
      // ServerResolved AFC gateways inject their authoritative charter on `/v1/turns` and reject client-supplied `channels.charter`.
      const body: Record<string, unknown> = {
        contract_version: CONTRACT_VERSION,
        session_id: lease.sessionId,
        model: input.model,
        channels: {
          protocol: input.channels.protocol,
          ...(input.channels.project_context ? { project_context: input.channels.project_context } : {}),
        },
        items: outboundItems,
        ...(forceFinish
          ? {
              tools: [
                {
                  type: "function",
                  name: "finish",
                  description:
                    "Complete the task with a summary and verification report. Must be the sole tool call in its turn.",
                  parameters: FINISH_TOOL_JSON_SCHEMA,
                },
              ],
            }
          : {}),
        max_output_tokens: input.max_output_tokens,
        ...(input.reasoning_effort ? { reasoning_effort: input.reasoning_effort } : {}),
        ...(input.metadata ? { metadata: input.metadata } : {}),
      };

      const { data, headers } = await this.fetchJson(
        lease.turnsEndpoint,
        {
          method: "POST",
          headers: {
            authorization: `Bearer ${lease.runToken}`,
            "content-type": "application/json",
            accept: "application/json",
          },
          body: JSON.stringify(body),
        },
        "afc-gateway",
      );

      const rawItems = Array.isArray(data.items) ? (data.items as Array<Record<string, unknown>>) : [];
      const items = rawItems.map((entry) => normalizeGatewayTurnItem(entry));

      const usageObj = (data.usage ?? {}) as Record<string, unknown>;
      const inputTokens = Number(usageObj.input_tokens ?? 0);
      const outputTokens = Number(usageObj.output_tokens ?? 0);
      const cachedTokens = Number(usageObj.cached_input_tokens ?? usageObj.cache_read_tokens ?? 0);
      const usage: TokenUsage = {
        input_tokens: inputTokens,
        output_tokens: outputTokens,
        ...(usageObj.reasoning_tokens !== undefined
          ? { reasoning_tokens: Number(usageObj.reasoning_tokens) }
          : {}),
        ...(cachedTokens > 0 ? { cached_input_tokens: cachedTokens } : {}),
        total_tokens:
          usageObj.total_tokens !== undefined ? Number(usageObj.total_tokens) : inputTokens + outputTokens,
      };

      const rawStop = data.stop_reason;
      let stopReason: StopReason = "completed";
      if (typeof rawStop === "string") {
        if (
          rawStop === "completed" ||
          rawStop === "max_tokens" ||
          rawStop === "refusal" ||
          rawStop === "content_filter" ||
          rawStop === "incomplete"
        ) {
          stopReason = rawStop;
        } else {
          stopReason = { other: rawStop };
        }
      } else if (rawStop && typeof rawStop === "object" && "other" in rawStop) {
        stopReason = { other: String((rawStop as { other?: unknown }).other ?? "unknown") };
      }

      const rawCharter = data.charter_receipt as Record<string, unknown> | undefined;
      if (
        rawCharter &&
        typeof rawCharter.id === "string" &&
        typeof rawCharter.revision === "string" &&
        typeof rawCharter.sha256 === "string"
      ) {
        lease.charterReceipt = {
          id: rawCharter.id,
          revision: rawCharter.revision,
          sha256: rawCharter.sha256,
        };
      }

      const confirmedCandidate =
        typeof data.confirmed_model === "string" && data.confirmed_model.trim().length > 0
          ? data.confirmed_model.trim()
          : null;
      const reportedModel =
        confirmedCandidate && modelsMatch(input.model, confirmedCandidate)
          ? confirmedCandidate
          : String(data.model ?? input.model);

      turnSucceeded = true;
      return {
        model: reportedModel,
        provider: String(data.provider ?? "gateway"),
        stop_reason: stopReason,
        items,
        usage,
        request_id: String(data.request_id ?? headers.get("x-request-id") ?? crypto.randomUUID()),
        ...(lease.charterReceipt ? { charter_receipt: lease.charterReceipt } : {}),
        ...(data.billing && typeof data.billing === "object" && !Array.isArray(data.billing)
          ? { billing: data.billing as Record<string, unknown> }
          : {}),
      };
    } catch (err) {
      turnError = err;
      throw err;
    } finally {
      if (!hasStageLease) {
        try {
          await this.closeStageRun(sessionId, turnSucceeded ? "completed" : "aborted");
        } catch (closeErr) {
          if (!turnError) throw closeErr;
          const failure = new GatewayProtocolError(502, "gateway_settlement_unconfirmed", "Gateway run settlement failed after a turn error");
          Object.defineProperty(failure, "cause", { value: turnError });
          Object.defineProperty(failure, "closeError", { value: closeErr });
          throw failure;
        }
      }
    }
  }

  private async completeOpenAi(input: ModelCompletionInput): Promise<ModelCompletionOutput> {
    const apiKey = this.env.OPENAI_API_KEY?.trim();
    if (!apiKey) {
      throw new GatewayProtocolError(503, "missing_provider_credential", "OPENAI_API_KEY is not configured");
    }

    // Preserve 3-channel separation as three distinct developer/system items (never merged or demoted to user).
    const responseInput: Array<Record<string, unknown>> = orderedChannelBlocks(input.channels).map((ch) => ({
      type: "message",
      role: "developer",
      content: [{ type: "input_text", text: ch.text }],
    }));

    for (const item of input.items) {
      if (item.type === "text") {
        responseInput.push({
          type: "message",
          role: item.role,
          content: [
            {
              type: item.role === "assistant" ? "output_text" : "input_text",
              text: item.content,
            },
          ],
        });
      } else if (item.type === "assistant_text") {
        responseInput.push({
          type: "message",
          role: "assistant",
          content: [{ type: "output_text", text: item.text }],
        });
      } else if (item.type === "tool_call") {
        responseInput.push({
          type: "function_call",
          call_id: item.call_id,
          name: item.tool.name,
          arguments: JSON.stringify(item.tool.arguments),
        });
      } else if (item.type === "tool_result") {
        responseInput.push({
          type: "function_call_output",
          call_id: item.call_id,
          output: JSON.stringify(item.output),
        });
      } else if (item.type === "opaque_reasoning" && item.provider === "openai") {
        responseInput.push({
          type: "reasoning",
          ...(item.id ? { id: item.id } : {}),
          summary: (item.summary ?? []).map((text) => ({ type: "summary_text", text })),
          ...(item.opaque_state ? { encrypted_content: item.opaque_state } : {}),
        });
      }
    }

    const forceFinish = input.metadata?.force_finish === "true";
    const body: Record<string, unknown> = {
      model: input.model,
      store: false,
      max_output_tokens: input.max_output_tokens,
      tool_choice: forceFinish ? { type: "function", name: "finish" } : "required",
      parallel_tool_calls: false,
      include: ["reasoning.encrypted_content"],
      ...(input.reasoning_effort ? { reasoning: { effort: input.reasoning_effort } } : {}),
      tools: [
        {
          type: "function",
          name: "exec",
          description: "Execute a bounded shell command in /workspace.",
          parameters: EXEC_TOOL_JSON_SCHEMA,
        },
        {
          type: "function",
          name: "finish",
          description: "Complete the task with a summary and verification report.",
          parameters: FINISH_TOOL_JSON_SCHEMA,
        },
      ],
      input: responseInput,
    };

    const baseUrl = resolveProviderBaseUrl("openai", this.env);
    const { data, headers } = await this.fetchJson(
      `${baseUrl}/v1/responses`,
      {
        method: "POST",
        headers: {
          authorization: `Bearer ${apiKey}`,
          "content-type": "application/json",
        },
        body: JSON.stringify(body),
      },
      "openai",
    );

    const items: TurnItem[] = [];
    const outputList = Array.isArray(data.output) ? (data.output as Array<Record<string, unknown>>) : [];
    for (const entry of outputList) {
      if (entry.type === "function_call") {
        const callId = String(entry.call_id ?? entry.id ?? "");
        const tool = parseToolCallArguments(String(entry.name ?? ""), entry.arguments);
        items.push({ type: "tool_call", call_id: callId, tool });
      } else if (entry.type === "message" && Array.isArray(entry.content)) {
        for (const part of entry.content as Array<Record<string, unknown>>) {
          if (part.type === "output_text" && typeof part.text === "string" && part.text.length > 0) {
            items.push({ type: "assistant_text", text: part.text });
          }
        }
      } else if (entry.type === "reasoning") {
        const summaries = Array.isArray(entry.summary)
          ? (entry.summary as Array<Record<string, unknown>>)
              .map((s) => (typeof s.text === "string" ? s.text : ""))
              .filter(Boolean)
          : [];
        items.push({
          type: "opaque_reasoning",
          provider: "openai",
          ...(typeof entry.id === "string" ? { id: entry.id } : {}),
          ...(summaries.length > 0 ? { summary: summaries } : {}),
          ...(typeof entry.encrypted_content === "string" ? { opaque_state: entry.encrypted_content } : {}),
        });
      }
    }

    const usageObj = (data.usage ?? {}) as Record<string, unknown>;
    const outputDetails = (usageObj.output_tokens_details ?? {}) as Record<string, unknown>;
    const inputDetails = (usageObj.input_tokens_details ?? {}) as Record<string, unknown>;
    const usage: TokenUsage = {
      input_tokens: Number(usageObj.input_tokens ?? 0),
      output_tokens: Number(usageObj.output_tokens ?? 0),
      ...(outputDetails.reasoning_tokens !== undefined
        ? { reasoning_tokens: Number(outputDetails.reasoning_tokens) }
        : {}),
      ...(inputDetails.cached_tokens !== undefined
        ? { cached_input_tokens: Number(inputDetails.cached_tokens) }
        : {}),
      ...(usageObj.total_tokens !== undefined ? { total_tokens: Number(usageObj.total_tokens) } : {}),
    };

    const status = String(data.status ?? "completed");
    const incompleteDetails = (data.incomplete_details ?? {}) as Record<string, unknown>;
    let stopReason: StopReason = "completed";
    if (status === "incomplete") {
      stopReason = incompleteDetails.reason === "max_output_tokens" ? "max_tokens" : "incomplete";
    } else if (status !== "completed") {
      stopReason = { other: status };
    }

    return {
      model: String(data.model ?? input.model),
      provider: "openai",
      stop_reason: stopReason,
      items,
      usage,
      request_id: String(data.id ?? headers.get("x-request-id") ?? crypto.randomUUID()),
    };
  }

  private async completeAnthropic(input: ModelCompletionInput): Promise<ModelCompletionOutput> {
    const apiKey = this.env.ANTHROPIC_API_KEY?.trim();
    if (!apiKey) {
      throw new GatewayProtocolError(503, "missing_provider_credential", "ANTHROPIC_API_KEY is not configured");
    }

    // Three separate system blocks preserve 3-channel separation without string merging;
    // mark the final block cacheable so multi-turn agent loops reuse prompt cache automatically.
    const rawChannels = orderedChannelBlocks(input.channels);
    const systemBlocks = rawChannels.map((ch, idx) => ({
      type: "text",
      text: ch.text,
      ...(idx === rawChannels.length - 1 ? { cache_control: { type: "ephemeral" } } : {}),
    }));

    const messages: Array<{ role: "user" | "assistant"; content: Array<Record<string, unknown>> }> = [];
    const pushBlock = (role: "user" | "assistant", block: Record<string, unknown>) => {
      const last = messages.at(-1);
      if (last && last.role === role) {
        last.content.push(block);
      } else {
        messages.push({ role, content: [block] });
      }
    };

    for (const item of input.items) {
      if (item.type === "text" && (item.role === "user" || item.role === "assistant")) {
        pushBlock(item.role, { type: "text", text: item.content });
      } else if (item.type === "assistant_text") {
        pushBlock("assistant", { type: "text", text: item.text });
      } else if (item.type === "opaque_reasoning" && item.provider === "anthropic" && item.opaque_state) {
        // Replay only Anthropic-scoped signed thinking / redacted_thinking blocks.
        if (item.opaque_state.trim().startsWith("{")) {
          pushBlock("assistant", JSON.parse(item.opaque_state) as Record<string, unknown>);
        } else {
          pushBlock("assistant", {
            type: "thinking",
            thinking: (item.summary ?? []).join("\n"),
            signature: item.opaque_state,
          });
        }
      } else if (item.type === "tool_call") {
        pushBlock("assistant", {
          type: "tool_use",
          id: item.call_id,
          name: item.tool.name,
          input: item.tool.arguments,
        });
      } else if (item.type === "tool_result") {
        pushBlock("user", {
          type: "tool_result",
          tool_use_id: item.call_id,
          content: JSON.stringify(item.output),
        });
      }
    }

    if (input.metadata?.force_finish === "true") {
      pushBlock("user", {
        type: "text",
        text: "FINAL STEP BUDGET REACHED: Do NOT invoke exec. You MUST invoke finish now as your sole tool call with your complete summary and verification.",
      });
    }

    const useThinking = input.reasoning_effort !== undefined;
    const lowerModel = input.model.toLowerCase();
    const legacyBudgetThinking =
      lowerModel.startsWith("claude-3-") ||
      lowerModel.includes("-4-5") ||
      lowerModel.includes("-4-1") ||
      lowerModel.includes("-4-0");
    const budgetMap: Record<ReasoningEffort, number> = { low: 1024, medium: 4096, high: 8192 };
    const budgetTokens = input.reasoning_effort ? budgetMap[input.reasoning_effort] : 0;

    const body: Record<string, unknown> = {
      model: input.model,
      max_tokens:
        useThinking && legacyBudgetThinking
          ? Math.max(input.max_output_tokens, budgetTokens + 4096)
          : input.max_output_tokens,
      system: systemBlocks,
      messages,
      tools: [
        {
          name: "exec",
          description: "Execute a bounded shell command in /workspace.",
          input_schema: EXEC_TOOL_JSON_SCHEMA,
        },
        {
          name: "finish",
          description: "Complete the task with a summary and verification report.",
          input_schema: FINISH_TOOL_JSON_SCHEMA,
        },
      ],
      ...(useThinking
        ? legacyBudgetThinking
          ? {
              thinking: { type: "enabled", budget_tokens: budgetTokens },
              tool_choice: { type: "auto" },
            }
          : {
              thinking: { type: "adaptive" },
              output_config: { effort: input.reasoning_effort },
              tool_choice: { type: "auto" },
            }
        : {
            tool_choice: { type: "any" },
          }),
    };

    const baseUrl = resolveProviderBaseUrl("anthropic", this.env);
    const { data, headers } = await this.fetchJson(
      `${baseUrl}/v1/messages`,
      {
        method: "POST",
        headers: {
          "x-api-key": apiKey,
          "anthropic-version": "2023-06-01",
          "content-type": "application/json",
        },
        body: JSON.stringify(body),
      },
      "anthropic",
    );

    const items: TurnItem[] = [];
    const contentBlocks = Array.isArray(data.content) ? (data.content as Array<Record<string, unknown>>) : [];
    for (const block of contentBlocks) {
      if (
        (block.type === "thinking" && typeof block.signature === "string") ||
        (block.type === "redacted_thinking" && typeof block.data === "string")
      ) {
        items.push({
          type: "opaque_reasoning",
          provider: "anthropic",
          ...(typeof block.thinking === "string" && block.thinking.length > 0
            ? { summary: [block.thinking] }
            : {}),
          opaque_state: JSON.stringify(block),
        });
      } else if (block.type === "text" && typeof block.text === "string" && block.text.length > 0) {
        items.push({ type: "assistant_text", text: block.text });
      } else if (block.type === "tool_use") {
        items.push({
          type: "tool_call",
          call_id: String(block.id ?? ""),
          tool: parseToolCallArguments(String(block.name ?? ""), block.input),
        });
      }
    }

    const usageObj = (data.usage ?? {}) as Record<string, unknown>;
    const inputTokens = Number(usageObj.input_tokens ?? 0);
    const outputTokens = Number(usageObj.output_tokens ?? 0);
    const cacheRead = Number(usageObj.cache_read_input_tokens ?? 0);
    const usage: TokenUsage = {
      input_tokens: inputTokens,
      output_tokens: outputTokens,
      ...(cacheRead > 0 ? { cached_input_tokens: cacheRead } : {}),
      total_tokens: inputTokens + outputTokens,
    };

    const rawStop = String(data.stop_reason ?? "end_turn");
    const stopReason: StopReason =
      rawStop === "tool_use" || rawStop === "end_turn"
        ? "completed"
        : rawStop === "max_tokens"
          ? "max_tokens"
          : rawStop === "refusal"
            ? "refusal"
            : { other: rawStop };

    return {
      model: String(data.model ?? input.model),
      provider: "anthropic",
      stop_reason: stopReason,
      items,
      usage,
      request_id: String(data.id ?? headers.get("request-id") ?? crypto.randomUUID()),
    };
  }

  private async completeGemini(input: ModelCompletionInput): Promise<ModelCompletionOutput> {
    const apiKey = this.env.GEMINI_API_KEY?.trim();
    if (!apiKey) {
      throw new GatewayProtocolError(503, "missing_provider_credential", "GEMINI_API_KEY is not configured");
    }
    if (!/^[A-Za-z0-9._-]+$/.test(input.model)) {
      throw new GatewayProtocolError(400, "invalid_model_name", "invalid Gemini model name");
    }

    // Map call_id -> tool name and pending thoughtSignature for correlated functionCall / functionResponse parts.
    const toolNameByCallId = new Map<string, string>();
    const pendingCallSignatures = new Map<string, string>();
    for (const item of input.items) {
      if (item.type === "tool_call") {
        toolNameByCallId.set(item.call_id, item.tool.name);
      }
    }

    const contents: Array<{ role: "user" | "model"; parts: Array<Record<string, unknown>> }> = [];
    const pushPart = (role: "user" | "model", part: Record<string, unknown>) => {
      const last = contents.at(-1);
      if (last && last.role === role) {
        last.parts.push(part);
      } else {
        contents.push({ role, parts: [part] });
      }
    };

    for (const item of input.items) {
      if (item.type === "text") {
        pushPart(item.role === "assistant" ? "model" : "user", { text: item.content });
      } else if (item.type === "assistant_text") {
        pushPart("model", { text: item.text });
      } else if (item.type === "opaque_reasoning" && item.provider === "gemini") {
        const summaries = item.summary ?? [];
        if (summaries.length === 0 && item.id && item.opaque_state && toolNameByCallId.has(item.id)) {
          pendingCallSignatures.set(item.id, item.opaque_state);
          continue;
        }
        if (summaries.length === 0) {
          if (item.opaque_state) {
            pushPart("model", { thought: true, text: "", thoughtSignature: item.opaque_state });
          }
        } else {
          for (let idx = 0; idx < summaries.length; idx++) {
            const part: Record<string, unknown> = { thought: true, text: summaries[idx]! };
            if (idx === summaries.length - 1 && item.opaque_state) {
              part.thoughtSignature = item.opaque_state;
            }
            pushPart("model", part);
          }
        }
      } else if (item.type === "tool_call") {
        const part: Record<string, unknown> = {
          functionCall: {
            id: item.call_id,
            name: item.tool.name,
            args: item.tool.arguments,
          },
        };
        const sig = pendingCallSignatures.get(item.call_id);
        if (sig) {
          part.thoughtSignature = sig;
          pendingCallSignatures.delete(item.call_id);
        }
        pushPart("model", part);
      } else if (item.type === "tool_result") {
        const responsePayload =
          item.output && typeof item.output === "object" && !Array.isArray(item.output)
            ? item.output
            : { result: item.output };
        pushPart("user", {
          functionResponse: {
            id: item.call_id,
            name: toolNameByCallId.get(item.call_id) ?? "exec",
            response: responsePayload,
          },
        });
      }
    }

    const levelMap: Record<ReasoningEffort, string> = {
      low: "LOW",
      medium: "MEDIUM",
      high: "HIGH",
    };
    const budgetMap: Record<ReasoningEffort, number> = {
      low: 1024,
      medium: 4096,
      high: 8192,
    };
    const isGemini25 = input.model.toLowerCase().includes("gemini-2.5");

    const body: Record<string, unknown> = {
      systemInstruction: {
        parts: orderedChannelBlocks(input.channels).map((ch) => ({ text: ch.text })),
      },
      contents,
      tools: [
        {
          functionDeclarations: [
            {
              name: "exec",
              description: "Execute a bounded shell command in /workspace.",
              parameters: {
                type: "OBJECT",
                properties: {
                  command: {
                    type: "STRING",
                    description: "Non-empty shell command executed in /workspace.",
                  },
                  timeout_secs: {
                    type: "INTEGER",
                    description: "Optional command timeout in seconds (>= 1).",
                  },
                },
                required: ["command"],
              },
            },
            {
              name: "finish",
              description:
                "Complete the task with a summary and verification report. Must be the sole tool call in its turn.",
              parameters: {
                type: "OBJECT",
                properties: {
                  summary: {
                    type: "STRING",
                    description: "Concise summary of what was accomplished or found.",
                  },
                  verification: {
                    type: "STRING",
                    description: "Exact verification commands executed and their observed outcome.",
                  },
                  changed_files: {
                    type: "ARRAY",
                    items: { type: "STRING" },
                    description: "Workspace-relative file paths modified during this stage.",
                  },
                },
                required: ["summary", "verification"],
              },
            },
          ],
        },
      ],
      toolConfig: {
        functionCallingConfig: {
          mode: "ANY",
          allowedFunctionNames: input.metadata?.force_finish === "true" ? ["finish"] : ["exec", "finish"],
        },
      },
      generationConfig: {
        maxOutputTokens: input.max_output_tokens,
        ...(input.reasoning_effort
          ? {
              thinkingConfig: isGemini25
                ? { includeThoughts: true, thinkingBudget: budgetMap[input.reasoning_effort] }
                : { includeThoughts: true, thinkingLevel: levelMap[input.reasoning_effort] },
            }
          : {}),
      },
    };

    const baseUrl = resolveProviderBaseUrl("gemini", this.env);
    // Header-only auth (`x-goog-api-key`) — never leak API keys into URL query params.
    const { data, headers } = await this.fetchJson(
      `${baseUrl}/v1beta/models/${encodeURIComponent(input.model)}:generateContent`,
      {
        method: "POST",
        headers: {
          "x-goog-api-key": apiKey,
          "content-type": "application/json",
        },
        body: JSON.stringify(body),
      },
      "gemini",
    );

    const candidates = Array.isArray(data.candidates) ? (data.candidates as Array<Record<string, unknown>>) : [];
    const candidate = candidates[0] ?? {};
    const content = (candidate.content ?? {}) as Record<string, unknown>;
    const parts = Array.isArray(content.parts) ? (content.parts as Array<Record<string, unknown>>) : [];

    const items: TurnItem[] = [];
    let callCounter = 0;
    for (const part of parts) {
      const isThought = part.thought === true;
      const thoughtSig = typeof part.thoughtSignature === "string" ? part.thoughtSignature : undefined;

      if (isThought) {
        items.push({
          type: "opaque_reasoning",
          provider: "gemini",
          ...(typeof part.text === "string" && part.text.length > 0 ? { summary: [part.text] } : {}),
          ...(thoughtSig ? { opaque_state: thoughtSig } : {}),
        });
        continue;
      }

      if (part.functionCall && typeof part.functionCall === "object") {
        const fc = part.functionCall as Record<string, unknown>;
        callCounter++;
        const callId =
          typeof fc.id === "string" && /^[A-Za-z0-9_-]+$/.test(fc.id)
            ? fc.id
            : `gemini_call_${callCounter}_${crypto.randomUUID().slice(0, 8)}`;
        if (thoughtSig) {
          items.push({
            type: "opaque_reasoning",
            provider: "gemini",
            id: callId,
            opaque_state: thoughtSig,
          });
        }
        items.push({
          type: "tool_call",
          call_id: callId,
          tool: parseToolCallArguments(String(fc.name ?? ""), fc.args ?? {}),
        });
      } else if (typeof part.text === "string" && part.text.length > 0) {
        if (thoughtSig) {
          items.push({
            type: "opaque_reasoning",
            provider: "gemini",
            opaque_state: thoughtSig,
          });
        }
        items.push({ type: "assistant_text", text: part.text });
      }
    }

    const usageMeta = (data.usageMetadata ?? {}) as Record<string, unknown>;
    const usage: TokenUsage = {
      input_tokens: Number(usageMeta.promptTokenCount ?? 0),
      output_tokens: Number(usageMeta.candidatesTokenCount ?? 0),
      ...(usageMeta.thoughtsTokenCount !== undefined
        ? { reasoning_tokens: Number(usageMeta.thoughtsTokenCount) }
        : {}),
      ...(usageMeta.cachedContentTokenCount !== undefined
        ? { cached_input_tokens: Number(usageMeta.cachedContentTokenCount) }
        : {}),
      ...(usageMeta.totalTokenCount !== undefined ? { total_tokens: Number(usageMeta.totalTokenCount) } : {}),
    };

    const finishReason = String(candidate.finishReason ?? "STOP");
    const stopReason: StopReason =
      finishReason === "STOP"
        ? "completed"
        : finishReason === "MAX_TOKENS"
          ? "max_tokens"
          : finishReason === "SAFETY" || finishReason === "PROHIBITED_CONTENT"
            ? "content_filter"
            : { other: finishReason };

    return {
      model: String(data.modelVersion ?? input.model),
      provider: "gemini",
      stop_reason: stopReason,
      items,
      usage,
      request_id: String(data.responseId ?? headers.get("x-request-id") ?? crypto.randomUUID()),
    };
  }
}

export type ScriptedTurnHandler = (
  input: ModelCompletionInput,
  callIndex: number,
) => Promise<ModelCompletionOutput> | ModelCompletionOutput;

/**
 * Deterministic programmable completer for automated unit tests and offline `wrangler dev` verification.
 */
export class ScriptedModelCompleter implements ModelCompleter {
  private readonly handler: ScriptedTurnHandler;
  private readonly unsupportedEfforts: Set<string>;
  private callCount = 0;

  constructor(handler: ScriptedTurnHandler, unsupportedEfforts: Iterable<string> = []) {
    this.handler = handler;
    this.unsupportedEfforts = new Set(unsupportedEfforts);
  }

  supportsReasoningEffort(provider: ProviderName, model: string, effort: ReasoningEffort): boolean {
    return !this.unsupportedEfforts.has(`${provider}:${model}:${effort}`) && !this.unsupportedEfforts.has(effort);
  }

  async complete(input: ModelCompletionInput): Promise<ModelCompletionOutput> {
    const idx = this.callCount++;
    return await this.handler(input, idx);
  }
}
