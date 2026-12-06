#!/usr/bin/env bash
set -euo pipefail

# Bounded Author x Reviewer loop with a P0/P1 scope charter and diff-bloat circuit breaker.
# Usage:
#   ./cookbook/scripts/bounded-review-loop.sh \
#     --task "Implement feature X" \
#     --author-provider gemini --author-model gemini-4-neon \
#     --reviewer-provider openai --reviewer-model gpt-6.2-sol \
#     [--effort medium] [--max-rounds 2] [--max-bloat-ratio 2.0] \
#     [--verify-cmd "npm test"] [--exec-cmd "..."]

TASK=""
AUTHOR_PROVIDER="${AFC_AUTHOR_PROVIDER:-gemini}"
AUTHOR_MODEL="${AFC_AUTHOR_MODEL:-gemini-4-neon}"
REVIEWER_PROVIDER="${AFC_REVIEWER_PROVIDER:-openai}"
REVIEWER_MODEL="${AFC_REVIEWER_MODEL:-gpt-6.2-sol}"
EFFORT="${AFC_EFFORT:-medium}"
MAX_ROUNDS=2
MAX_BLOAT_RATIO="2.0"
VERIFY_CMD=""
EXEC_CMD=""
OUTPUT_DIR=".afc-bounded-review"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --task) TASK="$2"; shift 2 ;;
    --author-provider) AUTHOR_PROVIDER="$2"; shift 2 ;;
    --author-model) AUTHOR_MODEL="$2"; shift 2 ;;
    --reviewer-provider) REVIEWER_PROVIDER="$2"; shift 2 ;;
    --reviewer-model) REVIEWER_MODEL="$2"; shift 2 ;;
    --effort) EFFORT="$2"; shift 2 ;;
    --max-rounds) MAX_ROUNDS="$2"; shift 2 ;;
    --max-bloat-ratio) MAX_BLOAT_RATIO="$2"; shift 2 ;;
    --verify-cmd) VERIFY_CMD="$2"; shift 2 ;;
    --exec-cmd) EXEC_CMD="$2"; shift 2 ;;
    --output-dir) OUTPUT_DIR="$2"; shift 2 ;;
    *) echo "Unknown option: $1" >&2; exit 2 ;;
  esac
done

if [[ -z "$TASK" ]]; then
  echo "Error: --task is required" >&2
  exit 2
fi

mkdir -p "$OUTPUT_DIR"

AFC_EXTRA=()
if [[ -n "$EXEC_CMD" ]]; then
  AFC_EXTRA+=(--exec-cmd "$EXEC_CMD")
fi

diff_churn_loc() {
  git add -N . >/dev/null 2>&1 || true
  git diff --numstat HEAD | awk '{a += ($1 ~ /^[0-9]+$/ ? $1 : 0); d += ($2 ~ /^[0-9]+$/ ? $2 : 0)} END {print a + d + 0}'
}

exceeds_bloat_cap() {
  local base="$1"
  local current="$2"
  awk -v b="$base" -v c="$current" -v cap="$MAX_BLOAT_RATIO" \
    'BEGIN { denom = (b > 0 ? b : 1); exit !((c / denom) > cap) }'
}

VERIFY_NOTE=""
if [[ -n "$VERIFY_CMD" ]]; then
  VERIFY_NOTE=" Run \`$VERIFY_CMD\` and ensure it passes before finishing."
fi

echo "==> Round 1 Author ($AUTHOR_PROVIDER / $AUTHOR_MODEL, effort=$EFFORT)"
afc run \
  --provider "$AUTHOR_PROVIDER" \
  --model "$AUTHOR_MODEL" \
  --effort "$EFFORT" \
  --yes \
  --output-dir "$OUTPUT_DIR/author-r1" \
  "${AFC_EXTRA[@]}" \
  "${TASK}${VERIFY_NOTE} Keep the diff minimal and strictly scoped to the request per AGENTS.md."

R1_LOC="$(diff_churn_loc)"
echo "==> Baseline Round-1 diff churn: ${R1_LOC} LOC"

for ((r = 1; r <= MAX_ROUNDS; r++)); do
  echo "==> Review Round ${r}/${MAX_ROUNDS} ($REVIEWER_PROVIDER / $REVIEWER_MODEL, effort=$EFFORT)"
  REVIEW_PROMPT=$(cat <<EOF
You are a read-only code reviewer auditing \`git diff HEAD\` against the task and AGENTS.md.
Task: ${TASK}

STRICT P0/P1 REVIEW POLICY:
- Enforce AGENTS.md and fight scope creep.
- Return REQUEST_CHANGES ONLY for P0/P1 defects: broken requirements, real bugs, failing tests, or regressions.
- NEVER request speculative abstractions, custom-rebind solvers, style rewrites, or edits to unrelated modules.
- Do NOT modify any files.

Inspect \`git diff HEAD\`${VERIFY_NOTE} and end your finish summary with exactly:
VERDICT: APPROVE
or
VERDICT: REQUEST_CHANGES
followed by numbered P0/P1 findings only.
EOF
)

  REVIEW_JSON="$OUTPUT_DIR/review-r${r}.json"
  afc run \
    --provider "$REVIEWER_PROVIDER" \
    --model "$REVIEWER_MODEL" \
    --effort "$EFFORT" \
    --yes \
    --json \
    --output-dir "$OUTPUT_DIR/review-r${r}" \
    "${AFC_EXTRA[@]}" \
    "$REVIEW_PROMPT" > "$REVIEW_JSON"

  if grep -q "VERDICT: APPROVE" "$REVIEW_JSON"; then
    FINAL_LOC="$(diff_churn_loc)"
    echo "==> APPROVED on round ${r} (churn: ${R1_LOC} -> ${FINAL_LOC} LOC)."
    exit 0
  fi

  echo "==> Reviewer requested changes on round ${r}; running bounded author revision..."
  FEEDBACK="$(python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); print((d.get("finish") or {}).get("summary",""))' "$REVIEW_JSON")"

  afc run \
    --provider "$AUTHOR_PROVIDER" \
    --model "$AUTHOR_MODEL" \
    --effort "$EFFORT" \
    --yes \
    --output-dir "$OUTPUT_DIR/author-rev-${r}" \
    "${AFC_EXTRA[@]}" \
    "Address ONLY valid P0/P1 bugs from this review while strictly obeying AGENTS.md (decline speculative or out-of-scope requests): ${FEEDBACK}${VERIFY_NOTE}"

  CUR_LOC="$(diff_churn_loc)"
  echo "==> Post-revision diff churn: ${CUR_LOC} LOC (baseline: ${R1_LOC} LOC, cap: ${MAX_BLOAT_RATIO}x)"
  if exceeds_bloat_cap "$R1_LOC" "$CUR_LOC"; then
    echo "CIRCUIT BREAKER TRIPPED: diff churn (${CUR_LOC} LOC) exceeded ${MAX_BLOAT_RATIO}x baseline (${R1_LOC} LOC). Stopping for human review." >&2
    exit 3
  fi
done

echo "MAX_ROUNDS (${MAX_ROUNDS}) reached without approval. Stopping for human review to prevent scope-creep spiral." >&2
exit 4
