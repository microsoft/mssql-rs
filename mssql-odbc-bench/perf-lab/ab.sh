# shellcheck shell=bash
# The AB_* results and SCENARIOS are shared with run-benchmarks.sh, which sources this file.
# shellcheck disable=SC2034,SC2153
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
#
# A/B mode for run-benchmarks.sh, sourced by it. Arguments arrive as key=value
# tokens from the pipeline's testScriptArgs; with no arguments the runner keeps
# its fixed-baseline regression behaviour. See AB.md.

AB_MODE=0
AB_SCENARIOS="latency+params+orm"
AB_FILTER=""
AB_PRIMARY=""
AB_BASELINE="merge-base"
AB_BASELINE_SOURCE=""
AB_BASELINE_COMMIT=""
AB_ROUNDS=30
AB_REPS=3
AB_BUDGET_MINUTES=60
AB_AA=1
AB_MS=1
AB_SEED=""

ab_fail() {
    echo "ERROR: A/B: $*" >&2
    exit 1
}

ab_int() {
    local name="$1" value="$2"
    case "$value" in
        ''|*[!0-9]*) ab_fail "$name must be a positive integer (got '$value')" ;;
    esac
    value=$((10#$value))
    [ "$value" -ge 1 ] || ab_fail "$name must be >= 1"
    printf '%s' "$value"
}

ab_bool() {
    case "${2,,}" in
        true|1|yes) printf 1 ;;
        false|0|no) printf 0 ;;
        *) ab_fail "$1 must be true or false" ;;
    esac
}

ab_parse_args() {
    local arg key value
    for arg in "$@"; do
        case "$arg" in
            *=*) ;;
            *) ab_fail "unexpected argument '$arg' (expected key=value)" ;;
        esac
        key="${arg%%=*}"
        value="${arg#*=}"
        # run-remote.sh splices the arguments through sed and a remote shell, so
        # keep values to a character set neither can reinterpret.
        case "$value" in
            *[!A-Za-z0-9_+./:-]*) ab_fail "$key has unsupported characters: '$value'" ;;
        esac
        [ "$value" = "none" ] && value=""
        case "$key" in
            mode)
                case "$value" in
                    ab) AB_MODE=1 ;;
                    regression|'') AB_MODE=0 ;;
                    *) ab_fail "mode must be ab or regression" ;;
                esac
                ;;
            scenarios)
                [ -n "$value" ] || ab_fail "scenarios is required; pass all to run every scenario"
                AB_SCENARIOS="$value"
                ;;
            filter)
                # Terms match the base benchmark name, which is all the preflight
                # skip sees; a suffix-only term would run benchmarks unpreflighted.
                case "$value" in
                    *iterations:*|*manual_time*) ab_fail "filter terms must not name the /iterations:1/manual_time suffix" ;;
                esac
                AB_FILTER="$value"
                ;;
            primary) AB_PRIMARY="$value" ;;
            baseline) AB_BASELINE="${value:-merge-base}" ;;
            rounds) AB_ROUNDS="$(ab_int rounds "$value")" ;;
            reps) AB_REPS="$(ab_int reps "$value")" ;;
            budget) AB_BUDGET_MINUTES="$(ab_int budget "$value")" ;;
            aa) AB_AA="$(ab_bool aa "$value")" ;;
            ms) AB_MS="$(ab_bool ms "$value")" ;;
            seed) AB_SEED="$(ab_int seed "$value")" ;;
            *) ab_fail "unknown argument '$key'" ;;
        esac
    done
}

# Sets AB_BASELINE_COMMIT and AB_BASELINE_SOURCE; call it directly, not in
# $(...), or the source is lost with the subshell. The pinned regression
# baseline is usually far behind a perf branch, so the default compares against
# the main commit the candidate branched from: the only difference is then the
# change under test.
ab_resolve_baseline() {
    local pinned="$1" commit
    case "$AB_BASELINE" in
        pinned)
            AB_BASELINE_SOURCE="pinned (baseline-commit.txt)"
            AB_BASELINE_COMMIT="$pinned"
            return
            ;;
        merge-base)
            if ! git rev-parse --verify --quiet refs/remotes/origin/main >/dev/null; then
                echo ">>> Fetching origin/main for the merge-base baseline..." >&2
                git fetch --no-tags --quiet origin \
                    +refs/heads/main:refs/remotes/origin/main >&2 ||
                    ab_fail "cannot fetch origin/main; pass baseline=<sha>"
            fi
            commit="$(git merge-base HEAD refs/remotes/origin/main)" ||
                ab_fail "no merge-base between HEAD and origin/main"
            AB_BASELINE_SOURCE="merge-base(HEAD, origin/main)"
            ;;
        *)
            printf '%s' "$AB_BASELINE" | grep -qE '^[0-9a-fA-F]{40}$' ||
                ab_fail "baseline must be merge-base, pinned, or a 40-character SHA"
            commit="$AB_BASELINE"
            if ! git rev-parse --verify --quiet "${commit}^{commit}" >/dev/null; then
                git fetch --no-tags --quiet origin "$commit" >&2 ||
                    ab_fail "baseline $commit is not in the checkout and cannot be fetched"
            fi
            AB_BASELINE_SOURCE="explicit"
            ;;
    esac
    AB_BASELINE_COMMIT="$commit"
}

