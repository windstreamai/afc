import { GatewayProtocolError } from "./protocol.ts";
import type {
  GitHubDeliveryReceipt,
  GitHubJobSource,
  OrchestratorEnv,
  ResolvedGitHubIntake,
} from "./types.ts";

export interface ChangedWorkspaceFilePayload {
  path: string;
  deleted: boolean;
  mode: "100644" | "100755";
  content_base64?: string;
}

export function parseOwnerRepo(repo: string): { owner: string; name: string } {
  if (typeof repo !== "string") {
    throw new GatewayProtocolError(400, "invalid_github_repo", "github.repo must be 'owner/repo'");
  }
  const trimmed = repo.trim();
  const match = /^([A-Za-z0-9_.-]{1,100})\/([A-Za-z0-9_.-]{1,100})$/.exec(trimmed);
  if (!match || !match[1] || !match[2] || match[1] === "." || match[2] === "..") {
    throw new GatewayProtocolError(400, "invalid_github_repo", `invalid GitHub repository '${repo}'`);
  }
  return { owner: match[1], name: match[2] };
}

export function validateBranchRefName(branch: string, fieldName: string): string {
  if (typeof branch !== "string" || branch.trim().length === 0 || branch.length > 200) {
    throw new GatewayProtocolError(400, "invalid_github_branch", `${fieldName} must be a non-empty branch name`);
  }
  const trimmed = branch.trim().replace(/^refs\/heads\//, "");
  if (
    trimmed.startsWith("/") ||
    trimmed.endsWith("/") ||
    trimmed.includes("..") ||
    trimmed.includes("//") ||
    !/^[A-Za-z0-9._/-]+$/.test(trimmed)
  ) {
    throw new GatewayProtocolError(400, "invalid_github_branch", `invalid branch name '${branch}'`);
  }
  return trimmed;
}

/**
 * Generates a deterministic, word-boundary-clean work branch slug (never slicing words mid-token).
 */
export function buildCleanWorkBranch(
  issueNumber: number | null,
  titleOrTask: string,
  jobId: string,
): string {
  const words = titleOrTask
    .toLowerCase()
    .replace(/^(?:feat|fix|chore|refactor|docs|test)\s*(?:\([^)]*\))?\s*:\s*/i, "")
    .replace(/[^a-z0-9]+/g, " ")
    .trim()
    .split(/\s+/)
    .filter((w) => w.length > 0 && !/^\d{4,}$/.test(w));

  const chosen: string[] = [];
  let len = 0;
  for (const word of words) {
    const nextLen = len === 0 ? word.length : len + 1 + word.length;
    if (nextLen > 38 && chosen.length > 0) {
      break;
    }
    chosen.push(word);
    len = nextLen;
  }

  const slug = chosen.length > 0 ? chosen.join("-") : "candidate";
  const suffix = jobId.replace(/^job_/, "").slice(0, 6);
  const prefix = issueNumber ? `fix/${issueNumber}-${slug}` : `fix/${slug}`;
  return `${prefix}-${suffix}`;
}

function githubApiBase(env: OrchestratorEnv): string {
  return (env.GITHUB_API_BASE_URL?.trim() || "https://api.github.com").replace(/\/+$/, "");
}

function optionalGitHubToken(env: OrchestratorEnv): string | null {
  const token = env.GITHUB_TOKEN?.trim();
  return token && token.length > 0 ? token : null;
}

function requireGitHubToken(env: OrchestratorEnv): string {
  const token = optionalGitHubToken(env);
  if (!token) {
    throw new GatewayProtocolError(
      503,
      "missing_github_credential",
      "GITHUB_TOKEN is not configured on the orchestrator Worker",
    );
  }
  return token;
}

function bindFetch(fetchImpl?: typeof fetch): typeof fetch {
  return fetchImpl
    ? ((input, init) => fetchImpl(input, init))
    : ((input, init) => globalThis.fetch(input, init));
}

