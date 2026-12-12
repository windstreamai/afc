import { injectServerCharter, permitsModel } from "./charter.ts";
import type {
  CallerAuthority,
  CharterSpec,
  CodeToolCall,
  GatewayErrorBody,
  GatewayTurnRequest,
  GatewayTurnResponse,
  ModelCompleter,
  ModelCompletionOutput,
  ProviderName,
  ReasoningEffort,
  TurnItem,
} from "./types.ts";
import { CONTRACT_VERSION } from "./types.ts";

export const DEFAULT_GATEWAY_MAX_REQUEST_BYTES = 512 * 1024;
export const INTERNAL_STAGE_MAX_REQUEST_BYTES = 4 * 1024 * 1024;
export const MAX_HISTORY_ITEMS = 240;
export const MAX_CONTENT_BYTES = 200_000;
export const MAX_OPAQUE_STATE_BYTES = 400_000;
export const MAX_CALL_ID_LEN = 256;
export const MAX_CHANGED_FILES = 256;
export const MAX_FILE_PATH_BYTES = 4_096;

const encoder = new TextEncoder();

export class GatewayProtocolError extends Error {
  readonly status: number;
  readonly errorCode: string;
  readonly retryable: boolean;

  constructor(status: number, errorCode: string, message: string, retryable: boolean = false) {
    super(message);
    this.name = "GatewayProtocolError";
    this.status = status;
    this.errorCode = errorCode;
    this.retryable = retryable;
  }

  toBody(): GatewayErrorBody {
    return {
      contract_version: CONTRACT_VERSION,
      error_code: this.errorCode,
      message: this.message,
      retryable: this.retryable,
    };
  }
}

export function codeSpaceProtocolPrompt(roleHint?: string): string {
  const extra = roleHint ? `\n\nStage role:\n${roleHint.trim()}` : "";
  return (
    "You operate in the bounded `code` functional space.\n" +
    "Only two tools exist: `exec` and `finish`.\n" +
    "- Use `exec` (`{\"command\": \"...\", \"timeout_secs\": 60}`) to inspect files, apply edits, and run verification commands in `/workspace`.\n" +
    "- Plain text replies without a tool call are rejected by the protocol validator.\n" +
    "- When your stage objective is complete and verified, call `finish` as the SOLE tool call in that turn with non-empty `summary`, non-empty `verification`, and `changed_files`." +
    extra
  );
}

export const EXEC_TOOL_JSON_SCHEMA = {
  type: "object",
  additionalProperties: false,
  required: ["command"],
  properties: {
    command: {
      type: "string",
      description: "Non-empty shell command executed in /workspace.",
    },
    timeout_secs: {
      type: "integer",
      minimum: 1,
      maximum: 1800,
      description: "Optional command timeout in seconds (>= 1).",
    },
  },
} as const;

export const FINISH_TOOL_JSON_SCHEMA = {
  type: "object",
  additionalProperties: false,
  required: ["summary", "verification"],
  properties: {
    summary: {
      type: "string",
      description: "Concise summary of what was accomplished or found.",
    },
    verification: {
      type: "string",
      description: "Exact verification commands executed and their observed outcome.",
    },
    changed_files: {
      type: "array",
      items: { type: "string" },
      description: "Workspace-relative file paths modified during this stage.",
    },
  },
} as const;

export function validateSessionId(sessionId: string): void {
  if (
    typeof sessionId !== "string" ||
    sessionId.length < 1 ||
    sessionId.length > 128 ||
    !/^[A-Za-z0-9_.:/-]+$/.test(sessionId)
  ) {
    throw new GatewayProtocolError(
      400,
      "invalid_protocol",
      "session_id must be 1..128 ASCII characters in [A-Za-z0-9_.:/-]",
    );
  }
}

