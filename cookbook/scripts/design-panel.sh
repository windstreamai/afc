#!/usr/bin/env bash
set -euo pipefail

# Convene a 3-model parallel read-only Design Panel (Gemini + OpenAI + Anthropic)
# and synthesize agreements, disagreements, and a unified build spec via an orchestrator.
#
# Usage:
#   ./cookbook/scripts/design-panel.sh \
#     --goal "Propose a rigorous v2 architecture" \
#     [--lens-1 "..."] [--lens-2 "..."] [--lens-3 "..."] \
#     [--effort medium] [--output-dir .afc-design-panel] \
#     [--exec-cmd "..."] [--no-keychain]

GOAL=""
LENS_1="System & Core Architecture: boundaries, abstractions, data flow, and opportunities to simplify without losing rigor"
LENS_2="Risk, Execution & Failure Modes: subtle edge cases, failure recovery, concurrency/performance bounds, and operational discipline"
LENS_3="Validation & Rigor: invariants, leakage/bias checks, deterministic verification strategy, and kill-switches"

P1_PROVIDER="${AFC_PANEL_1_PROVIDER:-gemini}"
P1_MODEL="${AFC_PANEL_1_MODEL:-gemini-4-neon}"
P2_PROVIDER="${AFC_PANEL_2_PROVIDER:-openai}"
P2_MODEL="${AFC_PANEL_2_MODEL:-gpt-6-astra}"
P3_PROVIDER="${AFC_PANEL_3_PROVIDER:-anthropic}"
P3_MODEL="${AFC_PANEL_3_MODEL:-claude-fable-5-2}"

ORCH_PROVIDER="${AFC_ORCH_PROVIDER:-gemini}"
ORCH_MODEL="${AFC_ORCH_MODEL:-gemini-4-neon}"

EFFORT="${AFC_EFFORT:-medium}"
MAX_STEPS="${AFC_PANEL_MAX_STEPS:-10}"
OUTPUT_DIR=".afc-design-panel"
EXEC_CMD=""
NO_KEYCHAIN=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --goal) GOAL="$2"; shift 2 ;;
    --lens-1) LENS_1="$2"; shift 2 ;;
    --lens-2) LENS_2="$2"; shift 2 ;;
    --lens-3) LENS_3="$2"; shift 2 ;;
    --p1-provider) P1_PROVIDER="$2"; shift 2 ;;
    --p1-model) P1_MODEL="$2"; shift 2 ;;
    --p2-provider) P2_PROVIDER="$2"; shift 2 ;;
    --p2-model) P2_MODEL="$2"; shift 2 ;;
    --p3-provider) P3_PROVIDER="$2"; shift 2 ;;
    --p3-model) P3_MODEL="$2"; shift 2 ;;
    --orch-provider) ORCH_PROVIDER="$2"; shift 2 ;;
    --orch-model) ORCH_MODEL="$2"; shift 2 ;;
    --effort) EFFORT="$2"; shift 2 ;;
    --max-steps) MAX_STEPS="$2"; shift 2 ;;
    --output-dir) OUTPUT_DIR="$2"; shift 2 ;;
    --exec-cmd) EXEC_CMD="$2"; shift 2 ;;
    --no-keychain) NO_KEYCHAIN=1; shift ;;
    *) echo "Unknown option: $1" >&2; exit 2 ;;
  esac
done

if [[ -z "$GOAL" ]]; then
  echo "Error: --goal is required" >&2
  exit 2
fi

mkdir -p "$OUTPUT_DIR"

AFC_COMMON=(--effort "$EFFORT" --max-steps "$MAX_STEPS" --retries 2 --yes)
if [[ "$NO_KEYCHAIN" -eq 1 ]]; then
  AFC_COMMON+=(--no-keychain)
fi
if [[ -n "$EXEC_CMD" ]]; then
  AFC_COMMON+=(--exec-cmd "$EXEC_CMD")
fi

