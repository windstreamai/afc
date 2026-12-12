import type { CallerAuthority } from "./types.ts";

export const REDACTED_PLACEHOLDER = "[REDACTED]";
export const DEFAULT_MAX_OUTPUT_BYTES = 32 * 1024;

const encoder = new TextEncoder();
const decoder = new TextDecoder("utf-8");

export async function sha256Bytes(input: string | Uint8Array): Promise<Uint8Array> {
  const bytes = typeof input === "string" ? encoder.encode(input) : input;
  const copy = new Uint8Array(bytes.byteLength);
  copy.set(bytes);
  const digest = await crypto.subtle.digest("SHA-256", copy.buffer);
  return new Uint8Array(digest);
}

export async function sha256Hex(input: string | Uint8Array): Promise<string> {
  const digest = await sha256Bytes(input);
  let out = "";
  for (let i = 0; i < digest.length; i++) {
    out += digest[i]!.toString(16).padStart(2, "0");
  }
  return out;
}

/**
 * Constant-time SHA-256 Bearer authentication without early exit.
 * Optional `X-Tenant-Id` and `X-Actor-Id` headers bind multi-tenant attribution.
 */
export async function authenticateBearerRequest(
  request: Request,
  expectedApiKey: string | undefined,
): Promise<CallerAuthority | null> {
  if (typeof expectedApiKey !== "string" || expectedApiKey.trim().length === 0) {
    return null;
  }
  const header = request.headers.get("authorization");
  if (!header) {
    return null;
  }
  const match = /^Bearer\s+(.+)$/i.exec(header.trim());
  if (!match || !match[1]) {
    return null;
  }
  const provided = match[1].trim();
  const expected = expectedApiKey.trim();

  const [providedHash, expectedHash] = await Promise.all([
    sha256Bytes(provided),
    sha256Bytes(expected),
  ]);

  let diff = provided.length ^ expected.length;
  for (let i = 0; i < 32; i++) {
    diff |= (providedHash[i] ?? 0) ^ (expectedHash[i] ?? 0);
  }
  if (diff !== 0) {
    return null;
  }

  const rawTenant = request.headers.get("x-tenant-id")?.trim() || "default";
  const rawActor = request.headers.get("x-actor-id")?.trim() || "api-key";
  if (!/^[A-Za-z0-9_.:/-]{1,128}$/.test(rawTenant) || !/^[A-Za-z0-9_.:/-]{1,128}$/.test(rawActor)) {
    return null;
  }

  return {
    tenant_id: rawTenant,
    actor_id: rawActor,
  };
}

const TOKEN_PATTERNS: readonly RegExp[] = [
  /\bsk-[A-Za-z0-9_-]{16,}\b/g,
  /\bsk-ant-[A-Za-z0-9_-]{16,}\b/g,
  /\bAIza[0-9A-Za-z_-]{20,}\b/g,
  /\bgh[pousr]_[A-Za-z0-9]{20,}\b/g,
  /\bBearer\s+[A-Za-z0-9._~+/-]{16,}\b/gi,
];

/**
 * Redacts registered active secrets and common credential patterns before
 * command observations enter model history, logs, or durable SQLite/R2 receipts.
 */
export class SecretRedactor {
  private readonly secrets: string[];

  constructor(activeSecrets: Iterable<string | undefined> = []) {
    const unique = new Set<string>();
    for (const value of activeSecrets) {
      if (typeof value === "string" && value.trim().length >= 6) {
        const secret = value.trim();
        unique.add(secret);
        const bytes = encoder.encode(secret);
        // Bound derived forms to avoid unbounded expansion of misconfigured values.
        if (bytes.length <= 4096) {
          let binary = "";
          let hex = "";
          for (const byte of bytes) {
            binary += String.fromCharCode(byte);
            hex += byte.toString(16).padStart(2, "0");
          }
          const base64 = btoa(binary);
          const base64url = base64.replaceAll("+", "-").replaceAll("/", "_");
          unique.add(base64);
          unique.add(base64.replace(/=+$/, ""));
          unique.add(base64url);
          unique.add(base64url.replace(/=+$/, ""));
          try {
            unique.add(encodeURIComponent(secret));
          } catch {
            // Invalid UTF-16 has no encodeURIComponent representation.
          }
          const percent = hex.replace(/../g, "%$&");
          unique.add(percent);
          unique.add(percent.toUpperCase());
          unique.add(hex);
          unique.add(hex.toUpperCase());
        }
      }
    }
    // Replace longest secrets first to avoid partial prefix leaks.
    this.secrets = [...unique].sort((a, b) => b.length - a.length);
  }

  redact(text: string): string {
    let scrubbed = text;
    for (const secret of this.secrets) {
      if (scrubbed.includes(secret)) {
        scrubbed = scrubbed.split(secret).join(REDACTED_PLACEHOLDER);
      }
    }
    for (const pattern of TOKEN_PATTERNS) {
      scrubbed = scrubbed.replace(pattern, REDACTED_PLACEHOLDER);
    }
    return scrubbed;
  }
}

/**
 * Truncates UTF-8 text cleanly on codepoint boundaries without producing
 * U+FFFD replacement characters mid-multibyte sequence.
 */
export function truncateUtf8(
  text: string,
  maxBytes: number = DEFAULT_MAX_OUTPUT_BYTES,
): { text: string; truncated: boolean } {
  const bytes = encoder.encode(text);
  if (bytes.byteLength <= maxBytes) {
    return { text, truncated: false };
  }
  let end = Math.max(0, maxBytes);
  while (end > 0 && (bytes[end]! & 0xc0) === 0x80) {
    end--;
  }
  return {
    text: `${decoder.decode(bytes.subarray(0, end))}\n...[truncated ${bytes.byteLength - end} bytes]`,
    truncated: true,
  };
}
