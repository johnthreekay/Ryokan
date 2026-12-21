#!/usr/bin/env bash
# Weekly cargo-mutants reporter.
#
# Compares `mutants.out/` with last week's baseline JSON, writes a
# markdown report and the next baseline. A regression is a mutant caught
# last week and missed now; a lower overall catch rate alone is not one
# (new code adds mutants).
#
# Exit codes: 0 no regression, 1 regression, 2 bad arguments or missing
# input, 3 empty run (nothing caught or missed; no baseline written).
#
# Usage (every argument optional; a missing --baseline file means first
# run, no diff):
#   scripts/mutants-weekly.sh \
#       --current-dir mutants.out \
#       --baseline mutants.baseline.json \
#       --output-baseline mutants.baseline.next.json \
#       --output-report mutants-report.md
#
# Needs jq, a POSIX awk (the runner's is mawk) and sort.

set -euo pipefail
# Byte-order sort, so lists come out the same on every machine.
export LC_ALL=C

# How many flipped mutants each section lists; the rest are counted.
# Never truncate by piping into `head`: under `pipefail` the SIGPIPE
# aborts the report before it can exit 1.
MAX_MISSES_LISTED=50
MAX_CATCHES_LISTED=20

CURRENT_DIR="mutants.out"
BASELINE_PATH="mutants.baseline.json"
OUT_BASELINE="mutants.baseline.next.json"
OUT_REPORT="/dev/stdout"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --current-dir) CURRENT_DIR="$2"; shift 2 ;;
        --baseline) BASELINE_PATH="$2"; shift 2 ;;
        --output-baseline) OUT_BASELINE="$2"; shift 2 ;;
        --output-report) OUT_REPORT="$2"; shift 2 ;;
        *) echo "unknown arg: $1" >&2; exit 2 ;;
    esac
done

current_caught_file="$CURRENT_DIR/caught.txt"
current_missed_file="$CURRENT_DIR/missed.txt"

if [[ ! -f "$current_caught_file" || ! -f "$current_missed_file" ]]; then
    echo "missing $current_caught_file or $current_missed_file; did cargo-mutants actually run?" >&2
    exit 2
fi

# wc -l misses a last line with no newline; cargo-mutants always ends
# with one.
caught=$(wc -l < "$current_caught_file" | tr -d ' ')
missed=$(wc -l < "$current_missed_file" | tr -d ' ')
total=$((caught + missed))
# Merged by the workflow beside caught / missed; reported, not compared.
timeouts=0
unviable=0
[[ -f "$CURRENT_DIR/timeout.txt" ]] && timeouts=$(wc -l < "$CURRENT_DIR/timeout.txt" | tr -d ' ')
[[ -f "$CURRENT_DIR/unviable.txt" ]] && unviable=$(wc -l < "$CURRENT_DIR/unviable.txt" | tr -d ' ')

if [[ "$total" -eq 0 ]]; then
    {
        echo "## Mutation testing: empty run"
        echo
        echo "No caught or missed mutants. Possible cargo-mutants harness failure;"
        echo "check the workflow logs."
    } > "$OUT_REPORT"
    exit 3
fi

# A mutant's identity across runs: file and description without the
# `:line:col`, so a mutant moved by an edit above it still matches.
mutant_key() {
    sed -E 's/^([^:]+):[0-9]+:[0-9]+: /\1: /'
}

# Keys that moved from one list to the other since the baseline, as
# "<key>\t<count>" lines. Args: the "from" list last run and this run,
# then the "to" list last run and this run (one key per line each).
# Identical mutants in one function share a key, so a key can sit in
# both lists every week. A key flipped only when its "to" count rose and
# its "from" count fell, by the smaller of the two: a copy added or
# removed by an edit is not a flip.
flipped() {
    awk '
        FILENAME == ARGV[1] { from_prev[$0]++; next }
        FILENAME == ARGV[2] { from_cur[$0]++; next }
        FILENAME == ARGV[3] { to_prev[$0]++; next }
        { to_cur[$0]++ }
        END {
            for (k in to_cur) {
                rose = to_cur[k] - to_prev[k]
                fell = from_prev[k] - from_cur[k]
                n = rose < fell ? rose : fell
                if (n > 0) printf "%s\t%d\n", k, n
            }
        }' "$1" "$2" "$3" "$4" | sort
}

# How many mutants a `flipped` list covers (the sum of its counts).
flip_total() {
    awk -F '\t' '{ n += $2 } END { print n + 0 }' <<< "$1"
}

# The first `$2` keys of a `flipped` list `$1`, then "...and N more".
list_capped() {
    local lines="$1" cap="$2" count
    count=$(printf '%s\n' "$lines" | wc -l | tr -d ' ')
    sed -n "1,${cap}p" <<< "$lines" | while IFS=$'\t' read -r key n; do
        if [[ "$n" -gt 1 ]]; then
            echo "- \`$key\` ($n copies)"
        else
            echo "- \`$key\`"
        fi
    done
    if [[ "$count" -gt "$cap" ]]; then
        echo "- ...and $((count - cap)) more (full lists in the workflow artifact)"
    fi
}

