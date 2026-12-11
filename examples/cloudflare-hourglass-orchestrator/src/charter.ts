import { sha256Hex } from "./auth.ts";
import type { CharterReceipt, CharterSpec, PromptChannels, WorkspaceFileInput } from "./types.ts";

export const CANONICAL_CHARTER_HEADER = "[CHARTER]";
export const MAX_PROJECT_INSTRUCTIONS_BYTES = 64 * 1024;

const encoder = new TextEncoder();

export function normalizeInline(input: string): string {
  return input.replace(/\r\n/g, "\n").replace(/\r/g, "\n").trim();
}

export function normalizeMultiline(input: string): string {
  return input
    .replace(/\r\n/g, "\n")
    .replace(/\r/g, "\n")
    .split("\n")
    .map((line) => line.replace(/[ \t\f\v]+$/g, ""))
    .join("\n")
    .trim();
}

export function validateCharterSpec(spec: CharterSpec): void {
  if (!spec || typeof spec !== "object") {
    throw new Error("charter specification must be an object");
  }
  if (typeof spec.id !== "string" || spec.id.trim().length === 0) {
    throw new Error("charter `id` must not be empty");
  }
  if (typeof spec.revision !== "string" || spec.revision.trim().length === 0) {
    throw new Error("charter `revision` must not be empty");
  }
  if (typeof spec.identity !== "string" || spec.identity.trim().length === 0) {
    throw new Error("charter `identity` must not be empty");
  }
  for (const [idx, principle] of (spec.principles ?? []).entries()) {
    if (typeof principle !== "string" || principle.trim().length === 0) {
      throw new Error(`charter \`principles[${idx}]\` must not be empty`);
    }
  }
  for (const [name, description] of Object.entries(spec.traits ?? {})) {
    if (name.trim().length === 0 || typeof description !== "string" || description.trim().length === 0) {
      throw new Error("charter `traits` entries must have non-empty keys and values");
    }
  }
  for (const [idx, guidance] of (spec.coding_guidance ?? []).entries()) {
    if (typeof guidance !== "string" || guidance.trim().length === 0) {
      throw new Error(`charter \`coding_guidance[${idx}]\` must not be empty`);
    }
  }
  for (const [idx, model] of (spec.allowed_models ?? []).entries()) {
    if (typeof model !== "string" || model.trim().length === 0) {
      throw new Error(`charter \`allowed_models[${idx}]\` must not be empty`);
    }
  }
  for (const [key, value] of Object.entries(spec.metadata ?? {})) {
    if (key.trim().length === 0 || typeof value !== "string" || value.trim().length === 0) {
      throw new Error("charter `metadata` entries must have non-empty keys and values");
    }
  }
}

/**
 * Byte-for-byte identical canonical rendering to `afc_charter::CharterSpec::render_canonical`.
 */
export function renderCanonicalCharter(spec: CharterSpec): string {
  validateCharterSpec(spec);
  const sections: string[] = [];

  sections.push(
    `${CANONICAL_CHARTER_HEADER}\nid: ${normalizeInline(spec.id)}\nrevision: ${normalizeInline(spec.revision)}`,
  );
  sections.push(`[IDENTITY]\n${normalizeMultiline(spec.identity)}`);

  const traitEntries = Object.entries(spec.traits ?? {}).sort(([a], [b]) =>
    a < b ? -1 : a > b ? 1 : 0,
  );
  if (traitEntries.length > 0) {
    const lines = ["[TRAITS]"];
    for (const [name, definition] of traitEntries) {
      lines.push(`${normalizeInline(name)}: ${normalizeMultiline(definition)}`);
    }
    sections.push(lines.join("\n"));
  }

  const principles = spec.principles ?? [];
  if (principles.length > 0) {
    const lines = ["[PRINCIPLES]"];
    for (const principle of principles) {
      lines.push(`- ${normalizeMultiline(principle)}`);
    }
    sections.push(lines.join("\n"));
  }

  const guidance = spec.coding_guidance ?? [];
  if (guidance.length > 0) {
    const lines = ["[CODING_GUIDANCE]"];
    for (const item of guidance) {
      lines.push(`- ${normalizeMultiline(item)}`);
    }
    sections.push(lines.join("\n"));
  }

  const metadataEntries = Object.entries(spec.metadata ?? {}).sort(([a], [b]) =>
    a < b ? -1 : a > b ? 1 : 0,
  );
  if (metadataEntries.length > 0) {
    const lines = ["[METADATA]"];
    for (const [key, value] of metadataEntries) {
      lines.push(`${normalizeInline(key)}: ${normalizeInline(value)}`);
    }
    sections.push(lines.join("\n"));
  }

  return sections.join("\n\n");
}

export async function computeCharterReceipt(spec: CharterSpec): Promise<{
  canonical: string;
  receipt: CharterReceipt;
}> {
  const canonical = renderCanonicalCharter(spec);
  const sha256 = await sha256Hex(canonical);
  return {
    canonical,
    receipt: {
      id: normalizeInline(spec.id),
      revision: normalizeInline(spec.revision),
      sha256,
    },
  };
}

/**
 * Fail-closed model allowlist check matching `CharterSpec::permits_model`.
 */
export function permitsModel(spec: CharterSpec, model: string): boolean {
  const candidate = typeof model === "string" ? model.trim() : "";
  if (candidate.length === 0) {
    return false;
  }
  const allowed = spec.allowed_models ?? [];
  return allowed.some((entry) => {
    const trimmed = entry.trim();
    return trimmed === "*" || trimmed === candidate;
  });
}