async function ghJson<T = Record<string, unknown>>(
  doFetch: typeof fetch,
  url: string,
  token: string | null,
  init: RequestInit = {},
): Promise<{ status: number; data: T }> {
  const res = await doFetch(url, {
    ...init,
    headers: {
      ...(token ? { authorization: `Bearer ${token}` } : {}),
      accept: "application/vnd.github+json",
      "x-github-api-version": "2022-11-28",
      "user-agent": "afc-hourglass-orchestrator/0.1",
      ...(init.body ? { "content-type": "application/json" } : {}),
      ...(init.headers as Record<string, string> | undefined),
    },
  });

  let parsed: unknown = {};
  const text = await res.text();
  if (text.trim().length > 0) {
    try {
      parsed = JSON.parse(text);
    } catch {
      parsed = { message: text.slice(0, 240) };
    }
  }

  if (!res.ok) {
    const msg =
      parsed && typeof parsed === "object" && "message" in parsed
        ? String((parsed as { message?: unknown }).message)
        : `HTTP ${res.status}`;
    throw new GatewayProtocolError(
      res.status >= 500 ? 502 : res.status === 404 ? 404 : 422,
      "github_api_error",
      `GitHub API (${res.status}): ${msg.slice(0, 240)}`,
      res.status === 429 || res.status >= 500,
    );
  }

  return { status: res.status, data: parsed as T };
}

/**
 * Resolves the authoritative `base_sha` for `source.base_branch` and optional GitHub Issue
 * metadata (`title`, `body`, `html_url`) strictly inside the Worker (never inside the sandbox).
 */
export async function resolveGitHubIntake(
  source: GitHubJobSource,
  jobId: string,
  explicitTask: string | undefined,
  env: OrchestratorEnv,
  fetchImpl?: typeof fetch,
): Promise<{ intake: ResolvedGitHubIntake; composedTask: string }> {
  const pushBranch = source.push_branch !== false;
  const token = pushBranch ? requireGitHubToken(env) : optionalGitHubToken(env);
  const doFetch = bindFetch(fetchImpl);
  const { owner, name } = parseOwnerRepo(source.repo);
  const baseBranch = validateBranchRefName(source.base_branch, "github.base_branch");
  const apiBase = githubApiBase(env);

  // Encode branch path segments while keeping `/` encoded for `/branches/{branch}` endpoint.
  const branchRes = await ghJson<{ commit?: { sha?: string } }>(
    doFetch,
    `${apiBase}/repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/branches/${encodeURIComponent(baseBranch)}`,
    token,
  );
  const baseSha = branchRes.data.commit?.sha?.trim();
  if (!baseSha || !/^[0-9a-f]{40}$/i.test(baseSha)) {
    throw new GatewayProtocolError(502, "github_api_error", `could not resolve commit SHA for '${baseBranch}'`);
  }

  let issueNumber: number | null = null;
  let issueTitle: string | null = null;
  let issueBody = "";
  let issueUrl: string | null = null;

  if (source.issue_number !== undefined) {
    if (!Number.isInteger(source.issue_number) || source.issue_number < 1) {
      throw new GatewayProtocolError(400, "invalid_protocol", "github.issue_number must be a positive integer");
    }
    issueNumber = source.issue_number;
    const issueRes = await ghJson<{
      number?: number;
      title?: string;
      body?: string | null;
      html_url?: string;
      pull_request?: unknown;
    }>(
      doFetch,
      `${apiBase}/repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/issues/${issueNumber}`,
      token,
    );
    issueTitle = (issueRes.data.title ?? "").trim() || `Issue #${issueNumber}`;
    issueBody = (issueRes.data.body ?? "").trim();
    issueUrl = issueRes.data.html_url ?? null;
  }

  const extraTask = explicitTask?.trim() ?? "";
  if (!issueTitle && extraTask.length === 0) {
    throw new GatewayProtocolError(
      400,
      "invalid_protocol",
      "either `task` or `github.issue_number` must be provided",
    );
  }

  const composedSections: string[] = [];
  if (issueNumber && issueTitle) {
    composedSections.push(`Repository: ${owner}/${name} (base: ${baseBranch} @ ${baseSha})`);
    composedSections.push(`Issue #${issueNumber}: ${issueTitle}`);
    if (issueBody) {
      composedSections.push(issueBody);
    }
  }
  if (extraTask) {
    composedSections.push(issueTitle ? `Additional instructions:\n${extraTask}` : extraTask);
  }
  const composedTask = composedSections.join("\n\n");

  const workBranch = source.work_branch
    ? validateBranchRefName(source.work_branch, "github.work_branch")
    : buildCleanWorkBranch(issueNumber, issueTitle ?? extraTask, jobId);

  if (workBranch === baseBranch) {
    throw new GatewayProtocolError(
      400,
      "invalid_github_branch",
      "github.work_branch must differ from github.base_branch",
    );
  }

  return {
    intake: {
      repo: `${owner}/${name}`,
      issue_number: issueNumber,
      issue_title: issueTitle,
      issue_url: issueUrl,
      base_branch: baseBranch,
      base_sha: baseSha,
      work_branch: workBranch,
      push_branch: pushBranch,
      open_pull_request: pushBranch && source.open_pull_request !== false,
      draft_pull_request: source.draft_pull_request === true,
      pr_title: source.pr_title?.trim() || null,
    },
    composedTask,
  };
}

