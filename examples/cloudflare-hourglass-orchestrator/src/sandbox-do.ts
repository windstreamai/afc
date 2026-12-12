import type { DurableObjectStateLike, OrchestratorEnv } from "./types.ts";

const GUEST_PORT = 8080;
const META_KEY = "hourglass_sandbox_meta";

interface PersistedSandboxMeta {
  id: string;
  status: "running" | "stopped";
  enable_internet: boolean;
  created_at_ms: number;
  stopped_at_ms: number | null;
}

export function normalizeConfinedWorkspacePath(rawPath: string): string {
  if (typeof rawPath !== "string" || rawPath.includes("\0") || rawPath.includes("\\")) {
    throw new Error("invalid_path");
  }
  const stripped = rawPath.startsWith("/workspace/")
    ? rawPath.slice("/workspace/".length)
    : rawPath.replace(/^\/+/, "");
  if (!stripped) {
    throw new Error("invalid_path");
  }
  const parts = stripped.split("/");
  for (const part of parts) {
    if (!part || part === "." || part === "..") {
      throw new Error("invalid_path");
    }
  }
  return `/workspace/${parts.join("/")}`;
}

function jsonResp(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });
}

/**
 * Hourglass-compatible Cloudflare Containers Durable Object (`SandboxContainer`).
 * - Write-only `env` (never persisted to DO storage or echoed in status/errors).
 * - Outbound internet disabled by default (`enableInternet: false`).
 * - TTL alarm auto-destroys leaked containers.
 * - Positive teardown (`DELETE /destroy` + `GET /status` -> `stopped` / `404`).
 */
export class SandboxContainerCore {
  private readonly ctx: DurableObjectStateLike;
  private metaCache: PersistedSandboxMeta | null | undefined = undefined;

  constructor(ctx: DurableObjectStateLike, _env: OrchestratorEnv) {
    this.ctx = ctx;
  }

  private async loadMeta(): Promise<PersistedSandboxMeta | null> {
    if (this.metaCache !== undefined) {
      return this.metaCache;
    }
    const stored = await this.ctx.storage.get<PersistedSandboxMeta>(META_KEY);
    this.metaCache = stored ?? null;
    return this.metaCache;
  }

  private async saveMeta(meta: PersistedSandboxMeta): Promise<void> {
    this.metaCache = meta;
    await this.ctx.storage.put(META_KEY, meta);
  }

  private async refreshSlidingLease(meta: PersistedSandboxMeta): Promise<void> {
    const now = Date.now();
    const maxDeadline = meta.created_at_ms + 2 * 3600 * 1000;
    if (this.ctx.container?.running && now < maxDeadline) {
      await this.ctx.storage.setAlarm(Math.min(maxDeadline, now + 1800 * 1000));
    }
  }

  async alarm(): Promise<void> {
    try {
      const meta = await this.loadMeta();
      if (this.ctx.container?.running) {
        await this.ctx.container.destroy();
      }
      if (meta && meta.status === "running") {
        meta.status = "stopped";
        meta.stopped_at_ms = Date.now();
        await this.saveMeta(meta);
      }
    } catch {
      // Scrubbed alarm boundary.
    }
  }