# A = baseline mssql-odbc, B = candidate, A2 = baseline again (A/A control),
# M = Microsoft ODBC (msodbcsql).
ab_arms() {
    local arms=(A B)
    [ "$AB_AA" -eq 1 ] && arms+=(A2)
    [ "$AB_MS" -eq 1 ] && arms+=(M)
    printf '%s\n' "${arms[@]}"
}

# Each round runs a random ordering of the arms forward and then backward, so
# every arm's two legs share the round's midpoint and linear drift cancels. A
# fixed cycle of orderings let periodic background work land on one arm's slots
# for a whole Windows run; a seeded shuffle per round turns that into noise.
ab_round_order() {
    local round="$1" ordering=() k i j tmp
    mapfile -t ordering < <(ab_arms)
    k=${#ordering[@]}
    RANDOM=$((AB_SEED + round))
    for ((i = k - 1; i > 0; i--)); do
        j=$((RANDOM % (i + 1)))
        tmp="${ordering[$i]}"
        ordering[i]="${ordering[$j]}"
        ordering[j]="$tmp"
    done
    printf '%s\n' "${ordering[@]}"
    for ((i = k - 1; i >= 0; i--)); do printf '%s\n' "${ordering[$i]}"; done
}

ab_driver() {
    case "$1" in
        B) printf '%s' "$CANDIDATE_DRIVER_NAME" ;;
        M) printf '%s' "$MICROSOFT_DRIVER_NAME" ;;
        *) printf '%s' "$BASELINE_DRIVER_NAME" ;;
    esac
}

# '+'-separated substrings to the --benchmark_filter regex. Google Benchmark
# matches the full name, so each term must sit inside the base name, before the
# fixed suffix: the harness preflights (ab_probe.hpp name_selected) only
# base-name matches, and a benchmark whose preflight was skipped must never run.
# Empty terms are dropped, as there; no terms means no filter. '.' is the only
# regex metacharacter the argument character set admits, and the leading '^'
# keeps a '-' from turning into Google Benchmark's negative filter.
ab_filter_regex() {
    local terms=() term alternatives=""
    IFS='+' read -r -a terms <<< "$1"
    for term in "${terms[@]}"; do
        [ -n "$term" ] || continue
        alternatives+="${alternatives:+|}${term//./\\.}"
    done
    [ -z "$alternatives" ] ||
        printf '^.*(%s).*/iterations:1/manual_time$' "$alternatives"
}

ab_run_leg() {
    local scenario="$1" driver="$2" output="$3"
    local log="${output%.json}.log"
    local filter_args=() regex
    regex="$(ab_filter_regex "$AB_FILTER")"
    [ -z "$regex" ] || filter_args=("--benchmark_filter=$regex")
    # Every arm uses the same write mode: the regression runner's sequential
    # baseline split exists only because the old pinned baseline lacked arrays.
    # Linux Microsoft ODBC also takes the PacketSize spelling (see run_leg).
    if ! ODBC_BENCH_DRIVER="$driver" \
        ODBC_BENCH_SCENARIO="$scenario" \
        ODBC_BENCH_WRITE_MODE=parameter_array \
        ODBC_BENCH_PACKET_SIZE_KEYWORD="PacketSize" \
        ODBC_BENCH_NAME_FILTER="$AB_FILTER" \
        "${BENCH_PREFIX[@]}" "$BENCH_EXE" \
        "--benchmark_repetitions=$AB_REPS" \
        "${filter_args[@]}" \
        "--benchmark_out=$output" \
        --benchmark_out_format=json > "$log" 2>&1; then
        tail -n 40 "$log" >&2
        ab_fail "leg failed: $scenario with $driver"
    fi
    grep -q '"run_type": "iteration"' "$output" 2>/dev/null && return 0
    # Google Benchmark reports a filter that matches nothing on stderr and exits 0
    # (RunSpecifiedBenchmarks, v1.9.1). Only that is "no match"; any other empty
    # leg is a failure.
    grep -q 'Failed to match any benchmarks against regex' "$log" && return 3
    tail -n 20 "$log" >&2
    ab_fail "scenario '$scenario' produced no results"
}