/**
 * Fetches a streaming `.tar.gz` repository snapshot at `baseSha` without buffering in Worker memory.
 */
export async function fetchGitHubTarballStream(
  repo: string,
  baseSha: string,
  env: OrchestratorEnv,
  fetchImpl?: typeof fetch,
): Promise<ReadableStream<Uint8Array>> {
  const token = optionalGitHubToken(env);
  const doFetch = bindFetch(fetchImpl);
  const { owner, name } = parseOwnerRepo(repo);
  const apiBase = githubApiBase(env);

  const res = await doFetch(
    `${apiBase}/repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/tarball/${encodeURIComponent(baseSha)}`,
    {
      method: "GET",
      redirect: "follow",
      headers: {
        ...(token ? { authorization: `Bearer ${token}` } : {}),
        accept: "application/vnd.github+json",
        "x-github-api-version": "2022-11-28",
        "user-agent": "afc-hourglass-orchestrator/0.1",
      },
    },
  );

  if (res.status !== 200 || !res.body) {
    throw new GatewayProtocolError(
      res.status >= 500 ? 502 : 422,
      "github_tarball_failed",
      `failed to stream repository tarball for ${owner}/${name}@${baseSha.slice(0, 10)} (HTTP ${res.status})`,
      res.status === 429 || res.status >= 500,
    );
  }

  return res.body;
}

export interface PublishGitHubDeliveryInput {
  intake: ResolvedGitHubIntake;
  changedFiles: readonly ChangedWorkspaceFilePayload[];
  builderSummary: string;
  verificationSummary: string;
  env: OrchestratorEnv;
  fetchImpl?: typeof fetch;
}

/**
 * Commits verified changed files directly onto `intake.work_branch` via GitHub's Git Data API
 * and opens (or reuses) a Pull Request targeting `intake.base_branch`.
 *
 * Security & hygiene guarantees:
 * - Runs strictly in the Worker after container teardown (`GITHUB_TOKEN` never enters sandbox).
 * - Produces clean human-style commit messages and PR descriptions with zero AI attribution.
 */