function assertNoEmbeddedCharter(
  channelName: "protocol" | "project_context",
  content: string,
  canonicalCharter: string,
): void {
  if (content.includes(CANONICAL_CHARTER_HEADER) || content.includes(canonicalCharter)) {
    throw new Error(
      `${channelName} channel must not embed a charter block; keep 3-channel separation intact`,
    );
  }
}

/**
 * Injects the server-authoritative charter into `PromptChannels` while keeping
 * `charter`, `protocol`, and `project_context` strictly separate (never merged
 * into one string and never demoted to user messages).
 */
export async function injectServerCharter(
  clientChannels: PromptChannels,
  serverCharter: CharterSpec,
): Promise<{ channels: PromptChannels; receipt: CharterReceipt }> {
  if (!clientChannels || typeof clientChannels.protocol !== "string" || clientChannels.protocol.trim().length === 0) {
    throw new Error("protocol channel must be a non-empty string");
  }
  const { canonical, receipt } = await computeCharterReceipt(serverCharter);

  if (clientChannels.charter !== undefined) {
    if (normalizeMultiline(clientChannels.charter) !== canonical) {
      throw new Error(
        "client-supplied charter conflicts with server-resolved authoritative charter; omit channels.charter in server-resolved mode",
      );
    }
  }

  assertNoEmbeddedCharter("protocol", clientChannels.protocol, canonical);
  if (clientChannels.project_context !== undefined) {
    assertNoEmbeddedCharter("project_context", clientChannels.project_context, canonical);
  }

  return {
    channels: {
      charter: canonical,
      protocol: clientChannels.protocol,
      ...(clientChannels.project_context !== undefined && clientChannels.project_context.trim().length > 0
        ? { project_context: clientChannels.project_context }
        : {}),
    },
    receipt,
  };
}

/**
 * Bounded ancestor `AGENTS.md` loader (AFC Invariant #7):
 * Walks ONLY exact ancestor `AGENTS.md` paths from workspace root `""` down to
 * `cwdRelativeDir` (never recursively scanning sibling directories or worktrees),
 * capped at 64 KiB total.
 */
export function loadBoundedAncestorAgentsMd(
  files: readonly WorkspaceFileInput[],
  cwdRelativeDir: string = "",
  maxBytes: number = MAX_PROJECT_INSTRUCTIONS_BYTES,
): string | undefined {
  const byPath = new Map<string, string>();
  for (const file of files) {
    const normalized = file.path.replace(/^\/+/, "");
    byPath.set(normalized, file.content);
  }

  const cleanDir = cwdRelativeDir.replace(/^\/+|\/+$/g, "");
  const segments = cleanDir.length > 0 ? cleanDir.split("/").filter(Boolean) : [];
  const candidatePaths: string[] = ["AGENTS.md"];
  let prefix = "";
  for (const seg of segments) {
    prefix = prefix ? `${prefix}/${seg}` : seg;
    candidatePaths.push(`${prefix}/AGENTS.md`);
  }

  const blocks: string[] = [];
  let totalBytes = 0;

  for (const relPath of candidatePaths) {
    const content = byPath.get(relPath);
    if (content === undefined || content.trim().length === 0) {
      continue;
    }
    // Strip any accidental `[CHARTER]` header inside untrusted repo AGENTS.md files so repo text
    // can never spoof the authoritative charter channel.
    const sanitized = content.replaceAll(CANONICAL_CHARTER_HEADER, "[REPO_CHARTER_TAG]");
    const formatted = `# Project instructions (${relPath})\n${sanitized.trim()}`;
    const byteLen = encoder.encode(formatted).byteLength;
    if (totalBytes + byteLen > maxBytes) {
      const remaining = maxBytes - totalBytes;
      if (remaining > 64) {
        const sliced = new TextDecoder("utf-8").decode(encoder.encode(formatted).subarray(0, remaining));
        blocks.push(`${sliced}\n...[AGENTS.md capped at 64 KiB]`);
      }
      break;
    }
    blocks.push(formatted);
    totalBytes += byteLen;
  }

  return blocks.length > 0 ? blocks.join("\n\n") : undefined;
}

export function defaultDeploymentCharter(): CharterSpec {
  return {
    id: "afc.hourglass-orchestrator.default",
    revision: "2026-12-07",
    identity:
      "You are an autonomous software engineering agent operating inside an isolated Hourglass sandbox with bounded exec and finish tools.",
    principles: [
      "Keep all edits strictly scoped to the commissioned task and verified against real tests.",
      "Never fabricate command execution, test output, or file contents.",
      "Never expose credentials, tokens, or environment secrets in code, diffs, or summaries.",
    ],
    traits: {
      accuracy: "Ground every decision and claim in observed file contents and executed test output.",
      discipline: "Make minimal, cohesive changes and leave the working tree clean of stray artifacts.",
    },
    coding_guidance: [
      "Inspect target files and callers before editing.",
      "Run the relevant automated test suite before calling finish.",
      "Call finish as the sole tool call on the final turn with non-empty summary and verification.",
    ],
    allowed_models: [
      "gpt-6-sol",
      "gpt-6.1-sol",
      "gpt-6.2-sol",
      "gpt-6-astra",
      "gpt-6.2-astra",
      "claude-opus-5-5",
      "claude-sonnet-5-5",
      "claude-haiku-5-5",
      "gemini-4-carbon",
      "gemini-4-neon",
      "gemini-4-hydrogen",
      "fixture-scout",
      "fixture-builder",
      "fixture-reviewer",
      "fixture-fixer",
    ],
    metadata: {
      plane: "cloudflare-hourglass",
      protocol: "afc.code.turn.v1",
    },
  };
}
