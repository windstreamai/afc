#!/usr/bin/env bash
# The Builder & The Polisher: build a complete v1 from zero, then hand off to
# Gemini Neon for a dedicated performance, UI, and copy polish pass using `afc`.
#
# Usage:
#   ./cookbook/scripts/builder-and-polisher.sh <worktree-dir> "<feature-spec>"
#
# Optional overrides:
#   BUILDER_PROVIDER=openai           # or anthropic
#   BUILDER_MODEL=gpt-6-astra         # or claude-sonnet-5-5 / claude-opus-5-5
#   POLISHER_MODEL=gemini-4-neon
#   CHECKER_MODEL=gpt-6.1-sol         # set CHECKER_MODEL="" to skip stage 3
#   EFFORT=medium
#   OUTPUT_DIR=/tmp/afc-builder-polisher
#   AFC_EXEC_CMD="docker exec -i devbox /bin/bash -c"

set -euo pipefail

if [ "$#" -lt 2 ]; then
  echo "usage: $0 <worktree-dir> \"<feature-spec>\"" >&2
  exit 2
fi

REPO="$1"
SPEC="$2"

BUILDER_PROVIDER="${BUILDER_PROVIDER:-openai}"
BUILDER_MODEL="${BUILDER_MODEL:-gpt-6-astra}"
POLISHER_MODEL="${POLISHER_MODEL:-gemini-4-neon}"
CHECKER_MODEL="${CHECKER_MODEL:-gpt-6.1-sol}"
EFFORT="${EFFORT:-medium}"
OUTPUT_DIR="${OUTPUT_DIR:-/tmp/afc-builder-polisher}"

mkdir -p "$OUTPUT_DIR"

COMMON_ARGS=(
  --effort "$EFFORT"
  --retries 2
  -C "$REPO"
  --output-dir "$OUTPUT_DIR"
  --yes
)

if [ -n "${AFC_EXEC_CMD:-}" ]; then
  COMMON_ARGS+=(--exec-cmd "$AFC_EXEC_CMD")
fi

echo "==> [1/3] Builder v1 ($BUILDER_PROVIDER / $BUILDER_MODEL)"
afc run \
  --provider "$BUILDER_PROVIDER" --model "$BUILDER_MODEL" \
  "${COMMON_ARGS[@]}" -q \
  "Build v1 end to end: $SPEC. Do not leave placeholder stubs or half-wired flows. Add automated tests covering core paths, run the full build and test suite, and report exact verification output in finish."

if git -C "$REPO" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  if [ -n "$(git -C "$REPO" status --porcelain)" ]; then
    git -C "$REPO" add -A
    git -C "$REPO" commit -m "wip: builder v1 checkpoint before polish pass" >/dev/null
    echo "    (saved local v1 git checkpoint for clean polish diff)"
  fi
fi

echo ""
echo "==> [2/3] Polisher pass (gemini / $POLISHER_MODEL)"
afc run \
  --provider gemini --model "$POLISHER_MODEL" \
  "${COMMON_ARGS[@]}" -q \
  "Inspect the existing working implementation in this repo and run a focused polish pass: (1) find and eliminate slow paths, redundant renders, or inefficient queries, (2) tighten UI hierarchy, spacing, states, and awkward copy/labels, (3) clean up rough edge cases without removing features. Run the full build and test suite after your edits and report concrete before/after improvements and exact verification output in finish."

if [ -n "$CHECKER_MODEL" ]; then
  echo ""
  echo "==> [3/3] Read-only regression check (openai / $CHECKER_MODEL)"
  afc run \
    --provider openai --model "$CHECKER_MODEL" \
    "${COMMON_ARGS[@]}" \
    "Inspect git diff from the polish pass. Do not edit any files. Confirm no functionality was dropped, check for regressions, verify tests pass, and report an Approve / Request Changes verdict in finish."
fi