export function validateCallId(id: string): void {
  if (
    typeof id !== "string" ||
    id.length < 1 ||
    id.length > MAX_CALL_ID_LEN ||
    !/^[A-Za-z0-9_-]+$/.test(id)
  ) {
    throw new GatewayProtocolError(
      400,
      "invalid_protocol",
      `call_id must be 1..${MAX_CALL_ID_LEN} characters in [A-Za-z0-9_-]`,
    );
  }
}

export function validateToolCall(tool: CodeToolCall): void {
  if (!tool || typeof tool !== "object") {
    throw new GatewayProtocolError(400, "invalid_protocol", "tool call must be an object");
  }
  if (tool.name === "exec") {
    const args = tool.arguments;
    if (!args || typeof args.command !== "string" || args.command.trim().length === 0) {
      throw new GatewayProtocolError(
        400,
        "invalid_protocol",
        "exec.command must be a non-empty, non-whitespace string",
      );
    }
    if (encoder.encode(args.command).byteLength > MAX_CONTENT_BYTES) {
      throw new GatewayProtocolError(
        400,
        "invalid_protocol",
        `exec.command exceeds ${MAX_CONTENT_BYTES} bytes`,
      );
    }
    if (args.timeout_secs !== undefined) {
      if (!Number.isInteger(args.timeout_secs) || args.timeout_secs < 1) {
        throw new GatewayProtocolError(
          400,
          "invalid_protocol",
          "exec.timeout_secs must be an integer >= 1 when provided",
        );
      }
    }
    return;
  }

  if (tool.name === "finish") {
    const args = tool.arguments;
    if (!args || typeof args.summary !== "string" || args.summary.trim().length === 0) {
      throw new GatewayProtocolError(
        400,
        "invalid_protocol",
        "finish.summary must be a non-empty, non-whitespace string",
      );
    }
    if (typeof args.verification !== "string" || args.verification.trim().length === 0) {
      throw new GatewayProtocolError(
        400,
        "invalid_protocol",
        "finish.verification must be a non-empty, non-whitespace string",
      );
    }
    if (
      encoder.encode(args.summary).byteLength > MAX_CONTENT_BYTES ||
      encoder.encode(args.verification).byteLength > MAX_CONTENT_BYTES
    ) {
      throw new GatewayProtocolError(
        400,
        "invalid_protocol",
        `finish fields must not exceed ${MAX_CONTENT_BYTES} bytes`,
      );
    }
    const changed = args.changed_files ?? [];
    if (!Array.isArray(changed) || changed.length > MAX_CHANGED_FILES) {
      throw new GatewayProtocolError(
        400,
        "invalid_protocol",
        `finish.changed_files must be an array of at most ${MAX_CHANGED_FILES} paths`,
      );
    }
    for (const filePath of changed) {
      if (
        typeof filePath !== "string" ||
        filePath.trim().length === 0 ||
        encoder.encode(filePath).byteLength > MAX_FILE_PATH_BYTES
      ) {
        throw new GatewayProtocolError(
          400,
          "invalid_protocol",
          "finish.changed_files entries must be non-empty paths within byte limits",
        );
      }
    }
    return;
  }

  throw new GatewayProtocolError(
    400,
    "invalid_protocol",
    `unknown tool '${String((tool as { name?: unknown }).name)}'; only 'exec' and 'finish' exist in the code space`,
  );
}

/**
 * Validates turn history items including 1:1 `call_id` correlation between
 * `tool_call` batches and matching `tool_result` items, and forbids `system`
 * role inside `TurnItem::Text`.
 */
