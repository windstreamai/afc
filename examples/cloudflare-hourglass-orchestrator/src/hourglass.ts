import { sha256Hex } from "./auth.ts";
import type { SandboxExecResult, StageSandboxExecutor } from "./afc-loop.ts";
import { loadBoundedAncestorAgentsMd } from "./charter.ts";
import type { ChangedWorkspaceFilePayload } from "./github.ts";
import { GatewayProtocolError } from "./protocol.ts";
import { normalizeConfinedWorkspacePath } from "./sandbox-do.ts";
import type {
  DurableObjectNamespaceLike,
  OrchestratorEnv,
  WorkspaceFileInput,
} from "./types.ts";

const encoder = new TextEncoder();
const decoder = new TextDecoder("utf-8");
const MAX_ARCHIVE_BYTES = 64 * 1024 * 1024;

function bytesToBase64(bytes: Uint8Array): string {
  let binary = "";
  for (let i = 0; i < bytes.byteLength; i++) {
    binary += String.fromCharCode(bytes[i]!);
  }
  return btoa(binary);
}

function base64ToBytes(b64: string): Uint8Array {
  const cleaned = b64.replace(/\s+/g, "");
  if (!cleaned) {
    return new Uint8Array(0);
  }
  const binary = atob(cleaned);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) {
    bytes[i] = binary.charCodeAt(i);
  }
  return bytes;
}

function base64ToUtf8(b64: string): string {
  if (!b64) {
    return "";
  }
  return decoder.decode(base64ToBytes(b64));
}

function decodeOutputBytesOrText(raw: unknown, rawB64?: string): string {
  if (typeof rawB64 === "string" && rawB64.length > 0) {
    return base64ToUtf8(rawB64);
  }
  if (typeof raw === "string") {
    return raw;
  }
  if (Array.isArray(raw)) {
    return decoder.decode(Uint8Array.from(raw.map((v) => Number(v) & 0xff)));
  }
  return "";
}

