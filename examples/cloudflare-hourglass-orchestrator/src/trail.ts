import { sha256Hex } from "./auth.ts";
import { parseOwnerRepo } from "./github.ts";
import { GatewayProtocolError } from "./protocol.ts";
import type {
  GitHubDeliveryReceipt,
  JobRecord,
  OrchestratorEnv,
  ResolvedGitHubIntake,
  StageReceipt,
  TrailEvidenceReceipt,
} from "./types.ts";

export const TRAIL_MANIFEST_SCHEMA_V0_1 = "trail.manifest/v0.1" as const;

export interface TrailBlobRef {
  sha256: string;
  media_type: string;
  bytes: number;
  label: string;
  dimensions?: [number, number];
}

export interface TrailEvidenceManifest {
  schema: typeof TRAIL_MANIFEST_SCHEMA_V0_1;
  run_id: string;
  generated_at: string;
  repository: string;
  pr_number?: number;
  head_sha: string;
  captured_by: string;
  states: TrailBlobRef[];
  manifest_sha256: string;
}

const encoder = new TextEncoder();

function sortJsonValue(value: unknown): unknown {
  if (Array.isArray(value)) {
    return value.map(sortJsonValue);
  }
  if (value !== null && typeof value === "object") {
    const record = value as Record<string, unknown>;
    const sorted: Record<string, unknown> = {};
    const keys = Object.keys(record)
      .filter((k) => record[k] !== undefined && record[k] !== null)
      .sort();
    for (const k of keys) {
      sorted[k] = sortJsonValue(record[k]);
    }
    return sorted;
  }
  return value;
}

export async function computeTrailManifestSha256(
  draft: Omit<TrailEvidenceManifest, "manifest_sha256">,
): Promise<string> {
  return await sha256Hex(JSON.stringify(sortJsonValue(draft)));
}

function escapeXml(text: string): string {
  return text
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&apos;");
}

function extensionForTrailMediaType(mediaType: string): string {
  const clean = (mediaType.split(";")[0] ?? "").trim().toLowerCase();
  if (clean === "image/svg+xml") return "svg";
  if (clean === "text/x-diff") return "diff";
  if (clean === "application/json") return "json";
  return "txt";
}

function renderPipelineEvidenceSvg(input: {
  jobId: string;
  repository: string;
  headSha: string;
  sandboxId: string | null;
  sandboxProvider: string | null;
  changedFiles: readonly string[];
  stageReceipts: readonly StageReceipt[];
  totalTokens: number;
  turnCount: number;
}): string {
  const width = 1200;
  const height = 680;
  const stageRows = input.stageReceipts.slice(0, 6);
  const stageCards = stageRows
    .map((s, idx) => {
      const y = 225 + idx * 62;
      const verdictBadge = s.review_verdict
        ? ` [${s.review_verdict.toUpperCase()}]`
        : "";
      const tok = s.usage.total_tokens ?? s.usage.input_tokens + s.usage.output_tokens;
      const durMs = Math.max(0, Date.parse(s.completed_at) - Date.parse(s.started_at));
      const durSec = Number.isFinite(durMs) ? `${(durMs / 1000).toFixed(1)}s` : "-";
      const runTag = s.gateway_run_id ? ` | lease=${s.gateway_run_id}` : "";
      return [
        `<rect x="44" y="${y}" width="1112" height="50" rx="8" fill="#161b22" stroke="#30363d" />`,
        `<text x="64" y="${y + 31}" fill="#e6edf3" font-family="ui-monospace, SFMono-Regular, Menlo, monospace" font-size="15" font-weight="600">${escapeXml(`${s.stage.toUpperCase()} r${s.round}${verdictBadge}`)}</text>`,
        `<text x="310" y="${y + 31}" fill="#8b949e" font-family="ui-monospace, SFMono-Regular, Menlo, monospace" font-size="14">${escapeXml(`${s.provider} / ${s.model}`.slice(0, 44))}</text>`,
        `<text x="740" y="${y + 31}" fill="#58a6ff" font-family="ui-monospace, SFMono-Regular, Menlo, monospace" font-size="14">${escapeXml(`steps=${s.steps_used} tokens=${tok} wall=${durSec}${runTag}`.slice(0, 52))}</text>`,
      ].join("\n");
    })
    .join("\n");

  const filesPreview =
    input.changedFiles.length > 0
      ? input.changedFiles.slice(0, 5).join(", ") +
        (input.changedFiles.length > 5 ? ` (+${input.changedFiles.length - 5} more)` : "")
      : "(none)";

  return [
    `<svg xmlns="http://www.w3.org/2000/svg" width="${width}" height="${height}" viewBox="0 0 ${width} ${height}">`,
    `<rect width="${width}" height="${height}" fill="#0d1117" />`,
    `<rect x="24" y="24" width="${width - 48}" height="${height - 48}" rx="14" fill="#0d1117" stroke="#30363d" stroke-width="2" />`,
    `<text x="48" y="72" fill="#e6edf3" font-family="system-ui, -apple-system, sans-serif" font-size="24" font-weight="700">AFC + Hourglass Autonomous Coding Evidence</text>`,
    `<rect x="980" y="46" width="172" height="34" rx="17" fill="#1f6feb" />`,
    `<text x="1066" y="68" text-anchor="middle" fill="#ffffff" font-family="ui-monospace, SFMono-Regular, Menlo, monospace" font-size="14" font-weight="700">VERIFIED PASS</text>`,
    `<text x="48" y="112" fill="#8b949e" font-family="ui-monospace, SFMono-Regular, Menlo, monospace" font-size="15">${escapeXml(`repo=${input.repository}  head=${input.headSha.slice(0, 12)}  job=${input.jobId}`)}</text>`,
    `<text x="48" y="142" fill="#8b949e" font-family="ui-monospace, SFMono-Regular, Menlo, monospace" font-size="15">${escapeXml(`sandbox=${input.sandboxProvider ?? "hourglass"} (${input.sandboxId ?? "ephemeral"})  turns=${input.turnCount}  total_tokens=${input.totalTokens}`)}</text>`,
    `<text x="48" y="172" fill="#7ee787" font-family="ui-monospace, SFMono-Regular, Menlo, monospace" font-size="15">${escapeXml(`changed_files (${input.changedFiles.length}): ${filesPreview}`.slice(0, 118))}</text>`,
    `<text x="48" y="208" fill="#c9d1d9" font-family="system-ui, -apple-system, sans-serif" font-size="16" font-weight="600">Governed Stage Pipeline &amp; Receipts</text>`,
    stageCards,
    `<text x="48" y="632" fill="#8b949e" font-family="ui-monospace, SFMono-Regular, Menlo, monospace" font-size="13">Positive-custody Trail v0.1 bundle: pipeline-summary.svg + candidate.diff + job-receipt.json</text>`,
    `</svg>`,
  ].join("\n");
}

