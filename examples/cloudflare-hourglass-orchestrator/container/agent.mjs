import { spawn } from "node:child_process";
import * as fs from "node:fs/promises";
import * as http from "node:http";
import * as os from "node:os";
import * as path from "node:path";
import { pipeline } from "node:stream/promises";
import { fileURLToPath } from "node:url";

const WORKSPACE_ROOT = "/workspace";
const GUEST_PORT = 8080;

export function resolveConfinedPath(workspacePath, rootDir = WORKSPACE_ROOT) {
  if (typeof workspacePath !== "string" || workspacePath.includes("\0")) {
    throw new Error("invalid_path");
  }
  const normalized = workspacePath.startsWith(`${WORKSPACE_ROOT}/`)
    ? workspacePath.slice(`${WORKSPACE_ROOT}/`.length)
    : workspacePath.replace(/^\/+/, "");
  if (normalized.length === 0 || normalized.includes("\\")) {
    throw new Error("invalid_path");
  }
  const parts = normalized.split("/");
  for (const part of parts) {
    if (!part || part === "." || part === "..") {
      throw new Error("invalid_path");
    }
  }
  const resolvedRoot = path.resolve(rootDir);
  const resolvedTarget = path.resolve(resolvedRoot, ...parts);
  if (resolvedTarget !== resolvedRoot && !resolvedTarget.startsWith(`${resolvedRoot}${path.sep}`)) {
    throw new Error("invalid_path");
  }
  return resolvedTarget;
}