export function validateHistory(items: readonly TurnItem[]): void {
  if (!Array.isArray(items) || items.length === 0 || items.length > MAX_HISTORY_ITEMS) {
    throw new GatewayProtocolError(
      400,
      "invalid_protocol",
      `items must contain 1..${MAX_HISTORY_ITEMS} turn items`,
    );
  }

  const seenCallIds = new Set<string>();
  const pendingCallIds = new Set<string>();

  for (const item of items) {
    if (!item || typeof item !== "object") {
      throw new GatewayProtocolError(400, "invalid_protocol", "turn item must be an object");
    }

    if (item.type !== "tool_call" && item.type !== "tool_result" && pendingCallIds.size > 0) {
      // Opaque reasoning or assistant text may appear alongside tool calls within the same assistant turn,
      // before tool_results begin; user text before all pending tool_results resolve breaks 1:1 correlation.
      if (item.type === "text" && item.role === "user") {
        throw new GatewayProtocolError(
          400,
          "invalid_protocol",
          `unmatched tool_call call_id(s): ${[...pendingCallIds].join(", ")}`,
        );
      }
    }

    switch (item.type) {
      case "text": {
        if (item.role === "system") {
          throw new GatewayProtocolError(
            400,
            "invalid_protocol",
            "Role::System is forbidden inside TurnItem::Text; use PromptChannels instead",
          );
        }
        if (item.role !== "user" && item.role !== "assistant") {
          throw new GatewayProtocolError(400, "invalid_protocol", "invalid text role");
        }
        if (typeof item.content !== "string" || encoder.encode(item.content).byteLength > MAX_CONTENT_BYTES) {
          throw new GatewayProtocolError(400, "invalid_protocol", "invalid text content");
        }
        break;
      }
      case "assistant_text": {
        if (typeof item.text !== "string" || encoder.encode(item.text).byteLength > MAX_CONTENT_BYTES) {
          throw new GatewayProtocolError(400, "invalid_protocol", "invalid assistant_text");
        }
        break;
      }
      case "tool_call": {
        validateCallId(item.call_id);
        if (seenCallIds.has(item.call_id)) {
          throw new GatewayProtocolError(
            400,
            "invalid_protocol",
            `duplicate tool_call call_id '${item.call_id}'`,
          );
        }
        validateToolCall(item.tool);
        seenCallIds.add(item.call_id);
        pendingCallIds.add(item.call_id);
        break;
      }
      case "tool_result": {
        validateCallId(item.call_id);
        if (!pendingCallIds.has(item.call_id)) {
          throw new GatewayProtocolError(
            400,
            "invalid_protocol",
            `tool_result '${item.call_id}' does not match an unresolved tool_call`,
          );
        }
        const serialized = JSON.stringify(item.output ?? null);
        if (encoder.encode(serialized).byteLength > MAX_CONTENT_BYTES) {
          throw new GatewayProtocolError(
            400,
            "invalid_protocol",
            `tool_result '${item.call_id}' exceeds ${MAX_CONTENT_BYTES} bytes`,
          );
        }
        pendingCallIds.delete(item.call_id);
        break;
      }
      case "opaque_reasoning": {
        if (typeof item.provider !== "string" || item.provider.trim().length === 0) {
          throw new GatewayProtocolError(400, "invalid_protocol", "opaque_reasoning requires provider");
        }
        if (item.id !== undefined) {
          validateCallId(item.id);
        }
        if (
          item.opaque_state !== undefined &&
          encoder.encode(item.opaque_state).byteLength > MAX_OPAQUE_STATE_BYTES
        ) {
          throw new GatewayProtocolError(400, "invalid_protocol", "opaque_state exceeds byte limit");
        }
        break;
      }
      default:
        throw new GatewayProtocolError(400, "invalid_protocol", "unknown TurnItem type");
    }
  }

  if (pendingCallIds.size > 0) {
    throw new GatewayProtocolError(
      400,
      "invalid_protocol",
      `unresolved tool_call call_id(s) at end of history: ${[...pendingCallIds].join(", ")}`,
    );
  }
}

/**
 * Fail-closed validator for a model turn's output items:
 * - At least one `tool_call` is required (plain prose is never executable and never valid alone).
 * - Only `exec` and `finish` are permitted.
 * - `finish` MUST be the sole tool call in its turn.
 */
