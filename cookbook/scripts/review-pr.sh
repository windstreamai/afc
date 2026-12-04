#!/usr/bin/env bash
# Cross-Provider Adversarial Code Review using `afc`.
#
# Usage:
#   ./cookbook/scripts/review-pr.sh <worktree-dir> [base-ref]
#
# Optional overrides:
#   REVIEW_PROVIDER=openai            # openai | gemini | anthropic
#   REVIEW_MODEL=gpt-6-astra          # e.g. gpt-6-astra, gemini-4-carbon, claude-opus-5-5
#   EFFORT=medium
#   MAX_STEPS=15
#   OUTPUT_DIR=/tmp/afc-reviews
#   AFC_EXEC_CMD="docker exec -i devbox /bin/bash -c"

set -euo pipefail

if [ "$#" -lt 1 ]; then
  echo "usage: $0 <worktree-dir> [base-ref]" >&2
  exit 2
fi

REPO="$1"
BASE_REF="${2:-${BASE_REF:-origin/main}}"

REVIEW_PROVIDER="${REVIEW_PROVIDER:-openai}"
REVIEW_MODEL="${REVIEW_MODEL:-gpt-6-astra}"
EFFORT="${EFFORT:-medium}"
MAX_STEPS="${MAX_STEPS:-15}"
OUTPUT_DIR="${OUTPUT_DIR:-/tmp/afc-reviews}"

mkdir -p "$OUTPUT_DIR"

BEFORE_STATUS="$(git -C "$REPO" status --porcelain)"

ARGS=(
  --provider "$REVIEW_PROVIDER"
  --model "$REVIEW_MODEL"
  --effort "$EFFORT"
  --retries 2
  --max-steps "$MAX_STEPS"
  -C "$REPO"
  --output-dir "$OUTPUT_DIR"
  --yes
)

if [ -n "${AFC_EXEC_CMD:-}" ]; then
  ARGS+=(--exec-cmd "$AFC_EXEC_CMD")
fi

echo "==> Read-only review ($REVIEW_PROVIDER / $REVIEW_MODEL) against $BASE_REF"
afc run "${ARGS[@]}" \
  "Review git diff ${BASE_REF}...HEAD. Do not modify any repository files. Inspect every changed file for bugs, security/redaction leaks, concurrency or error-handling edge cases, and missing tests. You may run read-only checks or ephemeral reproducers outside tracked files. Confirm the working tree is untouched and report scope, actionable findings ranked P0/P1/P2 with file:line references, and an Approve / Request Changes recommendation in finish."

AFTER_STATUS="$(git -C "$REPO" status --porcelain)"
if [ "$BEFORE_STATUS" != "$AFTER_STATUS" ]; then
  echo "WARNING: working tree status changed during read-only review!" >&2
  git -C "$REPO" status --short >&2
  exit 1
fi