ab_main() {
    local scenarios=() scenario known found
    if [ "$AB_SCENARIOS" = "all" ]; then
        scenarios=("${SCENARIOS[@]}")
    else
        IFS='+' read -r -a scenarios <<< "$AB_SCENARIOS"
        for scenario in "${scenarios[@]}"; do
            found=0
            for known in "${SCENARIOS[@]}"; do
                [ "$known" = "$scenario" ] && found=1
            done
            [ "$found" -eq 1 ] || ab_fail "unknown scenario '$scenario' (known: ${SCENARIOS[*]})"
        done
    fi

    [ -n "$AB_SEED" ] || AB_SEED=$(($(date +%s) % 1000000 + 1))
    local ab_dir="$RESULTS_DIR/ab"
    local manifest="$RESULTS_DIR/ab-legs.tsv"
    local context="$RESULTS_DIR/ab-context.txt"
    mkdir -p "$ab_dir"
    printf 'round\tscenario\tarm\tposition\tstarted_utc\tseconds\tpath\n' > "$manifest"

    local budget=$((AB_BUDGET_MINUTES * 60)) started=$SECONDS last_round=0 round=0
    local order arm driver position leg_start leg_utc rel rc matched=() unmatched=()
    echo ">>> A/B: scenarios=${scenarios[*]} filter='${AB_FILTER}' primary='${AB_PRIMARY}' reps=$AB_REPS" \
        "max_rounds=$AB_ROUNDS budget=${AB_BUDGET_MINUTES}m arms=$(ab_arms | tr '\n' ' ')"
    while [ "$round" -lt "$AB_ROUNDS" ]; do
        # Start a round only if one more of the same length still fits the budget.
        if [ "$round" -gt 0 ] && [ $((SECONDS - started + last_round)) -gt "$budget" ]; then
            echo ">>> A/B: stopping after $round round(s); another would exceed the budget"
            break
        fi
        round=$((round + 1))
        local round_start=$SECONDS
        mapfile -t order < <(ab_round_order "$round")
        mkdir -p "$ab_dir/round$round"
        cpu_sample "ab-round${round}-start"
        for scenario in "${scenarios[@]}"; do
            for position in "${!order[@]}"; do
                arm="${order[$position]}"
                driver="$(ab_driver "$arm")"
                rel="ab/round$round/$scenario-$position-$arm.json"
                leg_start=$SECONDS
                leg_utc="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
                if ab_run_leg "$scenario" "$driver" "$RESULTS_DIR/$rel"; then rc=0; else rc=$?; fi
                if [ "$rc" -eq 3 ]; then
                    # A filter aimed at one scenario must not abort the others:
                    # drop a scenario whose first leg matches nothing.
                    [ "$round" -eq 1 ] && [ "$position" -eq 0 ] ||
                        ab_fail "scenario '$scenario' stopped matching filter '$AB_FILTER'"
                    echo ">>> A/B: filter '$AB_FILTER' matches nothing in '$scenario'; skipping it"
                    unmatched+=("$scenario")
                    continue 2
                fi
                [ "$position" -eq 0 ] && [ "$round" -eq 1 ] && matched+=("$scenario")
                printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$round" "$scenario" "$arm" \
                    "$position" "$leg_utc" "$((SECONDS - leg_start))" "$rel" >> "$manifest"
            done
        done
        cpu_sample "ab-round${round}-end"
        if [ "$round" -eq 1 ]; then
            [ "${#matched[@]}" -gt 0 ] ||
                ab_fail "filter '$AB_FILTER' matches no benchmark in: ${scenarios[*]}"
            scenarios=("${matched[@]}")
        fi
        last_round=$((SECONDS - round_start))
        echo ">>> A/B: round $round/$AB_ROUNDS done in ${last_round}s (order: ${order[*]})"
    done

    local order_text ms_text="not measured (ms=false)"
    order_text="mirrored random order per round of: $(ab_arms | tr '\n' ' ')(seed=$AB_SEED)"
    [ "$AB_MS" -eq 1 ] && ms_text="$MICROSOFT_VERSION"
    {
        echo "mode=ab"
        echo "platform=linux"
        echo "candidate_commit=$(git rev-parse HEAD)"
        echo "baseline_commit=$BASELINE_COMMIT"
        echo "baseline_source=$AB_BASELINE_SOURCE"
        echo "scenarios=${scenarios[*]}"
        echo "scenarios_without_matches=${unmatched[*]:-none}"
        echo "filter=${AB_FILTER:-none}"
        echo "primary=${AB_PRIMARY:-none}"
        echo "repetitions_per_leg=$AB_REPS"
        echo "max_rounds=$AB_ROUNDS"
        echo "budget_minutes=$AB_BUDGET_MINUTES"
        echo "aa_control=$AB_AA"
        echo "msodbcsql_arm=$AB_MS"
        echo "round_order=$order_text"
        echo "process_cpu_unit=ms (CLOCK_PROCESS_CPUTIME_ID, all threads)"
        echo "msodbcsql=$ms_text"
        echo "measurement_minutes=$(((SECONDS - started) / 60))"
        echo "write_mode=parameter_array (every arm)"
        echo "harness=candidate tree, shared by every arm"
    } > "$context"

    "$BENCH_PYTHON" "$REPO_ROOT/.pipeline/scripts/analyze-odbc-ab.py" \
        --manifest "$manifest" --context "$context" --output-dir "$RESULTS_DIR" \
        --primary "${AB_PRIMARY:-none}"
    echo ""
    echo "===== summary.md ====="
    cat "$RESULTS_DIR/summary.md"
    echo "===== end summary.md ====="
}