export function parseTurnOutput(items: readonly TurnItem[]): {
  calls: Array<{ call_id: string; tool: CodeToolCall }>;
  assistantText: string;
} {
  if (!Array.isArray(items) || items.length === 0) {
    throw new GatewayProtocolError(502, "invalid_model_output", "model returned empty turn output");
  }
  const calls: Array<{ call_id: string; tool: CodeToolCall }> = [];
  const texts: string[] = [];
  const callIds = new Set<string>();

  for (const item of items) {
    if (item.type === "tool_call") {
      validateCallId(item.call_id);
      if (callIds.has(item.call_id)) {
        throw new GatewayProtocolError(
          502,
          "invalid_model_output",
          `model returned duplicate call_id '${item.call_id}'`,
        );
      }
      callIds.add(item.call_id);
      validateToolCall(item.tool);
      calls.push({ call_id: item.call_id, tool: item.tool });
    } else if (item.type === "assistant_text") {
      texts.push(item.text);
    } else if (item.type === "text" && item.role === "assistant") {
      texts.push(item.content);
    } else if (item.type === "opaque_reasoning") {
      // Valid passthrough item.
    } else {
      throw new GatewayProtocolError(
        502,
        "invalid_model_output",
        `unexpected item type '${item.type}' in model output`,
      );
    }
  }

  if (calls.length === 0) {
    throw new GatewayProtocolError(
      502,
      "invalid_model_output",
      "plain text response rejected: model must invoke `exec` or `finish`",
    );
  }

  const hasFinish = calls.some((c) => c.tool.name === "finish");
  if (hasFinish && calls.length > 1) {
    throw new GatewayProtocolError(
      502,
      "invalid_model_output",
      "`finish` must be the sole tool call in its turn",
    );
  }

  return { calls, assistantText: texts.join("\n").trim() };
}

export function inferModelVendorFamily(model: string, explicit?: ProviderName): string {
  if (explicit && explicit !== "gateway") {
    return explicit;
  }
  const trimmed = model.trim().toLowerCase();
  if (trimmed.startsWith("fixture-") || trimmed.startsWith("fixture/")) {
    return "fixture";
  }
  if (trimmed.startsWith("@cf/")) {
    return "workers-ai";
  }
  if (trimmed.startsWith("openai/")) {
    return "openai";
  }
  if (trimmed.startsWith("anthropic/")) {
    return "anthropic";
  }
  if (trimmed.startsWith("google/") || trimmed.startsWith("gemini/")) {
    return "gemini";
  }
  const bare = trimmed.includes("/") ? trimmed.slice(trimmed.indexOf("/") + 1) : trimmed;
  if (bare.startsWith("gpt-") || bare.startsWith("o1") || bare.startsWith("o3") || bare.startsWith("o4")) {
    return "openai";
  }
  if (bare.startsWith("claude-")) {
    return "anthropic";
  }
  if (bare.startsWith("gemini-")) {
    return "gemini";
  }
  return explicit ?? "unknown";
}

export function inferProviderFromModel(
  model: string,
  explicit?: ProviderName,
  preferGateway: boolean = false,
): ProviderName {
  if (explicit) {
    return explicit;
  }
  const trimmed = model.trim().toLowerCase();
  if (trimmed.startsWith("fixture-") || trimmed.startsWith("fixture/")) {
    return "fixture";
  }
  if (preferGateway || trimmed.startsWith("@cf/")) {
    return "gateway";
  }
  const family = inferModelVendorFamily(model);
  if (family === "openai" || family === "anthropic" || family === "gemini") {
    return family;
  }
  throw new GatewayProtocolError(
    400,
    "unknown_model_provider",
    `cannot infer provider for model '${model}'; specify an allowed gpt-*, claude-*, gemini-*, or gateway model`,
  );
}