  async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    try {
      if (request.method === "POST" && url.pathname === "/provision") {
        const started = Date.now();
        const body = (await request.json()) as Record<string, unknown>;
        const id = typeof body.id === "string" && body.id.trim() ? body.id.trim() : "";
        if (!id) {
          return jsonResp(400, { error: "invalid_request", code: "invalid_request", step: "provision" });
        }
        const existing = await this.loadMeta();
        if (existing?.status === "running") {
          if (existing.id === id && this.ctx.container?.running) {
            return jsonResp(200, {
              id,
              sandbox_id: id,
              status: "running",
              cold_start: false,
              reattached: true,
              provision_ms: Date.now() - started,
            });
          }
          return jsonResp(409, { error: "sandbox_exists", code: "invalid_request", step: "provision" });
        }
        if (!this.ctx.container) {
          return jsonResp(502, { error: "container_unavailable", code: "provider_5xx", step: "provision" });
        }
        const enableInternet = body.enable_internet === true;
        const ttlSeconds =
          typeof body.ttl_seconds === "number" && body.ttl_seconds > 0 ? body.ttl_seconds : 900;
        const coldStart = !this.ctx.container.running;

        await this.ctx.container.start({
          enableInternet,
          ...(body.env && typeof body.env === "object"
            ? { env: body.env as Record<string, string> }
            : {}),
        });
        if (typeof this.ctx.container.monitor === "function" && typeof this.ctx.waitUntil === "function") {
          this.ctx.waitUntil(this.ctx.container.monitor().catch(() => {}));
        }

        const port = this.ctx.container.getTcpPort(GUEST_PORT);
        let initRes: Response | null = null;
        for (let attempt = 0; attempt < 40; attempt++) {
          try {
            const candidate = await port.fetch("http://container.internal/__internal/init", {
              method: "POST",
              headers: { "content-type": "application/json" },
              body: JSON.stringify({ mode: "command", env: body.env ?? {} }),
            });
            if (candidate.ok) {
              initRes = candidate;
              break;
            }
          } catch {
            // Guest HTTP daemon inside Firecracker microVM is still binding port 8080 on cold start.
          }
          await new Promise((resolve) => setTimeout(resolve, 500));
        }
        if (!initRes || !initRes.ok) {
          return jsonResp(502, { error: "provision_failed", code: "provider_5xx", step: "provision" });
        }

        const now = Date.now();
        await this.saveMeta({
          id,
          status: "running",
          enable_internet: enableInternet,
          created_at_ms: now,
          stopped_at_ms: null,
        });
        await this.ctx.storage.setAlarm(now + Math.round(ttlSeconds * 1000));

        return jsonResp(201, {
          id,
          sandbox_id: id,
          status: "running",
          cold_start: coldStart,
          provision_ms: Date.now() - started,
        });
      }

      if (request.method === "GET" && url.pathname === "/status") {
        const meta = await this.loadMeta();
        if (!meta || meta.status === "stopped") {
          return jsonResp(404, { error: "not_found", code: "not_found", step: "status" });
        }
        // Sliding 30-minute inactivity lease (capped at 2 hours max lifetime) so active
        // long-running multi-stage builds are never reaped mid-flight while orphaned sandboxes auto-reap.
        const now = Date.now();
        await this.refreshSlidingLease(meta);
        return jsonResp(200, {
          id: meta.id,
          mode: "command",
          status: this.ctx.container?.running ? "running" : "stopped",
          exit_code: null,
          active_duration_ms: Math.max(0, now - meta.created_at_ms),
        });
      }

      if (request.method === "PUT" && url.pathname === "/archive") {
        const meta = await this.loadMeta();
        if (!meta || meta.status !== "running" || !this.ctx.container?.running) {
          return jsonResp(409, { error: "sandbox_not_running", code: "invalid_request", step: "archive" });
        }
        await this.refreshSlidingLease(meta);
        const port = this.ctx.container.getTcpPort(GUEST_PORT);
        return await port.fetch("http://container.internal/__internal/archive", {
          method: "PUT",
          headers: { "content-type": "application/gzip" },
          body: request.body,
          duplex: "half",
        } as RequestInit);
      }

      if (url.pathname === "/file" && (request.method === "PUT" || request.method === "GET")) {
        const meta = await this.loadMeta();
        if (!meta || meta.status !== "running" || !this.ctx.container?.running) {
          return jsonResp(409, { error: "sandbox_not_running", code: "invalid_request", step: "file_io" });
        }
        await this.refreshSlidingLease(meta);
        const rawPath = request.headers.get("x-workspace-path") ?? "";
        let safePath: string;
        try {
          safePath = normalizeConfinedWorkspacePath(rawPath);
        } catch {
          return jsonResp(400, { error: "invalid_path", code: "invalid_request", step: "file_io" });
        }
        const port = this.ctx.container.getTcpPort(GUEST_PORT);
        return await port.fetch("http://container.internal/__internal/file", {
          method: request.method,
          headers: {
            "content-type": "application/octet-stream",
            "x-workspace-path": safePath,
          },
          body: request.method === "PUT" ? await request.arrayBuffer() : undefined,
        });
      }

      if (request.method === "POST" && url.pathname === "/exec") {
        const meta = await this.loadMeta();
        if (!meta || meta.status !== "running" || !this.ctx.container?.running) {
          return jsonResp(409, { error: "sandbox_not_running", code: "invalid_request", step: "exec" });
        }
        await this.refreshSlidingLease(meta);
        const port = this.ctx.container.getTcpPort(GUEST_PORT);
        return await port.fetch("http://container.internal/__internal/exec", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: await request.arrayBuffer(),
        });
      }

      if (request.method === "DELETE" && url.pathname === "/destroy") {
        const started = Date.now();
        const meta = await this.loadMeta();
        if (this.ctx.container?.running) {
          await this.ctx.container.destroy();
        }
        if (meta && meta.status !== "stopped") {
          meta.status = "stopped";
          meta.stopped_at_ms = Date.now();
          await this.saveMeta(meta);
        }
        return jsonResp(200, {
          destroyed: true,
          teardown_ms: Date.now() - started,
        });
      }

      return jsonResp(404, { error: "not_found", code: "not_found", step: "routing" });
    } catch {
      return jsonResp(500, { error: "internal_error", code: "internal_error", step: "internal" });
    }
  }
}
