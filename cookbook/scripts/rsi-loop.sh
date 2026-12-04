#!/usr/bin/env bash
# Recursive Self-Improvement (RSI) loop using `afc`:
#   1. Creates an isolated git worktree on a new feature branch
#   2. Runs a Builder `afc` session to implement & verify the scoped task file
#   3. Runs a read-only Cross-Provider Review `afc` session on the resulting diff
#
# Usage:
#   ./cookbook/scripts/rsi-loop.sh <repo-dir> <branch-name> <task-file>
#
# Optional overrides:
#   BASE_REF=origin/main
#   BUILDER_PROVIDER=openai
#   BUILDER_MODEL=gpt-6-astra
#   REVIEW_PROVIDER=gemini
#   REVIEW_MODEL=gemini-4-carbon
#   EFFORT=medium
#   MAX_STEPS=25
#   OUTPUT_DIR=/tmp/afc-rsi
#   AFC_EXEC_CMD="docker exec -i devbox /bin/bash -c"

set -euo pipefail

if [ "$#" -lt 3 ]; then
  echo "usage: $0 <repo-dir> <branch-name> <task-file>" >&2
  exit 2
fi

REPO="$1"
BRANCH="$2"
TASK_FILE="$3"

if [ ! -f "$TASK_FILE" ]; then
  echo "error: task file not found: $TASK_FILE" >&2
  exit 2
fi

BASE_REF="${BASE_REF:-origin/main}"
BUILDER_PROVIDER="${BUILDER_PROVIDER:-openai}"
BUILDER_MODEL="${BUILDER_MODEL:-gpt-6-astra}"
REVIEW_PROVIDER="${REVIEW_PROVIDER:-gemini}"
REVIEW_MODEL="${REVIEW_MODEL:-gemini-4-carbon}"
EFFORT="${EFFORT:-medium}"
MAX_STEPS="${MAX_STEPS:-25}"
OUTPUT_DIR="${OUTPUT_DIR:-/tmp/afc-rsi}"

if [ "$BUILDER_PROVIDER" = "$REVIEW_PROVIDER" ]; then
  echo "warning: BUILDER_PROVIDER and REVIEW_PROVIDER are both '$BUILDER_PROVIDER' (prefer different providers for independent review)" >&2
fi

SAFE_BRANCH="$(printf '%s' "$BRANCH" | tr '/ ' '__')"
WORKTREE_DIR="${WORKTREE_DIR:-$(dirname "$REPO")/wt-${SAFE_BRANCH}}"
TASK_PROMPT="$(cat "$TASK_FILE")"

mkdir -p "$OUTPUT_DIR"

echo "==> [1/3] Preparing isolated worktree at $WORKTREE_DIR ($BRANCH from $BASE_REF)"
git -C "$REPO" worktree add -b "$BRANCH" "$WORKTREE_DIR" "$BASE_REF"

COMMON_ARGS=(
  --effort "$EFFORT"
  --retries 2
  -C "$WORKTREE_DIR"
  --output-dir "$OUTPUT_DIR"
  --yes
)

if [ -n "${AFC_EXEC_CMD:-}" ]; then
  COMMON_ARGS+=(--exec-cmd "$AFC_EXEC_CMD")
fi

echo ""
echo "==> [2/3] Builder pass ($BUILDER_PROVIDER / $BUILDER_MODEL)"
afc run \
  --provider "$BUILDER_PROVIDER" --model "$BUILDER_MODEL" \
  --max-steps "$MAX_STEPS" \
  "${COMMON_ARGS[@]}" -q \
  "$TASK_PROMPT"

echo ""
echo "==> [3/3] Cross-provider read-only review ($REVIEW_PROVIDER / $REVIEW_MODEL)"
afc run \
  --provider "$REVIEW_PROVIDER" --model "$REVIEW_MODEL" \
  --max-steps 15 \
  "${COMMON_ARGS[@]}" \
  "Review git diff ${BASE_REF} against the current working tree in this worktree. Do not modify any files. Check for correctness, security/redaction leaks, edge cases, and missing tests. Report P0/P1/P2 findings with file:line references and an Approve / Request Changes verdict in finish."

echo ""
echo "Done. Inspect worktree: $WORKTREE_DIR"
echo "Run receipts saved in:  $OUTPUT_DIR"