export interface TurnExecutionContext {
  authority: CallerAuthority;
  charter: CharterSpec;
  completer: ModelCompleter;
  providerOverride?: ProviderName;
  maxRequestBytes?: number;
  maxOutputTokensLimit?: number;
  recordUsage: (
    authority: CallerAuthority,
    sessionId: string,
    completion: ModelCompletionOutput,
  ) => Promise<void>;
}

/**
 * First-principles Cloudflare `TurnHandler` equivalent (`afc.code.turn.v1`):
 * 1. Enforces 512 KiB request ceiling (16x above legacy 32 KB worker limits).
 * 2. Enforces Charter model allowlist (`403 charter_denied`).
 * 3. Enforces fail-closed `ReasoningEffort` (`400 unsupported_reasoning_effort`).
 * 4. Injects server-authoritative Charter into 3 separate `PromptChannels` + SHA-256 `CharterReceipt`.
 * 5. Records `TokenUsage` BEFORE terminal `stop_reason`, model match, or `parseTurnOutput` validation.
 */
export async function executeGovernedTurn(
  rawBodyBytes: Uint8Array | string,
  ctx: TurnExecutionContext,
): Promise<GatewayTurnResponse> {
  const maxBytes = ctx.maxRequestBytes ?? DEFAULT_GATEWAY_MAX_REQUEST_BYTES;
  const byteLength =
    typeof rawBodyBytes === "string" ? encoder.encode(rawBodyBytes).byteLength : rawBodyBytes.byteLength;
  if (byteLength > maxBytes) {
    throw new GatewayProtocolError(
      413,
      "request_too_large",
      `turn request (${byteLength} bytes) exceeds ${maxBytes}-byte gateway ceiling`,
    );
  }

  let req: GatewayTurnRequest;
  try {
    const text = typeof rawBodyBytes === "string" ? rawBodyBytes : new TextDecoder("utf-8").decode(rawBodyBytes);
    req = JSON.parse(text) as GatewayTurnRequest;
  } catch {
    throw new GatewayProtocolError(400, "invalid_json", "request body must be valid JSON");
  }

  if (!req || typeof req !== "object" || Array.isArray(req)) {
    throw new GatewayProtocolError(400, "invalid_protocol", "turn request must be a JSON object");
  }
  if (req.contract_version !== CONTRACT_VERSION) {
    throw new GatewayProtocolError(
      400,
      "unsupported_contract_version",
      `expected contract_version '${CONTRACT_VERSION}', got '${String(req.contract_version)}'`,
    );
  }

  validateSessionId(req.session_id);

  if (typeof req.model !== "string" || req.model.trim().length === 0) {
    throw new GatewayProtocolError(400, "invalid_protocol", "model must be a non-empty string");
  }
  const requestedModel = req.model.trim();

  if (!permitsModel(ctx.charter, requestedModel)) {
    throw new GatewayProtocolError(
      403,
      "charter_denied",
      `model '${requestedModel}' is not permitted by charter '${ctx.charter.id}@${ctx.charter.revision}'`,
    );
  }

  const maxTokensLimit = ctx.maxOutputTokensLimit ?? 16_384;
  if (
    !Number.isInteger(req.max_output_tokens) ||
    req.max_output_tokens < 1 ||
    req.max_output_tokens > maxTokensLimit
  ) {
    throw new GatewayProtocolError(
      400,
      "invalid_protocol",
      `max_output_tokens must be an integer in 1..=${maxTokensLimit}`,
    );
  }

  let effort: ReasoningEffort | undefined;
  if (req.reasoning_effort !== undefined) {
    if (req.reasoning_effort !== "low" && req.reasoning_effort !== "medium" && req.reasoning_effort !== "high") {
      throw new GatewayProtocolError(
        400,
        "invalid_protocol",
        "reasoning_effort must be 'low', 'medium', or 'high'",
      );
    }
    effort = req.reasoning_effort;
  }

  const provider = inferProviderFromModel(
    requestedModel,
    ctx.providerOverride ?? (req.metadata?.provider as ProviderName | undefined),
  );

  if (effort && !ctx.completer.supportsReasoningEffort(provider, requestedModel, effort)) {
    throw new GatewayProtocolError(
      400,
      "unsupported_reasoning_effort",
      `backend '${provider}' for model '${requestedModel}' cannot honor reasoning_effort='${effort}'`,
    );
  }

  validateHistory(req.items);

  let injected;
  try {
    injected = await injectServerCharter(req.channels, ctx.charter);
  } catch (err) {
    throw new GatewayProtocolError(
      400,
      "invalid_channels",
      err instanceof Error ? err.message : "invalid prompt channels",
    );
  }

  const completion = await ctx.completer.complete({
    provider,
    model: requestedModel,
    channels: injected.channels,
    items: req.items,
    max_output_tokens: req.max_output_tokens,
    reasoning_effort: effort,
    metadata: {
      ...(req.metadata ?? {}),
      session_id: req.session_id,
    },
  });

  // CRITICAL INVARIANT #6: Record usage BEFORE validating stop_reason, model confirmation, or tool output!
  await ctx.recordUsage(ctx.authority, req.session_id, completion);

  // CRITICAL INVARIANT #5: Fail-closed model confirmation (no silent model substitution).
  if (!completion.model || !modelsMatch(requestedModel, completion.model)) {
    throw new GatewayProtocolError(
      502,
      "model_mismatch",
      `requested model '${requestedModel}', but upstream answered with '${String(completion.model)}'`,
    );
  }

  if (completion.stop_reason !== "completed") {
    const label =
      typeof completion.stop_reason === "string"
        ? completion.stop_reason
        : `other:${completion.stop_reason.other}`;
    throw new GatewayProtocolError(
      502,
      "incomplete_turn",
      `model turn stopped with non-completed stop_reason '${label}'`,
      completion.stop_reason === "incomplete",
    );
  }

  parseTurnOutput(completion.items);

  return {
    contract_version: CONTRACT_VERSION,
    model: completion.model,
    provider: completion.provider,
    stop_reason: completion.stop_reason,
    items: completion.items,
    usage: completion.usage,
    request_id: completion.request_id,
    charter_receipt: injected.receipt,
  };
}