export function createGuestHandler(rootDir = WORKSPACE_ROOT) {
  let status = "running";
  let baseEnv = Object.create(null);

  function buildCleanEnv(extra) {
    const env = Object.create(null);
    env.PATH = process.env.PATH || "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
    env.HOME = os.homedir() || "/tmp";
    env.LANG = "C.UTF-8";
    env.GIT_TERMINAL_PROMPT = "0";
    for (const [k, v] of Object.entries(baseEnv)) {
      if (typeof v === "string") env[k] = v;
    }
    if (extra && typeof extra === "object") {
      for (const [k, v] of Object.entries(extra)) {
        if (typeof v === "string") env[k] = v;
      }
    }
    return env;
  }

  return async function handle(req, res) {
    const sendJson = (code, payload) => {
      const body = Buffer.from(JSON.stringify(payload));
      res.writeHead(code, {
        "content-type": "application/json",
        "content-length": String(body.length),
      });
      res.end(body);
    };

    const readBody = () =>
      new Promise((resolve, reject) => {
        const chunks = [];
        let size = 0;
        req.on("data", (chunk) => {
          size += chunk.length;
          if (size > 32 * 1024 * 1024) {
            reject(new Error("payload_too_large"));
            req.destroy();
            return;
          }
          chunks.push(chunk);
        });
        req.on("end", () => resolve(Buffer.concat(chunks)));
        req.on("error", reject);
      });

    try {
      const url = new URL(req.url || "/", "http://container.internal");

      if (req.method === "POST" && url.pathname === "/__internal/init") {
        const raw = JSON.parse((await readBody()).toString("utf8") || "{}");
        baseEnv = Object.create(null);
        if (raw.env && typeof raw.env === "object") {
          for (const [k, v] of Object.entries(raw.env)) {
            if (typeof v === "string") baseEnv[k] = v;
          }
        }
        status = "running";
        await fs.mkdir(rootDir, { recursive: true });
        return sendJson(200, { ok: true, status });
      }

      if (req.method === "GET" && url.pathname === "/__internal/status") {
        return sendJson(200, { mode: "command", status, exit_code: null });
      }

      if (req.method === "PUT" && url.pathname === "/__internal/archive") {
        await fs.mkdir(rootDir, { recursive: true });
        // Clear existing entries so Workflow step retries unpack onto a clean workspace.
        const existingEntries = await fs.readdir(rootDir);
        await Promise.all(
          existingEntries.map((entry) =>
            fs.rm(path.join(rootDir, entry), { recursive: true, force: true }),
          ),
        );

        const started = Date.now();
        const unpackResult = await new Promise((resolve) => {
          const child = spawn(
            "tar",
            ["-xzof", "-", "--strip-components=1", "-C", rootDir],
            {
              cwd: rootDir,
              env: buildCleanEnv(),
              stdio: ["pipe", "pipe", "pipe"],
            },
          );
          const errChunks = [];
          const timer = setTimeout(() => {
            try {
              child.kill("SIGKILL");
            } catch {
              // exited
            }
          }, 180_000);

          child.stderr.on("data", (c) => errChunks.push(c));

          pipeline(req, child.stdin).catch(() => {
            try {
              child.stdin.destroy();
            } catch {
              // closed
            }
          });

          child.on("close", (code) => {
            clearTimeout(timer);
            resolve({
              exit_code: typeof code === "number" ? code : 1,
              stderr: Buffer.concat(errChunks).toString("utf8"),
              unpack_ms: Date.now() - started,
            });
          });
        });

        if (unpackResult.exit_code !== 0) {
          return sendJson(502, {
            error: "archive_unpack_failed",
            detail: String(unpackResult.stderr || "").slice(0, 240),
          });
        }
        return sendJson(200, {
          ok: true,
          unpack_ms: unpackResult.unpack_ms,
        });
      }

      if (url.pathname === "/__internal/file" && (req.method === "PUT" || req.method === "GET")) {
        const headerPath = req.headers["x-workspace-path"];
        const target = resolveConfinedPath(Array.isArray(headerPath) ? headerPath[0] : headerPath, rootDir);
        if (req.method === "PUT") {
          const bytes = await readBody();
          await fs.mkdir(path.dirname(target), { recursive: true });
          await fs.writeFile(target, bytes);
          return sendJson(200, { path: headerPath, bytes_written: bytes.length });
        }
        try {
          const bytes = await fs.readFile(target);
          res.writeHead(200, {
            "content-type": "application/octet-stream",
            "content-length": String(bytes.length),
          });
          return res.end(bytes);
        } catch {
          return sendJson(404, { error: "file_not_found" });
        }
      }

      if (req.method === "POST" && url.pathname === "/__internal/exec") {
        const raw = JSON.parse((await readBody()).toString("utf8") || "{}");
        const argv = Array.isArray(raw.argv) && raw.argv.length > 0
          ? raw.argv.map(String)
          : ["/bin/bash", "-c", String(raw.command || "")];
        const timeoutMs = Math.max(100, Math.min(300_000, Number(raw.timeout_ms || 60_000)));
        const started = Date.now();
        const useProcessGroup = process.platform !== "win32";

        const result = await new Promise((resolve) => {
          let settled = false;
          const finish = (payload) => {
            if (settled) return;
            settled = true;
            resolve(payload);
          };

          const child = spawn(argv[0], argv.slice(1), {
            cwd: rootDir,
            env: buildCleanEnv(raw.env),
            stdio: ["ignore", "pipe", "pipe"],
            detached: useProcessGroup,
          });
          const outChunks = [];
          const errChunks = [];
          let timedOut = false;
          let exitDrainTimer = null;

          const killTree = (sig) => {
            if (useProcessGroup && typeof child.pid === "number") {
              try {
                process.kill(-child.pid, sig);
                return;
              } catch {
                // fall back to direct child signal
              }
            }
            try {
              child.kill(sig);
            } catch {
              // exited
            }
          };

          const timer = setTimeout(() => {
            timedOut = true;
            killTree("SIGTERM");
            setTimeout(() => {
              killTree("SIGKILL");
              try { child.stdout.destroy(); } catch { /* closed */ }
              try { child.stderr.destroy(); } catch { /* closed */ }
              finish({
                exit_code: 124,
                stdout_b64: Buffer.concat(outChunks).toString("base64"),
                stderr_b64: Buffer.concat(errChunks).toString("base64"),
                timed_out: true,
                exec_ms: Date.now() - started,
              });
            }, 1500);
          }, timeoutMs);

          child.stdout.on("data", (c) => outChunks.push(c));
          child.stderr.on("data", (c) => errChunks.push(c));
          child.on("error", (err) => {
            clearTimeout(timer);
            if (exitDrainTimer) clearTimeout(exitDrainTimer);
            finish({
              exit_code: 127,
              stdout_b64: "",
              stderr_b64: Buffer.from(String(err.message || "spawn_failed")).toString("base64"),
              timed_out: false,
              exec_ms: Date.now() - started,
            });
          });
          child.on("exit", (code) => {
            // If a backgrounded grandchild inherited stdout/stderr pipes, reap the process group
            // and bound pipe drain to 500ms so `/__internal/exec` never hangs after shell exit.
            exitDrainTimer = setTimeout(() => {
              clearTimeout(timer);
              killTree("SIGKILL");
              try { child.stdout.destroy(); } catch { /* closed */ }
              try { child.stderr.destroy(); } catch { /* closed */ }
              finish({
                exit_code: timedOut ? 124 : (typeof code === "number" ? code : 1),
                stdout_b64: Buffer.concat(outChunks).toString("base64"),
                stderr_b64: Buffer.concat(errChunks).toString("base64"),
                timed_out: timedOut,
                exec_ms: Date.now() - started,
              });
            }, 500);
          });
          child.on("close", (code) => {
            clearTimeout(timer);
            if (exitDrainTimer) clearTimeout(exitDrainTimer);
            killTree("SIGKILL");
            finish({
              exit_code: timedOut ? 124 : (typeof code === "number" ? code : 1),
              stdout_b64: Buffer.concat(outChunks).toString("base64"),
              stderr_b64: Buffer.concat(errChunks).toString("base64"),
              timed_out: timedOut,
              exec_ms: Date.now() - started,
            });
          });
        });

        return sendJson(200, result);
      }

      return sendJson(404, { error: "not_found" });
    } catch (err) {
      const code = err && err.message === "invalid_path" ? 400 : 500;
      return sendJson(code, { error: err && err.message === "invalid_path" ? "invalid_path" : "internal_error" });
    }
  };
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === path.resolve(fileURLToPath(import.meta.url));
if (isMain) {
  const server = http.createServer(createGuestHandler(process.env.HOURGLASS_WORKSPACE || WORKSPACE_ROOT));
  server.listen(Number(process.env.PORT || GUEST_PORT), "0.0.0.0");
}
