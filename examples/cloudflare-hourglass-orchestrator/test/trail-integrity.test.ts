import test from "node:test";
import assert from "node:assert/strict";
import { publishTrailEvidence } from "../src/trail.ts";
import { sha256Hex } from "../src/auth.ts";

const job = {
  job_id: "job-1", baseline_tree_sha256: "f".repeat(64), sandbox_id: null,
  sandbox_provider: null, stage_receipts: [], total_usage: { input_tokens: 0, output_tokens: 0 },
  turn_count: 0, charter_receipt: null, resources_stopped: true,
} as any;
const env = { TRAIL_STORE_URL: "https://trail.example", TRAIL_STORE_TOKEN: "token" } as any;

test("Trail requires real repository and commit identity, never invents a commit from a tree", async () => {
  const base = { job, candidateDiff: "diff", changedFiles: [], env };
  assert.equal(await publishTrailEvidence({ ...base, env: {} as any }), null);
  assert.equal(await publishTrailEvidence(base), null);
  assert.equal(await publishTrailEvidence({ ...base, metadata: { trail_repository: "owner/repo" } }), null);
});

test("Trail retains exact large diff bytes and declares their relation to the input anchor", async () => {
  const bodies = new Map<string, Uint8Array>();
  let manifest: any;
  const diff = "+" + "x".repeat(260_000);
  const fetchImpl: typeof fetch = async (url, init) => {
    const key = String(url);
    if (key.includes("/blobs/")) bodies.set(key, new Uint8Array(init!.body as ArrayBuffer));
    else manifest = JSON.parse(String(init!.body));
    return new Response("{}", { status: 200, headers: { "content-type": "application/json" } });
  };
  const receipt = await publishTrailEvidence({ job, candidateDiff: diff, changedFiles: ["a"], env,
    metadata: { trail_repository: "owner/repo", trail_head_sha: "a".repeat(40) }, fetchImpl });
  assert.ok(receipt);
  const state = manifest.states.find((s: any) => s.label === "candidate-diff");
  assert.equal(state.sha256, await sha256Hex(diff));
  const diffBody = [...bodies.entries()].find(([key]) => key.includes(state.sha256))![1];
  assert.equal(new TextDecoder().decode(diffBody), diff);
  const summary = manifest.states.find((s: any) => s.label === "job-receipt");
  const data = JSON.parse(new TextDecoder().decode([...bodies.entries()].find(([key]) => key.includes(summary.sha256))![1]));
  assert.equal(data.source_relation, "input_anchor_with_candidate_diff");
  assert.equal(data.candidate_diff_sha256, state.sha256);
});