function stripKnownVendorPrefix(model: string): string {
  const trimmed = model.trim();
  const match = /^(?:openai|anthropic|google|gemini)\/(.+)$/i.exec(trimmed);
  return match?.[1] ? match[1].trim() : trimmed;
}

/**
 * Allows exact model match (with or without matching `<vendor>/` gateway prefix) or
 * provider-dated/numeric snapshot suffix of the exact requested model
 * (e.g. `claude-opus-5-5-20260901`, `gpt-6.1-sol-2026-08-15`, `gemini-4-neon-001`), while rejecting
 * silent cross-tier/cross-family substitution (e.g. `claude-haiku-5-5` or `gemini-4-neon-lite`).
 */
export function modelsMatch(requested: string, actual: string): boolean {
  const reqRaw = requested.trim();
  const actRaw = actual.trim();
  if (actRaw === reqRaw) {
    return true;
  }
  const reqFamily = inferModelVendorFamily(reqRaw);
  const actFamily = inferModelVendorFamily(actRaw);
  if (reqFamily !== "unknown" && actFamily !== "unknown" && reqFamily !== actFamily) {
    return false;
  }
  const req = stripKnownVendorPrefix(reqRaw);
  const act = stripKnownVendorPrefix(actRaw);
  if (act === req) {
    return true;
  }
  if (!act.startsWith(`${req}-`)) {
    return false;
  }
  const suffix = act.slice(req.length);
  return /^-(?:\d{8}|\d{4}-\d{2}-\d{2}|\d{3}(?:-\d+)?)$/.test(suffix);
}
