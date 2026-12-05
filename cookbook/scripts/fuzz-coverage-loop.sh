#!/usr/bin/env bash
# Fuzzer + Coverage + AI: iterative coverage-guided fuzzing and bug fixing via `afc`.
#
# Usage:
#   ./cookbook/scripts/fuzz-coverage-loop.sh <worktree-dir> "<fuzz-cmd>" "<coverage-cmd>" "<test-cmd>"
#
# Optional overrides:
#   ROUNDS=2
#   FUZZ_PROVIDER=openai              # openai | gemini | anthropic
#   FUZZ_MODEL=gpt-6-astra            # e.g. gpt-6-astra, gemini-4-carbon, claude-opus-5-5
#   EFFORT=medium
#   MAX_STEPS=25
#   MAX_EXEC_TIMEOUT_SECS=600
#   OUTPUT_DIR=/tmp/afc-fuzz
#   AFC_EXEC_CMD="docker exec -i fuzzbox /bin/bash -c"

set -euo pipefail

if [ "$#" -lt 4 ]; then
  echo "usage: $0 <worktree-dir> \"<fuzz-cmd>\" \"<coverage-cmd>\" \"<test-cmd>\"" >&2
  exit 2
fi

REPO="$1"
FUZZ_CMD="$2"
COVERAGE_CMD="$3"
TEST_CMD="$4"

ROUNDS="${ROUNDS:-2}"
FUZZ_PROVIDER="${FUZZ_PROVIDER:-openai}"
FUZZ_MODEL="${FUZZ_MODEL:-gpt-6-astra}"
EFFORT="${EFFORT:-medium}"
MAX_STEPS="${MAX_STEPS:-25}"
MAX_EXEC_TIMEOUT_SECS="${MAX_EXEC_TIMEOUT_SECS:-600}"
OUTPUT_DIR="${OUTPUT_DIR:-/tmp/afc-fuzz}"

mkdir -p "$OUTPUT_DIR"

COMMON_ARGS=(
  --provider "$FUZZ_PROVIDER"
  --model "$FUZZ_MODEL"
  --effort "$EFFORT"
  --retries 2
  --max-steps "$MAX_STEPS"
  --max-exec-timeout-secs "$MAX_EXEC_TIMEOUT_SECS"
  -C "$REPO"
  --output-dir "$OUTPUT_DIR"
  --yes
)

if [ -n "${AFC_EXEC_CMD:-}" ]; then
  COMMON_ARGS+=(--exec-cmd "$AFC_EXEC_CMD")
fi

for round in $(seq 1 "$ROUNDS"); do
  echo "==> [Round $round/$ROUNDS] Coverage-guided fuzzing ($FUZZ_PROVIDER / $FUZZ_MODEL)"
  afc run "${COMMON_ARGS[@]}" -q \
    "Coverage-guided fuzzing round $round of $ROUNDS:
1. Run the fuzzer: $FUZZ_CMD (pass an appropriate exec timeout_secs so it does not time out early).
2. Measure coverage: $COVERAGE_CMD and inspect the highest-value uncovered branches or functions.
3. Add targeted seed corpus entries and/or strengthen the fuzz harness invariants to unlock those uncovered branches, then re-run: $FUZZ_CMD and $COVERAGE_CMD.
4. If the fuzzer finds any crash, panic, or invariant violation, minimize the input into a deterministic regression test and fix the root cause.
5. Verify the full test suite passes: $TEST_CMD.
Report before/after coverage numbers, new seeds/harnesses added, and any crashes fixed in finish."
  echo ""
done

echo "Done. Inspect run receipts in: $OUTPUT_DIR"