function shellSingleQuote(value: string): string {
  return `'${value.replace(/'/g, `'\\''`)}'`;
}

async function collectReadableStreamBytes(stream: ReadableStream<Uint8Array>): Promise<Uint8Array> {
  const reader = stream.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      if (value && value.byteLength > 0) {
        if (total + value.byteLength > MAX_ARCHIVE_BYTES) {
          await reader.cancel();
          throw new GatewayProtocolError(413, "sandbox_archive_too_large", "repository archive exceeds 64 MiB");
        }
        chunks.push(value);
        total += value.byteLength;
      }
    }
  } finally {
    reader.releaseLock();
  }
  const out = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    out.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return out;
}

export interface TeardownProof {
  destroyed: boolean;
  verified_stopped: boolean;
  teardown_ms: number;
  receipt?: Record<string, unknown> | null;
}

export interface CapturedDiff {
  diff: string;
  diff_sha256: string;
  changed_files: string[];
}

export interface HourglassSandboxSession extends StageSandboxExecutor {
  readonly sandboxId: string;
  readonly providerLabel: string;
  stageBaseline(files: readonly WorkspaceFileInput[]): Promise<{ baselineTreeSha256: string }>;
  stageBaselineFromTarball?(
    tarballStream: ReadableStream<Uint8Array>,
    overlayFiles?: readonly WorkspaceFileInput[],
  ): Promise<{ baselineTreeSha256: string }>;
  applyCandidatePatch?(diffText: string): Promise<void>;
  readOptionalAgentsMd?(): Promise<string | undefined>;
  collectChangedFilePayloads?(): Promise<ChangedWorkspaceFilePayload[]>;
  snapshotWorkspaceDigest(): Promise<string>;
  checkpointCommit(label: string): Promise<void>;
  restoreLastCheckpoint(): Promise<void>;
  captureDiffFromBaseline(): Promise<CapturedDiff>;
  teardownWithProof(): Promise<TeardownProof>;
}

interface RawTransportBackend {
  readonly sandboxId: string;
  readonly providerLabel: string;
  readonly teardownReceipt?: Record<string, unknown> | null;
  provision(): Promise<void>;
  keepAlive?(): Promise<void>;
  putArchiveStream?(stream: ReadableStream<Uint8Array>): Promise<void>;
  putFile(relPath: string, content: Uint8Array): Promise<void>;
  getFile?(relPath: string): Promise<Uint8Array | null>;
  execRaw(command: string, timeoutMs: number): Promise<SandboxExecResult>;
  destroy(): Promise<void>;
  isStopped(): Promise<boolean>;
}

/**
 * Wraps a raw container/HTTP Hourglass backend (Cloudflare Containers DO or remote Hourglass router)
 * with git baseline initialization, read-only stage tamper rollback, unified diff extraction,
 * and mandatory two-phase teardown verification.
 */
class GitBackedHourglassSession implements HourglassSandboxSession {
  private readonly backend: RawTransportBackend;

  constructor(backend: RawTransportBackend) {
    this.backend = backend;
  }

  get sandboxId(): string {
    return this.backend.sandboxId;
  }

  get providerLabel(): string {
    return this.backend.providerLabel;
  }

  async exec(command: string, timeoutSecs: number = 60): Promise<SandboxExecResult> {
    const timeoutMs = Math.max(1000, Math.min(1_800_000, Math.round(timeoutSecs * 1000)));
    return await this.backend.execRaw(command, timeoutMs);
  }

  async keepAlive(): Promise<void> {
    if (this.backend.keepAlive) {
      await this.backend.keepAlive();
    }
  }

  private async initBaselineGit(): Promise<{ baselineTreeSha256: string }> {
    const gitInit = await this.exec(
      "rm -rf .git && git init -q && git config user.email 'orchestrator@hourglass.local' && git config user.name 'Hourglass Orchestrator' && git add -A && git commit -q -m 'baseline' --allow-empty && git tag -f hourglass-baseline",
      90,
    );
    if (gitInit.exit_code !== 0) {
      throw new GatewayProtocolError(
        502,
        "sandbox_baseline_failed",
        `failed to initialize git baseline in sandbox: ${gitInit.output.slice(0, 240)}`,
      );
    }

    const baselineTreeSha256 = await this.snapshotWorkspaceDigest();
    return { baselineTreeSha256 };
  }

  async stageBaseline(files: readonly WorkspaceFileInput[]): Promise<{ baselineTreeSha256: string }> {
    await this.backend.provision();
    for (const file of files) {
      const safe = normalizeConfinedWorkspacePath(file.path);
      await this.backend.putFile(safe, encoder.encode(file.content));
    }
    return await this.initBaselineGit();
  }

  async stageBaselineFromTarball(
    tarballStream: ReadableStream<Uint8Array>,
    overlayFiles: readonly WorkspaceFileInput[] = [],
  ): Promise<{ baselineTreeSha256: string }> {
    if (!this.backend.putArchiveStream) {
      throw new GatewayProtocolError(
        501,
        "archive_staging_unsupported",
        `sandbox backend '${this.providerLabel}' does not support streaming tarball hydration`,
      );
    }
    await this.backend.provision();
    await this.backend.putArchiveStream(tarballStream);
    for (const file of overlayFiles) {
      const safe = normalizeConfinedWorkspacePath(file.path);
      await this.backend.putFile(safe, encoder.encode(file.content));
    }
    return await this.initBaselineGit();
  }

  async applyCandidatePatch(diffText: string): Promise<void> {
    if (!diffText || diffText.trim().length === 0) {
      return;
    }
    const normalized = diffText.endsWith("\n") ? diffText : `${diffText}\n`;
    const patchPath = normalizeConfinedWorkspacePath(".hourglass-resume.patch");
    await this.backend.putFile(patchPath, encoder.encode(normalized));
    const applyRes = await this.exec(
      "git apply --binary --whitespace=nowarn .hourglass-resume.patch; code=$?; rm -f .hourglass-resume.patch; exit $code",
      60,
    );
    if (applyRes.exit_code !== 0) {
      throw new GatewayProtocolError(
        422,
        "resume_patch_conflict",
        `failed to apply resumed candidate diff cleanly onto baseline: ${applyRes.output.slice(0, 280)}`,
      );
    }
    await this.checkpointCommit("resume-seed");
  }

  async readOptionalAgentsMd(): Promise<string | undefined> {
    if (!this.backend.getFile) {
      return undefined;
    }
    const bytes = await this.backend.getFile("/workspace/AGENTS.md");
    if (!bytes || bytes.byteLength === 0) {
      return undefined;
    }
    const content = decoder.decode(bytes);
    return loadBoundedAncestorAgentsMd([{ path: "AGENTS.md", content }]);
  }

  async collectChangedFilePayloads(): Promise<ChangedWorkspaceFilePayload[]> {
    if (!this.backend.getFile) {
      throw new GatewayProtocolError(501, "file_read_unsupported", "backend cannot read changed files");
    }
    await this.exec("git add -N .", 15);
    const statusRes = await this.exec("git diff --name-status hourglass-baseline", 20);
    if (statusRes.exit_code !== 0) {
      throw new GatewayProtocolError(502, "sandbox_diff_failed", "failed to list changed file statuses");
    }

    const execCheckRes = await this.exec(
      "git diff --name-only hourglass-baseline | while IFS= read -r f; do [ -x \"$f\" ] && printf '%s\\n' \"$f\"; done; true",
      15,
    );
    const executablePaths = new Set(
      execCheckRes.output
        .split("\n")
        .map((l) => l.trim())
        .filter(Boolean),
    );

    const byPath = new Map<string, { deleted: boolean }>();
    for (const rawLine of statusRes.output.split("\n")) {
      const line = rawLine.trim();
      if (!line) continue;
      const parts = line.split("\t");
      const code = parts[0] ?? "";
      if (code.startsWith("R") && parts[1] && parts[2]) {
        byPath.set(parts[1], { deleted: true });
        byPath.set(parts[2], { deleted: false });
      } else if (code.startsWith("D") && parts[1]) {
        byPath.set(parts[1], { deleted: true });
      } else if (parts[1]) {
        byPath.set(parts[1], { deleted: false });
      }
    }

    const results: ChangedWorkspaceFilePayload[] = [];
    for (const [relPath, info] of [...byPath.entries()].sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))) {
      const safe = normalizeConfinedWorkspacePath(relPath);
      const cleanRel = safe.slice("/workspace/".length);
      const mode: "100644" | "100755" = executablePaths.has(cleanRel) ? "100755" : "100644";
      if (info.deleted) {
        results.push({ path: cleanRel, deleted: true, mode });
        continue;
      }
      const bytes = await this.backend.getFile(safe);
      if (bytes === null) {
        results.push({ path: cleanRel, deleted: true, mode });
        continue;
      }
      results.push({
        path: cleanRel,
        deleted: false,
        mode,
        content_base64: bytesToBase64(bytes),
      });
    }
    return results;
  }

  async snapshotWorkspaceDigest(): Promise<string> {
    const status = await this.exec(
      "git status --porcelain=v1 && git rev-parse HEAD^{tree}",
      15,
    );
    if (status.exit_code !== 0) {
      throw new GatewayProtocolError(502, "sandbox_digest_failed", "failed to inspect workspace digest");
    }
    return await sha256Hex(status.output.trim());
  }

  async checkpointCommit(label: string): Promise<void> {
    const safeLabel = label.replace(/[^A-Za-z0-9_.-]/g, "_");
    const res = await this.exec(
      `git add -A && (git diff --cached --quiet || git commit -q -m 'checkpoint:${safeLabel}')`,
      20,
    );
    if (res.exit_code !== 0) {
      throw new GatewayProtocolError(502, "sandbox_checkpoint_failed", "failed to commit stage checkpoint");
    }
  }

  async restoreLastCheckpoint(): Promise<void> {
    await this.exec("git reset --hard HEAD && git clean -fd", 15);
  }

  async captureDiffFromBaseline(): Promise<CapturedDiff> {
    await this.exec("git add -N .", 10);
    const diffRes = await this.exec("git diff --binary hourglass-baseline", 20);
    if (diffRes.exit_code !== 0) {
      throw new GatewayProtocolError(502, "sandbox_diff_failed", "failed to capture candidate git diff");
    }
    const namesRes = await this.exec("git diff --name-only hourglass-baseline", 15);
    const changedFiles = namesRes.output
      .split("\n")
      .map((line) => line.trim())
      .filter(Boolean)
      .sort();
    const diff = diffRes.output;
    const diffSha256 = await sha256Hex(diff);
    return {
      diff,
      diff_sha256: diffSha256,
      changed_files: changedFiles,
    };
  }

  async teardownWithProof(): Promise<TeardownProof> {
    const started = Date.now();
    await this.backend.destroy();
    const verified = await this.backend.isStopped();
    if (!verified) {
      throw new GatewayProtocolError(
        502,
        "teardown_unconfirmed",
        `sandbox '${this.sandboxId}' did not confirm terminal stopped state after destroy`,
      );
    }
    return {
      destroyed: true,
      verified_stopped: true,
      teardown_ms: Date.now() - started,
      ...(this.backend.teardownReceipt ? { receipt: this.backend.teardownReceipt } : {}),
    };
  }
}

class CloudflareContainerDoBackend implements RawTransportBackend {
  readonly sandboxId: string;
  readonly providerLabel = "cloudflare-container";
  private readonly ns: DurableObjectNamespaceLike;

  constructor(sandboxId: string, ns: DurableObjectNamespaceLike) {
    this.sandboxId = sandboxId;
    this.ns = ns;
  }

  private stub() {
    return this.ns.get(this.ns.idFromName(this.sandboxId));
  }

  async provision(): Promise<void> {
    const res = await this.stub().fetch("http://do.internal/provision", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        id: this.sandboxId,
        mode: "command",
        enable_internet: false,
        ttl_seconds: 3600,
      }),
    });
    if (!res.ok) {
      throw new GatewayProtocolError(
        502,
        "sandbox_provision_failed",
        `Cloudflare Container provision failed with HTTP ${res.status}`,
        res.status >= 500,
      );
    }
  }

  async putArchiveStream(stream: ReadableStream<Uint8Array>): Promise<void> {
    const res = await this.stub().fetch("http://do.internal/archive", {
      method: "PUT",
      headers: { "content-type": "application/gzip" },
      body: stream,
      duplex: "half",
    } as RequestInit);
    if (!res.ok) {
      const errText = await res.text();
      throw new GatewayProtocolError(
        502,
        "sandbox_archive_failed",
        `failed to unpack repository tarball into container (${res.status}): ${errText.slice(0, 200)}`,
      );
    }
  }

  async putFile(safeWorkspacePath: string, content: Uint8Array): Promise<void> {
    const copy = new Uint8Array(content.byteLength);
    copy.set(content);
    const res = await this.stub().fetch("http://do.internal/file", {
      method: "PUT",
      headers: {
        "content-type": "application/octet-stream",
        "x-workspace-path": safeWorkspacePath,
      },
      body: copy.buffer,
    });
    if (!res.ok) {
      throw new GatewayProtocolError(502, "sandbox_file_io_failed", `failed to stage ${safeWorkspacePath}`);
    }
  }

  async getFile(safeWorkspacePath: string): Promise<Uint8Array | null> {
    const res = await this.stub().fetch("http://do.internal/file", {
      method: "GET",
      headers: {
        "x-workspace-path": safeWorkspacePath,
      },
    });
    if (res.status === 404) {
      return null;
    }
    if (!res.ok) {
      throw new GatewayProtocolError(502, "sandbox_file_io_failed", `failed to read ${safeWorkspacePath}`);
    }
    return new Uint8Array(await res.arrayBuffer());
  }

  async execRaw(command: string, timeoutMs: number): Promise<SandboxExecResult> {
    const res = await this.stub().fetch("http://do.internal/exec", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        argv: ["/bin/bash", "-c", command],
        timeout_ms: timeoutMs,
      }),
    });
    if (!res.ok) {
      throw new GatewayProtocolError(502, "sandbox_exec_failed", `sandbox exec failed (${res.status})`);
    }
    const payload = (await res.json()) as {
      exit_code: number;
      stdout_b64?: string;
      stderr_b64?: string;
      timed_out?: boolean;
      exec_ms?: number;
    };
    const stdout = base64ToUtf8(payload.stdout_b64 ?? "");
    const stderr = base64ToUtf8(payload.stderr_b64 ?? "");
    const combined = stdout && stderr ? `${stdout}${stdout.endsWith("\n") ? "" : "\n"}${stderr}` : stdout || stderr;
    return {
      exit_code: Number(payload.exit_code ?? 1),
      output: combined,
      timed_out: payload.timed_out === true,
      duration_ms: Number(payload.exec_ms ?? 0),
    };
  }

  async destroy(): Promise<void> {
    const res = await this.stub().fetch("http://do.internal/destroy", { method: "DELETE" });
    if (!res.ok && res.status !== 404) {
      throw new GatewayProtocolError(502, "teardown_failed", `container destroy returned HTTP ${res.status}`);
    }
  }

  async isStopped(): Promise<boolean> {
    const res = await this.stub().fetch("http://do.internal/status", { method: "GET" });
    if (res.status === 404) {
      return true;
    }
    if (!res.ok) {
      return false;
    }
    const body = (await res.json()) as { status?: string };
    return body.status === "stopped";
  }

  async keepAlive(): Promise<void> {
    await this.stub().fetch("http://do.internal/status", { method: "GET" });
  }
}

interface RemoteHourglassBackendOptions {
  initialSandboxId: string;
  workloadId: string;
  baseUrl: string;
  apiKey: string;
  requestedProvider?: string;
  image?: string;
  provisionedAlready?: boolean;
  fetchImpl?: typeof fetch;
}

class RemoteHourglassHttpBackend implements RawTransportBackend {
  private _sandboxId: string;
  private _providerLabel = "hourglass-http";
  private _teardownReceipt: Record<string, unknown> | null = null;
  private readonly workloadId: string;
  private readonly baseUrl: string;
  private readonly apiKey: string;
  private readonly requestedProvider?: string;
  private readonly image: string;
  private provisioned: boolean;
  private readonly fetchImpl: typeof fetch;

  constructor(options: RemoteHourglassBackendOptions) {
    this._sandboxId = options.initialSandboxId;
    this.workloadId = options.workloadId;
    this.baseUrl = options.baseUrl.replace(/\/+$/, "");
    this.apiKey = options.apiKey;
    this.requestedProvider = options.requestedProvider?.trim() || undefined;
    this.image = options.image?.trim() || "node:22-bookworm";
    this.provisioned = options.provisionedAlready === true;
    const rawFetch = options.fetchImpl;
    this.fetchImpl = rawFetch ? ((input, init) => rawFetch(input, init)) : ((input, init) => globalThis.fetch(input, init));
  }

  get sandboxId(): string {
    return this._sandboxId;
  }

  get providerLabel(): string {
    return this._providerLabel;
  }

  get teardownReceipt(): Record<string, unknown> | null {
    return this._teardownReceipt;
  }

  private headers(extra: Record<string, string> = {}): Record<string, string> {
    return {
      authorization: `Bearer ${this.apiKey}`,
      ...extra,
    };
  }

  async provision(): Promise<void> {
    if (this.provisioned) {
      return;
    }
    const createBody: Record<string, unknown> = {
      surface: "sandbox",
      workload_id: this.workloadId,
      image: this.image,
      lease_seconds: 1800,
      ...(this.requestedProvider ? { provider: this.requestedProvider } : {}),
    };

    const res = await this.fetchImpl(`${this.baseUrl}/v1/sandboxes`, {
      method: "POST",
      headers: this.headers({
        "content-type": "application/json",
        accept: "application/json",
      }),
      body: JSON.stringify(createBody),
    });
    if (!res.ok) {
      const errText = await res.text().catch(() => "");
      throw new GatewayProtocolError(
        502,
        "sandbox_provision_failed",
        `Hourglass /v1/sandboxes provision failed with HTTP ${res.status}${errText ? `: ${errText.slice(0, 200)}` : ""}`,
        res.status === 429 || res.status >= 500,
      );
    }

    const body = (await res.json().catch(() => ({}))) as {
      sandbox_id?: string;
      provider?: string;
      data?: { sandbox_id?: string; provider_id?: string };
    };
    const assignedId = body.sandbox_id ?? body.data?.sandbox_id;
    if (typeof assignedId === "string" && assignedId.trim().length > 0) {
      this._sandboxId = assignedId.trim();
    }
    const resolvedProvider = body.provider ?? body.data?.provider_id ?? this.requestedProvider;
    if (typeof resolvedProvider === "string" && resolvedProvider.trim().length > 0) {
      this._providerLabel = "hourglass-http";
    }
    this.provisioned = true;
  }

  private async writeBinaryViaExec(targetAbsPath: string, content: Uint8Array): Promise<void> {
    const dirSep = targetAbsPath.lastIndexOf("/");
    const parentDir = dirSep > 0 ? targetAbsPath.slice(0, dirSep) : "/workspace";
    const quotedDir = shellSingleQuote(parentDir);
    const quotedFile = shellSingleQuote(targetAbsPath);

    if (content.byteLength === 0) {
      const emptyRes = await this.execRaw(`mkdir -p ${quotedDir} && : > ${quotedFile}`, 30_000);
      if (emptyRes.exit_code !== 0) {
        throw new GatewayProtocolError(
          502,
          "sandbox_file_io_failed",
          `Hourglass empty file stage failed for ${targetAbsPath}: ${emptyRes.output.slice(0, 200)}`,
        );
      }
      return;
    }

    // 8 KiB raw chunks (~10.9 KiB base64) stay safely below strict 16 KiB guest-agent argv caps.
    const CHUNK_BYTES = 8 * 1024;
    for (let offset = 0; offset < content.byteLength; offset += CHUNK_BYTES) {
      const slice = content.subarray(offset, Math.min(content.byteLength, offset + CHUNK_BYTES));
      const b64 = bytesToBase64(slice);
      const op = offset === 0 ? `mkdir -p ${quotedDir} && printf '%s' '${b64}' | base64 -d > ${quotedFile}` : `printf '%s' '${b64}' | base64 -d >> ${quotedFile}`;
      const res = await this.execRaw(op, 60_000);
      if (res.exit_code !== 0) {
        throw new GatewayProtocolError(
          502,
          "sandbox_file_io_failed",
          `Hourglass chunked file stage failed for ${targetAbsPath}: ${res.output.slice(0, 200)}`,
        );
      }
    }
  }

  async putArchiveStream(stream: ReadableStream<Uint8Array>): Promise<void> {
    const archiveBytes = await collectReadableStreamBytes(stream);
    if (archiveBytes.length < 18 || archiveBytes[0] !== 0x1f || archiveBytes[1] !== 0x8b || archiveBytes[2] !== 0x08) {
      throw new GatewayProtocolError(502, "sandbox_archive_failed", "repository archive is empty or not gzip");
    }
    const expectedDigest = await sha256Hex(archiveBytes);
    const tempTarPath = "/tmp/hourglass-baseline.tar.gz";
    await this.writeBinaryViaExec(tempTarPath, archiveBytes);
    const integrity = await this.execRaw(
      `test "$(wc -c < ${shellSingleQuote(tempTarPath)})" -eq ${archiveBytes.byteLength} && ` +
        `printf '%s  %s\\n' '${expectedDigest}' ${shellSingleQuote(tempTarPath)} | sha256sum -c - >/dev/null && ` +
        `gzip -t ${shellSingleQuote(tempTarPath)}`,
      60_000,
    );
    if (integrity.exit_code !== 0 || integrity.timed_out) {
      throw new GatewayProtocolError(502, "sandbox_archive_failed", "repository archive failed size, digest, or gzip verification");
    }
    const unpackRes = await this.execRaw(
      "mkdir -p /workspace && rm -rf /workspace/* /workspace/.[!.]* /workspace/..?* 2>/dev/null || true; tar -xzf /tmp/hourglass-baseline.tar.gz --strip-components=1 -C /workspace && rm -f /tmp/hourglass-baseline.tar.gz",
      120_000,
    );
    if (unpackRes.exit_code !== 0) {
      throw new GatewayProtocolError(
        502,
        "sandbox_archive_failed",
        `failed to unpack repository tarball in Hourglass sandbox: ${unpackRes.output.slice(0, 240)}`,
      );
    }
  }

  async putFile(safeWorkspacePath: string, content: Uint8Array): Promise<void> {
    if (content.byteLength <= 8 * 1024) {
      const dirSep = safeWorkspacePath.lastIndexOf("/");
      const parentDir = dirSep > 0 ? safeWorkspacePath.slice(0, dirSep) : "/workspace";
      if (parentDir !== "/workspace") {
        await this.execRaw(`mkdir -p ${shellSingleQuote(parentDir)}`, 15_000);
      }
      const res = await this.fetchImpl(
        `${this.baseUrl}/v1/sandboxes/${encodeURIComponent(this._sandboxId)}/files`,
        {
          method: "PUT",
          headers: this.headers({
            "content-type": "application/json",
            accept: "application/json",
          }),
          body: JSON.stringify({
            path: safeWorkspacePath,
            contents_b64: bytesToBase64(content),
          }),
        },
      );
      if (res.ok) {
        return;
      }
      if (res.status !== 400 && res.status !== 404 && res.status !== 422 && res.status !== 501 && res.status !== 502) {
        throw new GatewayProtocolError(502, "sandbox_file_io_failed", `Hourglass file stage failed (${res.status})`);
      }
    }
    await this.writeBinaryViaExec(safeWorkspacePath, content);
  }

  async getFile(safeWorkspacePath: string): Promise<Uint8Array | null> {
    const res = await this.fetchImpl(
      `${this.baseUrl}/v1/sandboxes/${encodeURIComponent(this._sandboxId)}/files?path=${encodeURIComponent(safeWorkspacePath)}`,
      {
        method: "GET",
        headers: this.headers({ accept: "application/json" }),
      },
    );
    if (res.status === 404) {
      return null;
    }
    if (res.ok) {
      const body = (await res.json().catch(() => ({}))) as {
        contents_b64?: string;
        contents?: number[] | string;
        data?: {
          contents_b64?: string;
          contents?: number[] | string;
          bytes?: number[];
        };
      };
      const b64 = body.data?.contents_b64 ?? body.contents_b64;
      if (typeof b64 === "string") {
        return base64ToBytes(b64);
      }
      const rawArr = body.data?.bytes ?? (Array.isArray(body.data?.contents) ? body.data.contents : Array.isArray(body.contents) ? body.contents : null);
      if (Array.isArray(rawArr)) {
        return Uint8Array.from(rawArr.map((v) => Number(v) & 0xff));
      }
      const textVal = typeof body.data?.contents === "string" ? body.data.contents : typeof body.contents === "string" ? body.contents : null;
      if (typeof textVal === "string") {
        return encoder.encode(textVal);
      }
    }

    const quoted = shellSingleQuote(safeWorkspacePath);
    const fallback = await this.execRaw(
      `if [ ! -f ${quoted} ]; then exit 44; fi; base64 < ${quoted} | tr -d '\\n\\r '`,
      30_000,
    );
    if (fallback.exit_code === 44) {
      return null;
    }
    if (fallback.exit_code !== 0) {
      throw new GatewayProtocolError(
        502,
        "sandbox_file_io_failed",
        `Hourglass file read failed for ${safeWorkspacePath}`,
      );
    }
    return base64ToBytes(fallback.output.trim());
  }

  async execRaw(command: string, timeoutMs: number): Promise<SandboxExecResult> {
    const wrappedCommand = `mkdir -p /workspace && cd /workspace && (\n${command}\n)`;
    const res = await this.fetchImpl(
      `${this.baseUrl}/v1/sandboxes/${encodeURIComponent(this._sandboxId)}/exec`,
      {
        method: "POST",
        headers: this.headers({
          "content-type": "application/json",
          accept: "application/json",
        }),
        body: JSON.stringify({
          argv: ["/bin/sh", "-c", wrappedCommand],
          timeout_ms: timeoutMs,
        }),
      },
    );
    if (res.status === 504) {
      return {
        exit_code: 124,
        output: "",
        timed_out: true,
        duration_ms: timeoutMs,
      };
    }
    if (!res.ok) {
      const errText = await res.text().catch(() => "");
      throw new GatewayProtocolError(
        502,
        "sandbox_exec_failed",
        `Hourglass exec failed (${res.status})${errText ? `: ${errText.slice(0, 200)}` : ""}`,
        res.status === 429 || res.status >= 500,
      );
    }
    const payload = (await res.json()) as {
      exit_code?: number;
      stdout_b64?: string;
      stderr_b64?: string;
      stdout?: unknown;
      stderr?: unknown;
      timed_out?: boolean;
      exec_ms?: number;
      duration_ms?: number;
      data?: {
        exit_code?: number;
        stdout_b64?: string;
        stderr_b64?: string;
        stdout?: unknown;
        stderr?: unknown;
        timed_out?: boolean;
        duration_ms?: number;
      };
      receipt?: {
        timings?: { exec_ms?: number };
      };
    };
    const stdout = decodeOutputBytesOrText(
      payload.data?.stdout ?? payload.stdout,
      payload.data?.stdout_b64 ?? payload.stdout_b64,
    );
    const stderr = decodeOutputBytesOrText(
      payload.data?.stderr ?? payload.stderr,
      payload.data?.stderr_b64 ?? payload.stderr_b64,
    );
    const combined =
      stdout && stderr ? `${stdout}${stdout.endsWith("\n") ? "" : "\n"}${stderr}` : stdout || stderr;
    const exitCode = Number(payload.data?.exit_code ?? payload.exit_code ?? 0);
    const timedOut =
      payload.data?.timed_out === true || payload.timed_out === true || exitCode === 124;
    const durationMs = Number(
      payload.receipt?.timings?.exec_ms ??
        payload.data?.duration_ms ??
        payload.duration_ms ??
        payload.exec_ms ??
        0,
    );
    return {
      exit_code: exitCode,
      output: combined,
      timed_out: timedOut,
      duration_ms: durationMs,
    };
  }

  async destroy(): Promise<void> {
    const res = await this.fetchImpl(
      `${this.baseUrl}/v1/sandboxes/${encodeURIComponent(this._sandboxId)}`,
      {
        method: "DELETE",
        headers: this.headers({ accept: "application/json" }),
      },
    );
    if (res.status === 404) {
      return;
    }
    if (!res.ok) {
      throw new GatewayProtocolError(502, "teardown_failed", `Hourglass destroy returned HTTP ${res.status}`);
    }
    const body = (await res.json().catch(() => null)) as Record<string, unknown> | null;
    if (body && typeof body === "object") {
      if (body.execution_receipt && typeof body.execution_receipt === "object") {
        this._teardownReceipt = {
          execution_receipt: body.execution_receipt,
          ...(body.receipt && typeof body.receipt === "object" ? { hourglass_receipt: body.receipt } : {}),
        };
      } else if (body.receipt && typeof body.receipt === "object") {
        this._teardownReceipt = body.receipt as Record<string, unknown>;
      }
    }
  }

  async isStopped(): Promise<boolean> {
    const res = await this.fetchImpl(
      `${this.baseUrl}/v1/sandboxes/${encodeURIComponent(this._sandboxId)}`,
      {
        method: "GET",
        headers: this.headers({ accept: "application/json" }),
      },
    );
    if (res.status === 404 || res.status === 410) {
      return true;
    }
    if (!res.ok) {
      return false;
    }
    const body = (await res.json().catch(() => ({}))) as {
      status?: string;
      state?: string;
      destroyed?: boolean;
      data?: { state?: string; status?: string; destroyed?: boolean };
    };
    if (body.destroyed === true || body.data?.destroyed === true) {
      return true;
    }
    const state = String(body.data?.state ?? body.data?.status ?? body.state ?? body.status ?? "").toLowerCase();
    return state === "stopped" || state === "destroyed" || state === "completed" || state === "terminated";
  }

  async keepAlive(): Promise<void> {
    if (!this.provisioned) {
      return;
    }
    await this.fetchImpl(
      `${this.baseUrl}/v1/sandboxes/${encodeURIComponent(this._sandboxId)}`,
      {
        method: "GET",
        headers: this.headers({ accept: "application/json" }),
      },
    ).catch(() => null);
  }
}

/**
 * Pure V8-isolate virtual git workspace backend used ONLY for local `wrangler dev --local`
 * smoke tests (`ALLOW_LOCAL_GIT_SANDBOX=1`) when Docker containers are not attached to Miniflare.
 */
export class VirtualGitSandboxSession implements HourglassSandboxSession {
  readonly sandboxId: string;
  readonly providerLabel = "virtual-git";
  private baseline = new Map<string, string>();
  private checkpoint = new Map<string, string>();
  private files = new Map<string, string>();
  private stopped = false;

  constructor(sandboxId: string) {
    this.sandboxId = sandboxId;
  }

  async stageBaseline(files: readonly WorkspaceFileInput[]): Promise<{ baselineTreeSha256: string }> {
    this.baseline.clear();
    this.checkpoint.clear();
    this.files.clear();
    for (const f of files) {
      const safe = normalizeConfinedWorkspacePath(f.path).slice("/workspace/".length);
      this.baseline.set(safe, f.content);
      this.checkpoint.set(safe, f.content);
      this.files.set(safe, f.content);
    }
    return { baselineTreeSha256: await this.snapshotWorkspaceDigest() };
  }

  async snapshotWorkspaceDigest(): Promise<string> {
    const rows = [...this.files.entries()]
      .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
      .map(([k, v]) => `${k}\0${v}`);
    return await sha256Hex(rows.join("\n"));
  }

  async checkpointCommit(_label: string): Promise<void> {
    this.checkpoint = new Map(this.files);
  }

  async restoreLastCheckpoint(): Promise<void> {
    this.files = new Map(this.checkpoint);
  }

  async captureDiffFromBaseline(): Promise<CapturedDiff> {
    const allPaths = new Set([...this.baseline.keys(), ...this.files.keys()]);
    const sorted = [...allPaths].sort();
    const diffBlocks: string[] = [];
    const changedFiles: string[] = [];

    for (const rel of sorted) {
      const before = this.baseline.get(rel);
      const after = this.files.get(rel);
      if (before === after) {
        continue;
      }
      changedFiles.push(rel);
      const beforeLines = before !== undefined ? before.replace(/\n$/, "").split("\n") : [];
      const afterLines = after !== undefined ? after.replace(/\n$/, "").split("\n") : [];
      diffBlocks.push(
        [
          `diff --git a/${rel} b/${rel}`,
          `--- ${before !== undefined ? `a/${rel}` : "/dev/null"}`,
          `+++ ${after !== undefined ? `b/${rel}` : "/dev/null"}`,
          `@@ -1,${beforeLines.length} +1,${afterLines.length} @@`,
          ...beforeLines.map((l) => `-${l}`),
          ...afterLines.map((l) => `+${l}`),
        ].join("\n"),
      );
    }

    const diff = diffBlocks.length > 0 ? `${diffBlocks.join("\n")}\n` : "";
    return {
      diff,
      diff_sha256: await sha256Hex(diff),
      changed_files: changedFiles,
    };
  }

  async exec(command: string): Promise<SandboxExecResult> {
    if (this.stopped) {
      throw new GatewayProtocolError(409, "sandbox_not_running", "virtual sandbox is stopped");
    }
    const started = Date.now();
    const trimmed = command.trim();

    // Support heredoc writes: `cat <<'EOF' > path\n...\nEOF`
    const heredocMatch = /^cat\s+<<['"]?(\w+)['"]?\s*>\s*([^\s]+)\n([\s\S]*?)\n\1\s*$/.exec(trimmed);
    if (heredocMatch) {
      const target = normalizeConfinedWorkspacePath(heredocMatch[2]!).slice("/workspace/".length);
      this.files.set(target, `${heredocMatch[3]!}\n`);
      return { exit_code: 0, output: "", timed_out: false, duration_ms: Date.now() - started };
    }

    if (trimmed === "ls" || trimmed === "find . -maxdepth 3") {
      return {
        exit_code: 0,
        output: `${[...this.files.keys()].sort().join("\n")}\n`,
        timed_out: false,
        duration_ms: Date.now() - started,
      };
    }

    if (trimmed.startsWith("cat ")) {
      const paths = trimmed
        .slice(4)
        .trim()
        .split(/\s+/)
        .map((p) => normalizeConfinedWorkspacePath(p).slice("/workspace/".length));
      const chunks: string[] = [];
      for (const p of paths) {
        if (!this.files.has(p)) {
          return {
            exit_code: 1,
            output: `cat: ${p}: No such file or directory\n`,
            timed_out: false,
            duration_ms: Date.now() - started,
          };
        }
        chunks.push(this.files.get(p)!);
      }
      return { exit_code: 0, output: chunks.join(""), timed_out: false, duration_ms: Date.now() - started };
    }

    if (trimmed.startsWith("git diff")) {
      const captured = await this.captureDiffFromBaseline();
      return { exit_code: 0, output: captured.diff, timed_out: false, duration_ms: Date.now() - started };
    }

    if (trimmed.startsWith("git status")) {
      const captured = await this.captureDiffFromBaseline();
      const lines = captured.changed_files.map((f) => ` M ${f}`).join("\n");
      return {
        exit_code: 0,
        output: lines ? `${lines}\n` : "",
        timed_out: false,
        duration_ms: Date.now() - started,
      };
    }

    if (trimmed === "npm test" || trimmed.startsWith("node --test")) {
      // Lightweight virtual test runner checking `virtual-test` assertions over workspace files.
      const filesObj = Object.fromEntries(this.files.entries());
      const mathSrc = filesObj["src/math.js"] ?? "";
      if (mathSrc) {
        const negativeOk = !mathSrc.includes("if (b <= 0) return 0;");
        const sumOk = mathSrc.includes("return a + b;");
        if (sumOk && negativeOk) {
          return {
            exit_code: 0,
            output: "pass 2\nfail 0\n",
            timed_out: false,
            duration_ms: Date.now() - started,
          };
        }
        return {
          exit_code: 1,
          output: `fail 1: expected add(2, -3) === -1 (${sumOk ? "negative guard bug present" : "sum broken"})\n`,
          timed_out: false,
          duration_ms: Date.now() - started,
        };
      }
      return { exit_code: 0, output: "ok\n", timed_out: false, duration_ms: Date.now() - started };
    }

    return {
      exit_code: 0,
      output: `executed: ${trimmed}\n`,
      timed_out: false,
      duration_ms: Date.now() - started,
    };
  }

  async teardownWithProof(): Promise<TeardownProof> {
    this.stopped = true;
    this.files.clear();
    return {
      destroyed: true,
      verified_stopped: this.stopped,
      teardown_ms: 1,
    };
  }
}

export function createHourglassSandboxSession(
  jobId: string,
  env: OrchestratorEnv,
  requestedBackend?: "container" | "hourglass_http" | "local_git",
  fetchImpl: typeof fetch = fetch,
  existingSandboxId?: string,
): HourglassSandboxSession {
  const sandboxId = existingSandboxId || `sbx_${jobId.replace(/[^A-Za-z0-9_-]/g, "_")}`;
  const hourglassUrl = (env.HOURGLASS_URL ?? env.HOURGLASS_BRIDGE_URL)?.trim();
  const hourglassKey = (env.HOURGLASS_API_KEY ?? env.HOURGLASS_BRIDGE_API_KEY)?.trim();
  const mode =
    requestedBackend ??
    (hourglassUrl && hourglassKey
      ? "hourglass_http"
      : env.ALLOW_LOCAL_GIT_SANDBOX === "1"
        ? "local_git"
        : "container");

  if (mode === "local_git") {
    if (env.ALLOW_LOCAL_GIT_SANDBOX !== "1") {
      throw new GatewayProtocolError(
        403,
        "sandbox_backend_disabled",
        "local_git virtual sandbox requires ALLOW_LOCAL_GIT_SANDBOX=1",
      );
    }
    return new VirtualGitSandboxSession(sandboxId);
  }

  if (mode === "hourglass_http") {
    if (!hourglassUrl || !hourglassKey) {
      throw new GatewayProtocolError(
        503,
        "hourglass_bridge_unconfigured",
        "HOURGLASS_URL and HOURGLASS_API_KEY (or HOURGLASS_BRIDGE_URL / HOURGLASS_BRIDGE_API_KEY) are required for hourglass_http backend",
      );
    }
    return new GitBackedHourglassSession(
      new RemoteHourglassHttpBackend({
        initialSandboxId: sandboxId,
        workloadId: jobId,
        baseUrl: hourglassUrl,
        apiKey: hourglassKey,
        requestedProvider: env.HOURGLASS_PROVIDER,
        image: env.HOURGLASS_IMAGE,
        provisionedAlready: Boolean(existingSandboxId),
        fetchImpl,
      }),
    );
  }

  if (!env.SANDBOX_CONTAINER) {
    throw new GatewayProtocolError(
      503,
      "container_binding_missing",
      "SANDBOX_CONTAINER Durable Object binding is not configured",
    );
  }
  return new GitBackedHourglassSession(
    new CloudflareContainerDoBackend(sandboxId, env.SANDBOX_CONTAINER),
  );
}

export { bytesToBase64 };
