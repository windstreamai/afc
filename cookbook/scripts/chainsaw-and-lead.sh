#!/usr/bin/env bash
# The Chainsaw & The Lead: 3-model code simplification pipeline using `afc`.
#
# Usage:
#   ./cookbook/scripts/chainsaw-and-lead.sh <worktree-dir> <target-path>
#
# Optional overrides:
#   CHAINSAW_MODEL=gemini-4-neon
#   LEAD_MODEL=claude-fable-5-2       # or claude-opus-5-5
#   BUILDER_MODEL=gpt-6-astra
#   EFFORT=medium
#   OUTPUT_DIR=/tmp/afc-chainsaw
#   AFC_EXEC_CMD="docker exec -i devbox /bin/bash -c"

set -euo pipefail

if [ "$#" -lt 2 ]; then
  echo "usage: $0 <worktree-dir> <target-path>" >&2
  exit 2
fi

REPO="$1"
TARGET="$2"

CHAINSAW_MODEL="${CHAINSAW_MODEL:-gemini-4-neon}"
LEAD_MODEL="${LEAD_MODEL:-claude-fable-5-2}"
BUILDER_MODEL="${BUILDER_MODEL:-gpt-6-astra}"
EFFORT="${EFFORT:-medium}"
OUTPUT_DIR="${OUTPUT_DIR:-/tmp/afc-chainsaw}"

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

echo "==> [1/4] Chainsaw plan ($CHAINSAW_MODEL)"
afc run \
  --provider gemini --model "$CHAINSAW_MODEL" \
  "${COMMON_ARGS[@]}" -q \
  "Inspect $TARGET. Do NOT edit source files. Write an aggressive simplification plan to .afc-plan-neon.md that deletes unnecessary indirection, wrapper layers, and boilerplate while preserving external behavior. List exact files to change and tests to verify."

echo ""
echo "==> [2/4] Lead Architect review ($LEAD_MODEL)"
afc run \
  --provider anthropic --model "$LEAD_MODEL" \
  "${COMMON_ARGS[@]}" -q \
  "You are the Lead Architect. Inspect $TARGET alongside the chainsaw simplification plan in .afc-plan-neon.md. Do NOT edit source files. Preserve the bold structural simplification, catch any broken invariants or missed edge cases, refine the architecture, and write the final implementation spec to .afc-plan-lead.md."

echo ""
echo "==> [3/4] Builder implementation ($BUILDER_MODEL)"
afc run \
  --provider openai --model "$BUILDER_MODEL" \
  "${COMMON_ARGS[@]}" -q \
  "Implement the Lead Architect's specification in .afc-plan-lead.md against $TARGET. Keep changes focused on the spec, run the full build, lint, and test suite, and report exact verification output in finish."

echo ""
echo "==> [4/4] Final Lead diff review ($LEAD_MODEL)"
afc run \
  --provider anthropic --model "$LEAD_MODEL" \
  "${COMMON_ARGS[@]}" \
  "As Lead Architect, review git diff against .afc-plan-lead.md. Do not edit any files. Verify invariants, edge cases, and test coverage; report actionable findings (P0/P1/P2) and an Approve / Request Changes verdict in finish."