export async function publishGitHubDelivery(
  input: PublishGitHubDeliveryInput,
): Promise<GitHubDeliveryReceipt> {
  const token = requireGitHubToken(input.env);
  const doFetch = bindFetch(input.fetchImpl);
  const { owner, name } = parseOwnerRepo(input.intake.repo);
  const apiBase = githubApiBase(input.env);
  const repoPrefix = `${apiBase}/repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}`;

  if (input.changedFiles.length === 0) {
    return {
      repo: input.intake.repo,
      issue_number: input.intake.issue_number,
      base_branch: input.intake.base_branch,
      base_sha: input.intake.base_sha,
      work_branch: input.intake.work_branch,
      commit_sha: null,
      pull_request_number: null,
      pull_request_url: null,
    };
  }

  // 1. Read base commit's root tree SHA
  const baseCommitRes = await ghJson<{ tree?: { sha?: string } }>(
    doFetch,
    `${repoPrefix}/git/commits/${encodeURIComponent(input.intake.base_sha)}`,
    token,
  );
  const baseTreeSha = baseCommitRes.data.tree?.sha;
  if (!baseTreeSha) {
    throw new GatewayProtocolError(502, "github_api_error", "base commit missing tree SHA");
  }

  // 2. Upload blobs for added/modified files
  const treeEntries: Array<{
    path: string;
    mode: "100644" | "100755";
    type: "blob";
    sha: string | null;
  }> = [];

  for (const file of input.changedFiles) {
    if (file.deleted) {
      treeEntries.push({
        path: file.path,
        mode: file.mode,
        type: "blob",
        sha: null,
      });
      continue;
    }
    const blobRes = await ghJson<{ sha?: string }>(doFetch, `${repoPrefix}/git/blobs`, token, {
      method: "POST",
      body: JSON.stringify({
        content: file.content_base64 ?? "",
        encoding: "base64",
      }),
    });
    if (!blobRes.data.sha) {
      throw new GatewayProtocolError(502, "github_api_error", `failed to create git blob for '${file.path}'`);
    }
    treeEntries.push({
      path: file.path,
      mode: file.mode,
      type: "blob",
      sha: blobRes.data.sha,
    });
  }

  // 3. Create new Git tree
  const newTreeRes = await ghJson<{ sha?: string }>(doFetch, `${repoPrefix}/git/trees`, token, {
    method: "POST",
    body: JSON.stringify({
      base_tree: baseTreeSha,
      tree: treeEntries,
    }),
  });
  if (!newTreeRes.data.sha) {
    throw new GatewayProtocolError(502, "github_api_error", "failed to create git tree");
  }

  // 4. Create clean commit (zero AI attribution)
  const headline =
    input.intake.pr_title ||
    input.intake.issue_title ||
    input.builderSummary.split("\n")[0]?.trim().slice(0, 72) ||
    "Apply verified changes";

  const commitBodyLines = [input.builderSummary.trim()];
  if (input.intake.issue_number) {
    commitBodyLines.push(`\nCloses #${input.intake.issue_number}`);
  }
  const commitMessage = `${headline}\n\n${commitBodyLines.join("\n")}`.trim();

  const newCommitRes = await ghJson<{ sha?: string }>(doFetch, `${repoPrefix}/git/commits`, token, {
    method: "POST",
    body: JSON.stringify({
      message: commitMessage,
      tree: newTreeRes.data.sha,
      parents: [input.intake.base_sha],
    }),
  });
  const commitSha = newCommitRes.data.sha ?? null;
  if (!commitSha) {
    throw new GatewayProtocolError(502, "github_api_error", "failed to create git commit");
  }

  // 5. Create or update refs/heads/<work_branch>
  const encodedBranchPath = input.intake.work_branch.split("/").map(encodeURIComponent).join("/");
  const refCheck = await doFetch(`${repoPrefix}/git/ref/heads/${encodedBranchPath}`, {
    method: "GET",
    headers: {
      authorization: `Bearer ${token}`,
      accept: "application/vnd.github+json",
      "x-github-api-version": "2022-11-28",
      "user-agent": "afc-hourglass-orchestrator/0.1",
    },
  });

  if (refCheck.status === 404) {
    await ghJson(doFetch, `${repoPrefix}/git/refs`, token, {
      method: "POST",
      body: JSON.stringify({
        ref: `refs/heads/${input.intake.work_branch}`,
        sha: commitSha,
      }),
    });
  } else {
    await ghJson(doFetch, `${repoPrefix}/git/refs/heads/${encodedBranchPath}`, token, {
      method: "PATCH",
      body: JSON.stringify({
        sha: commitSha,
        force: true,
      }),
    });
  }

  // 6. Optionally open (or reuse) Pull Request targeting base_branch
  let prNumber: number | null = null;
  let prUrl: string | null = null;

  if (input.intake.open_pull_request) {
    const existingPrs = await ghJson<Array<{ number: number; html_url: string }>>(
      doFetch,
      `${repoPrefix}/pulls?state=open&head=${encodeURIComponent(`${owner}:${input.intake.work_branch}`)}&base=${encodeURIComponent(input.intake.base_branch)}`,
      token,
    );

    if (Array.isArray(existingPrs.data) && existingPrs.data.length > 0) {
      prNumber = existingPrs.data[0]!.number;
      prUrl = existingPrs.data[0]!.html_url;
    } else {
      const prBodySections: string[] = [];
      if (input.intake.issue_number) {
        prBodySections.push(`Closes #${input.intake.issue_number}`);
      }
      prBodySections.push(`## Summary\n\n${input.builderSummary.trim()}`);
      prBodySections.push(
        `## Changed Files\n\n${input.changedFiles.map((f) => `- \`${f.path}\`${f.deleted ? " *(deleted)*" : ""}`).join("\n")}`,
      );
      prBodySections.push(`## Verification\n\n${input.verificationSummary.trim()}`);

      const createdPr = await ghJson<{ number?: number; html_url?: string }>(
        doFetch,
        `${repoPrefix}/pulls`,
        token,
        {
          method: "POST",
          body: JSON.stringify({
            title: headline,
            head: input.intake.work_branch,
            base: input.intake.base_branch,
            body: prBodySections.join("\n\n"),
            draft: input.intake.draft_pull_request,
          }),
        },
      );
      prNumber = createdPr.data.number ?? null;
      prUrl = createdPr.data.html_url ?? null;
    }
  }

  return {
    repo: input.intake.repo,
    issue_number: input.intake.issue_number,
    base_branch: input.intake.base_branch,
    base_sha: input.intake.base_sha,
    work_branch: input.intake.work_branch,
    commit_sha: commitSha,
    pull_request_number: prNumber,
    pull_request_url: prUrl,
  };
}