run_panelist() {
  local slot="$1"
  local provider="$2"
  local model="$3"
  local lens="$4"
  local out_json="$OUTPUT_DIR/panel-${slot}.json"

  local prompt
  prompt=$(cat <<EOF
You are Panelist ${slot} on a 3-model read-only Design Panel auditing this repository.
Goal: ${GOAL}

Your assigned specialist lens:
${lens}

Instructions:
- Inspect the repository structure, relevant source files, and existing tests.
- Do NOT modify any files — you are strictly read-only.
- Stay focused on your assigned lens; cite concrete file paths and symbols you inspected.
- Produce a crisp, high-signal architecture memo in your \`finish\` summary covering:
  1. Current gaps / risks observed in the codebase
  2. Concrete architectural recommendations (prioritized P0/P1/P2)
  3. Non-goals / scope boundaries to avoid over-engineering
EOF
)

  afc run \
    --provider "$provider" \
    --model "$model" \
    --output-dir "$OUTPUT_DIR/panel-${slot}" \
    --json \
    "${AFC_COMMON[@]}" \
    "$prompt" > "$out_json"
}

extract_summary() {
  python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); print((d.get("finish") or {}).get("summary","(no summary)"))' "$1"
}

echo "================================================================"
echo "  AFC Design Panel — Convening 3 Read-Only Panelists in Parallel"
echo "================================================================"
echo "  [1] ${P1_PROVIDER}/${P1_MODEL} — ${LENS_1%%:*}"
echo "  [2] ${P2_PROVIDER}/${P2_MODEL} — ${LENS_2%%:*}"
echo "  [3] ${P3_PROVIDER}/${P3_MODEL} — ${LENS_3%%:*}"
echo "  Effort: ${EFFORT} | Output: ${OUTPUT_DIR}"
echo "----------------------------------------------------------------"

run_panelist 1 "$P1_PROVIDER" "$P1_MODEL" "$LENS_1" &
PID1=$!
run_panelist 2 "$P2_PROVIDER" "$P2_MODEL" "$LENS_2" &
PID2=$!
run_panelist 3 "$P3_PROVIDER" "$P3_MODEL" "$LENS_3" &
PID3=$!

FAIL=0
wait "$PID1" || { echo "Panelist 1 (${P1_MODEL}) failed" >&2; FAIL=1; }
echo "  ✓ Panelist 1 (${P1_MODEL}) finished"
wait "$PID2" || { echo "Panelist 2 (${P2_MODEL}) failed" >&2; FAIL=1; }
echo "  ✓ Panelist 2 (${P2_MODEL}) finished"
wait "$PID3" || { echo "Panelist 3 (${P3_MODEL}) failed" >&2; FAIL=1; }
echo "  ✓ Panelist 3 (${P3_MODEL}) finished"

if [[ "$FAIL" -ne 0 ]]; then
  echo "One or more panelists failed; inspect ${OUTPUT_DIR}/panel-*/ for logs." >&2
  exit 1
fi

MEMO_1="$(extract_summary "$OUTPUT_DIR/panel-1.json")"
MEMO_2="$(extract_summary "$OUTPUT_DIR/panel-2.json")"
MEMO_3="$(extract_summary "$OUTPUT_DIR/panel-3.json")"

cat <<EOF > "$OUTPUT_DIR/panel-memos.md"
# Panelist Memos

## Panelist 1 (${P1_MODEL} — ${LENS_1%%:*})
${MEMO_1}

## Panelist 2 (${P2_MODEL} — ${LENS_2%%:*})
${MEMO_2}

## Panelist 3 (${P3_MODEL} — ${LENS_3%%:*})
${MEMO_3}
EOF

echo "----------------------------------------------------------------"
echo "  Synthesizing unified spec via ${ORCH_PROVIDER}/${ORCH_MODEL}..."
echo "----------------------------------------------------------------"

SYNTH_PROMPT=$(cat <<EOF
You are the Orchestrator synthesizing three independent read-only Design Panel memos for:
Goal: ${GOAL}

Read \`${OUTPUT_DIR}/panel-memos.md\` and write a unified, actionable design specification to \`${OUTPUT_DIR}/DESIGN_SPEC.md\` with four sections:
1. **Where the Panel Agrees** (high-confidence decisions backed by 2–3 panelists)
2. **Where the Panel Disagrees & Recommended Tradeoffs** (explicit tensions + your call and why)
3. **Unified Build Roadmap** (ordered, tightly scoped milestones with concrete file targets and verification gates)
4. **Explicit Non-Goals** (scope fences to prevent over-engineering during implementation)

Only create/update \`${OUTPUT_DIR}/DESIGN_SPEC.md\`; do not edit project source files.
EOF
)

afc run \
  --provider "$ORCH_PROVIDER" \
  --model "$ORCH_MODEL" \
  --output-dir "$OUTPUT_DIR/orchestrator" \
  --json \
  "${AFC_COMMON[@]}" \
  "$SYNTH_PROMPT" > "$OUTPUT_DIR/orchestrator.json"

echo "================================================================"
echo "  Done! Unified spec written to: ${OUTPUT_DIR}/DESIGN_SPEC.md"
echo "  Raw panelist memos saved to:   ${OUTPUT_DIR}/panel-memos.md"
echo "================================================================"