pct=$((caught * 100 / total))

date_iso=$(date -u +%F)

# Written whatever the result. Holds the full lists for the per-mutant
# diff.
jq -n \
    --arg date "$date_iso" \
    --argjson caught "$caught" \
    --argjson missed "$missed" \
    --rawfile missed_list "$current_missed_file" \
    --rawfile caught_list "$current_caught_file" \
    '{
        date: $date,
        caught: $caught,
        missed: $missed,
        missed_list: ($missed_list | split("\n") | map(select(. != ""))),
        caught_list: ($caught_list | split("\n") | map(select(. != "")))
    }' > "$OUT_BASELINE"

{
    echo "## Weekly mutation testing, $date_iso"
    echo
    echo "**Current:** ${caught} caught / ${missed} missed (${pct}% catch rate, ${total} viable; ${timeouts} timed out, ${unviable} unviable)"

    regression=0

    if [[ -f "$BASELINE_PATH" ]]; then
        prev_caught=$(jq -r '.caught' "$BASELINE_PATH")
        prev_missed=$(jq -r '.missed' "$BASELINE_PATH")
        prev_date=$(jq -r '.date' "$BASELINE_PATH")
        prev_total=$((prev_caught + prev_missed))
        if [[ "$prev_total" -gt 0 ]]; then
            prev_pct=$((prev_caught * 100 / prev_total))
        else
            prev_pct=0
        fi
        caught_delta=$((caught - prev_caught))
        missed_delta=$((missed - prev_missed))
        pct_delta=$((pct - prev_pct))

        echo "**Previous (${prev_date}):** ${prev_caught} caught / ${prev_missed} missed (${prev_pct}% catch rate)"
        printf "**Delta:** %+d caught, %+d missed, %+dpp catch rate\n" \
            "$caught_delta" "$missed_delta" "$pct_delta"
        echo

        prev_caught_tmp=$(mktemp)
        prev_missed_tmp=$(mktemp)
        cur_caught_tmp=$(mktemp)
        cur_missed_tmp=$(mktemp)
        # caught/missed.txt carry no timing suffix, unlike the streaming
        # log, so the keys compare directly.
        jq -r '.caught_list[]' "$BASELINE_PATH" | mutant_key > "$prev_caught_tmp"
        jq -r '.missed_list[]' "$BASELINE_PATH" | mutant_key > "$prev_missed_tmp"
        mutant_key < "$current_caught_file" > "$cur_caught_tmp"
        mutant_key < "$current_missed_file" > "$cur_missed_tmp"

        new_misses=$(flipped "$prev_caught_tmp" "$cur_caught_tmp" "$prev_missed_tmp" "$cur_missed_tmp")
        new_catches=$(flipped "$prev_missed_tmp" "$cur_missed_tmp" "$prev_caught_tmp" "$cur_caught_tmp")

        if [[ -n "$new_misses" ]]; then
            echo "### 🚨 Newly missed mutants (regression: $(flip_total "$new_misses") flipped CAUGHT to MISSED)"
            echo
            list_capped "$new_misses" "$MAX_MISSES_LISTED"
            regression=1
            echo
        fi

        if [[ -n "$new_catches" ]]; then
            echo "### ✅ Newly caught mutants (improvement: $(flip_total "$new_catches") flipped MISSED to CAUGHT)"
            echo
            list_capped "$new_catches" "$MAX_CATCHES_LISTED"
            echo
        fi

        rm -f "$prev_caught_tmp" "$prev_missed_tmp" "$cur_caught_tmp" "$cur_missed_tmp"
    else
        echo
        echo "_No previous baseline (first run). Today's snapshot becomes next week's reference._"
        echo
    fi

    echo "### Per-file breakdown"
    echo
    echo "| File | Caught | Missed | Catch rate |"
    echo "|------|--------|--------|------------|"
    {
        awk -F: '{print $1}' "$current_caught_file"
        awk -F: '{print $1}' "$current_missed_file"
    } | sort -u | while IFS= read -r f; do
        [[ -z "$f" ]] && continue
        c=$(grep -c "^${f}:" "$current_caught_file" || true)
        m=$(grep -c "^${f}:" "$current_missed_file" || true)
        ftotal=$((c + m))
        if [[ "$ftotal" -eq 0 ]]; then
            continue
        fi
        fpct=$((c * 100 / ftotal))
        printf "| %s | %d | %d | %d%% |\n" "$f" "$c" "$m" "$fpct"
    done

    echo
    echo "_Generated by \`scripts/mutants-weekly.sh\`. Baseline at \`$BASELINE_PATH\`. Next baseline written to \`$OUT_BASELINE\`._"
} > "$OUT_REPORT"

exit "$regression"