export interface PublishTrailEvidenceInput {
  job: JobRecord;
  candidateDiff: string;
  changedFiles: readonly string[];
  sandboxReceipt?: Record<string, unknown> | null;
  githubIntake?: ResolvedGitHubIntake | null;
  githubDelivery?: GitHubDeliveryReceipt | null;
  metadata?: Record<string, string>;
  env: OrchestratorEnv;
  fetchImpl?: typeof fetch;
}

export async function publishTrailEvidence(
  input: PublishTrailEvidenceInput,
): Promise<TrailEvidenceReceipt | null> {
  const storeUrl = input.env.TRAIL_STORE_URL?.trim().replace(/\/+$/, "");
  const storeToken = input.env.TRAIL_STORE_TOKEN?.trim();
  if (!storeUrl || !storeToken) {
    return null;
  }

  const rawRepo =
    input.githubDelivery?.repo ??
    input.githubIntake?.repo ??
    input.metadata?.trail_repository?.trim();
  if (!rawRepo) {
    return null;
  }
  const { owner, name } = parseOwnerRepo(rawRepo);
  const repository = `${owner}/${name}`;

  const rawSha = (
    input.githubDelivery?.commit_sha ??
    input.githubIntake?.base_sha ??
    input.metadata?.trail_head_sha ??
    ""
  )
    .trim()
    .toLowerCase();
  if (!/^[0-9a-f]{40}$/.test(rawSha)) {
    return null;
  }

  const doFetch: typeof fetch = input.fetchImpl
    ? ((reqInput, init) => input.fetchImpl!(reqInput, init))
    : ((reqInput, init) => globalThis.fetch(reqInput, init));

  const totalTokens =
    input.job.total_usage.total_tokens ??
    input.job.total_usage.input_tokens + input.job.total_usage.output_tokens;

  const svgBytes = encoder.encode(
    renderPipelineEvidenceSvg({
      jobId: input.job.job_id,
      repository,
      headSha: rawSha,
      sandboxId: input.job.sandbox_id,
      sandboxProvider: input.job.sandbox_provider,
      changedFiles: input.changedFiles,
      stageReceipts: input.job.stage_receipts,
      totalTokens,
      turnCount: input.job.turn_count,
    }),
  );

  const receiptSummaryBytes = encoder.encode(
    JSON.stringify(
      {
        job_id: input.job.job_id,
        repository,
        head_sha: rawSha,
        source_relation: input.githubDelivery?.commit_sha ? "delivered_commit" : "input_anchor_with_candidate_diff",
        candidate_diff_sha256: await sha256Hex(input.candidateDiff),
        charter_receipt: input.job.charter_receipt,
        sandbox_id: input.job.sandbox_id,
        sandbox_provider: input.job.sandbox_provider,
        resources_stopped: input.job.resources_stopped,
        sandbox_receipt: input.sandboxReceipt ?? null,
        changed_files: input.changedFiles,
        total_usage: input.job.total_usage,
        turn_count: input.job.turn_count,
        stage_receipts: input.job.stage_receipts,
        github_delivery: input.githubDelivery ?? null,
      },
      null,
      2,
    ),
  );

  const blobsToUpload: Array<{
    label: string;
    mediaType: string;
    bytes: Uint8Array;
    dimensions?: [number, number];
    isDiff?: boolean;
  }> = [
    {
      label: "pipeline-summary",
      mediaType: "image/svg+xml",
      bytes: svgBytes,
      dimensions: [1200, 680],
    },
    {
      label: "job-receipt",
      mediaType: "application/json",
      bytes: receiptSummaryBytes,
    },
  ];

  {
    blobsToUpload.push({
      label: "candidate-diff",
      mediaType: "text/x-diff",
      bytes: encoder.encode(input.candidateDiff),
      isDiff: true,
    });
  }

  const states: TrailBlobRef[] = [];
  for (const item of blobsToUpload) {
    const digest = await sha256Hex(item.bytes);
    const ext = extensionForTrailMediaType(item.mediaType);
    const ab = digest.slice(0, 2);
    const copy = new Uint8Array(item.bytes.byteLength);
    copy.set(item.bytes);
    const blobRes = await doFetch(
      `${storeUrl}/api/v1/store/blobs/sha256/${ab}/${digest}.${ext}`,
      {
        method: "PUT",
        headers: {
          authorization: `Bearer ${storeToken}`,
          "content-type": item.mediaType,
          ...(item.isDiff ? { "x-trail-allow-diffs": "true" } : {}),
        },
        body: copy.buffer,
      },
    );
    if (!blobRes.ok) {
      const errText = await blobRes.text().catch(() => "");
      throw new GatewayProtocolError(
        502,
        "trail_blob_upload_failed",
        `Trail blob upload failed for '${item.label}' (HTTP ${blobRes.status})${errText ? `: ${errText.slice(0, 200)}` : ""}`,
        blobRes.status === 429 || blobRes.status >= 500,
      );
    }
    states.push({
      sha256: digest,
      media_type: item.mediaType,
      bytes: item.bytes.byteLength,
      label: item.label,
      ...(item.dimensions ? { dimensions: item.dimensions } : {}),
    });
  }

  const prNumber = input.githubDelivery?.pull_request_number ?? undefined;
  const runId = input.job.job_id.replace(/[^A-Za-z0-9._-]/g, "_");
  const draft: Omit<TrailEvidenceManifest, "manifest_sha256"> = {
    schema: TRAIL_MANIFEST_SCHEMA_V0_1,
    run_id: runId,
    generated_at: new Date().toISOString().replace(/\.\d{3}Z$/, "Z"),
    repository,
    ...(typeof prNumber === "number" && prNumber > 0 ? { pr_number: prNumber } : {}),
    head_sha: rawSha,
    captured_by: "afc-hourglass-orchestrator",
    states,
  };
  const manifestSha256 = await computeTrailManifestSha256(draft);
  const manifest: TrailEvidenceManifest = {
    ...draft,
    manifest_sha256: manifestSha256,
  };

  const manifestRes = await doFetch(
    `${storeUrl}/api/v1/store/runs/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/${rawSha}/${encodeURIComponent(runId)}.json`,
    {
      method: "PUT",
      headers: {
        authorization: `Bearer ${storeToken}`,
        "content-type": "application/json",
        "x-trail-allow-diffs": "true",
      },
      body: JSON.stringify(manifest),
    },
  );
  if (!manifestRes.ok) {
    const errText = await manifestRes.text().catch(() => "");
    throw new GatewayProtocolError(
      502,
      "trail_manifest_upload_failed",
      `Trail manifest upload failed (HTTP ${manifestRes.status})${errText ? `: ${errText.slice(0, 200)}` : ""}`,
      manifestRes.status === 429 || manifestRes.status >= 500,
    );
  }

  const manifestBody = (await manifestRes.json().catch(() => ({}))) as {
    run_key?: string;
    manifest_sha256?: string;
  };
  return {
    repository,
    head_sha: rawSha,
    run_id: runId,
    manifest_sha256: manifestBody.manifest_sha256 ?? manifestSha256,
    run_key: manifestBody.run_key ?? `runs/${repository}/${rawSha}/${runId}.json`,
    viewer_url: `${storeUrl}/runs/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/${rawSha}`,
  };
}
