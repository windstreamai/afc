import test from "node:test";
import assert from "node:assert/strict";
import { runAutonomousCodingPipeline, InlineWorkflowStepRunner } from "../src/workflow.ts";
import { defaultDeploymentCharter } from "../src/charter.ts";
import { ScriptedModelCompleter } from "../src/providers.ts";
import { sha256Hex } from "../src/auth.ts";

const anchor = "a".repeat(40);
const secret = "synthetic-active-secret-value";

async function run(options: { diff?: string; metadata?: Record<string, string>; configured?: boolean; github?: boolean; payload?: string; missingSnapshot?: boolean }) {
  const objects = new Map<string, string>();
  const blobs = new Map<string, Uint8Array>();
  const requests: string[] = [];
  let manifest: any;
  let settle: any;
  let tornDown = false;
  const job: any = { job_id: "job", epoch: 1, state: "running", max_total_tokens: 100000,
    total_usage: { input_tokens: 0, output_tokens: 0 }, stage_receipts: [], turn_count: 0,
    sandbox_id: "sandbox", sandbox_provider: "fake", resources_stopped: true };
  const ledger = { idFromName: (name: string) => name, get: () => ({ fetch: async (url: string, init?: RequestInit) => {
    const path = new URL(url).pathname;
    const body = init?.body ? JSON.parse(String(init.body)) : {};
    if (path === "/get" && options.missingSnapshot && tornDown) return new Response("", { status: 404 });
    if (path === "/record-stage") job.stage_receipts.push(body.stage_receipt);
    if (path === "/transition") Object.assign(job, body);
    if (path === "/settle") { settle = body; Object.assign(job, body); }
    return Response.json({ job, budget_exceeded: false });
  } }) };
  const env: any = { JOB_LEDGER: ledger, OPENAI_API_KEY: secret,
    ...(options.configured ? { TRAIL_STORE_URL: "https://trail.example", TRAIL_STORE_TOKEN: "trail-token" } : {}),
    ARTIFACTS: { put: async (key: string, value: string) => objects.set(key, value), get: async (key: string) => {
      const value = objects.get(key); return value === undefined ? null : { text: async () => value };
    } } };
  const diff = options.diff ?? "+change\n";
  const sandbox: any = { sandboxId: "sandbox", providerLabel: "fake", stageBaseline: async () => ({ baselineTreeSha256: "baseline" }),
    stageBaselineFromTarball: async () => ({ baselineTreeSha256: "baseline" }), snapshotWorkspaceDigest: async () => "baseline",
    restoreLastCheckpoint: async () => {}, checkpointCommit: async () => {},
    captureDiffFromBaseline: async () => ({ diff, diff_sha256: await sha256Hex(diff), changed_files: ["file.txt"] }),
    collectChangedFilePayloads: async () => [{ path: "file.txt", deleted: false, mode: "100644", content_base64: btoa(options.payload ?? "safe") }],
    teardownWithProof: async () => { tornDown = true; return { destroyed: true, verified_stopped: true, teardown_ms: 0 }; },
    exec: async () => ({ exit_code: 0, output: "", timed_out: false, duration_ms: 0 }) };
  const completer = new ScriptedModelCompleter(async (input: any) => ({ model: input.model, provider: input.provider, stop_reason: "completed",
    items: [{ type: "tool_call", call_id: "done", tool: { name: "finish", arguments: { summary: input.metadata.stage === "reviewer" ? "VERDICT: APPROVE" : "Done", verification: "Tests passed" } } }],
    usage: { input_tokens: 1, output_tokens: 1, total_tokens: 2 } }));
  const fetchImpl: typeof fetch = async (url, init) => {
    const key = String(url); requests.push(key);
    if (key.includes("tarball")) return new Response("archive");
    if (key.includes("/blobs/")) { blobs.set(key, new Uint8Array(init!.body as ArrayBuffer)); return Response.json({}); }
    if (key.includes("/api/v1/store/runs/")) { manifest = JSON.parse(String(init!.body)); return Response.json({}); }
    throw new Error(`unexpected network request ${key}`);
  };
  const stages = { scout: { provider: "openai", model: "fixture-scout" }, builder: { provider: "openai", model: "fixture-builder" }, reviewer: { provider: "anthropic", model: "fixture-reviewer" } };
  await runAutonomousCodingPipeline({ job_id: "job", epoch: 1, authority: { tenant_id: "tenant", actor_id: "actor" }, task: "test", files: [],
    ...(options.github ? { github_intake: { repo: "owner/repo", base_sha: anchor, push_branch: true } } : {}),
    charter: defaultDeploymentCharter(), stages, max_review_rounds: 1, metadata: options.metadata } as any, env, new InlineWorkflowStepRunner(), { createSandbox: () => sandbox, completer, fetchImpl });
  return { settle, objects, blobs, manifest, requests };
}

test("required Trail fails when configuration is missing", async () => {
  const result = await run({ github: true, metadata: { require_trail_evidence: "true" } });
  assert.equal(result.settle.outcome, "failed");
  assert.equal(result.settle.error_code, "trail_evidence_unavailable");
  assert.equal(result.requests.filter((url) => !url.includes("tarball")).length, 0);
});

test("required Trail fails when identity is missing", async () => {
  const result = await run({ configured: true, metadata: { require_trail_evidence: "true" } });
  assert.equal(result.settle.outcome, "failed");
  assert.equal(result.settle.error_code, "trail_evidence_unavailable");
  assert.equal(result.requests.length, 0);
});

test("required Trail fails if publication returns no receipt", async () => {
  const result = await run({ configured: true, missingSnapshot: true, metadata: { require_trail_evidence: "true", trail_repository: "owner/repo", trail_head_sha: anchor } });
  assert.equal(result.settle.outcome, "failed");
  assert.equal(result.settle.error_code, "trail_evidence_unavailable");
});

test("workflow reloads a large redacted R2 diff and emits its exact digest", async () => {
  const diff = `+${secret}\n+${"x".repeat(260000)}`;
  const result = await run({ diff, configured: true, metadata: { require_trail_evidence: "true", trail_repository: "owner/repo", trail_head_sha: anchor } });
  assert.equal(result.settle.outcome, "completed", JSON.stringify(result.settle));
  const retained = result.objects.get("jobs/job/candidate.diff")!;
  assert.ok(!retained.includes(secret));
  assert.equal(result.settle.candidate_diff, "");
  const state = result.manifest.states.find((s: any) => s.label === "candidate-diff");
  assert.equal(state.sha256, await sha256Hex(retained));
  assert.equal(result.settle.candidate_diff_sha256, state.sha256);
  const bytes = [...result.blobs.entries()].find(([key]) => key.includes(state.sha256))![1];
  assert.equal(new TextDecoder().decode(bytes), retained);
});

test("secret-bearing file is rejected before any GitHub delivery", async () => {
  const result = await run({ github: true, payload: `data ${secret}`, metadata: {} });
  assert.equal(result.settle.outcome, "failed", JSON.stringify(result.settle));
  assert.equal(result.settle.error_code, "candidate_contains_secret");
  assert.equal(result.requests.filter((url) => !url.includes("tarball")).length, 0);
});
