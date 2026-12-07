#!/usr/bin/env bash
# Same-machine A/B of the bottlecap criterion benches, for the `benchmarks` GitLab job
# (.gitlab/benchmarks.yml). Builds and runs the baseline, then the candidate, in one shared
# target directory, and compares them with critcmp. It reports and never gates: a bench that
# panics fails the job, a slower number does not.
#
#   .gitlab/benchmarks/run-ab.sh [criterion args...]
#
# Environment:
#   BENCH_BASELINE   baseline commit (default: merge-base of HEAD and origin/main)
#   BENCH_OUT        report directory (default: ./bench-report)
#   BENCH_LIST       "<bench target>:<id regex>" pairs (default: the hot-path list below)
#   CARGO_TARGET_DIR shared by both sides, so criterion keeps both baselines in one place
#   BENCH_FAST=1     LTO off and 16 codegen units; to test this script only, never for numbers
#
# Default criterion args: --warm-up-time 1 --measurement-time 5 --sample-size=200 (libdatadog's).
set -euo pipefail

repo="$(git rev-parse --show-toplevel)"
out="${BENCH_OUT:-$PWD/bench-report}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$repo/bottlecap/target}"
# One id prefix per hot path; see bottlecap/benches/README.md.
list="${BENCH_LIST:-logs:^logs/processor_process/ logs:^logs/oom_check/ traces:^traces/process_traces/default traces:^traces/decode_v04/ invocation:^invocation/trigger/from_value/sqs_event enhanced_metrics:^enhanced_metrics/set_max/ config:^config/get_config/typical}"
criterion_args=("$@")
if [[ ${#criterion_args[@]} -eq 0 ]]; then
  criterion_args=(--warm-up-time 1 --measurement-time 5 --sample-size=200)
fi
if [[ "${BENCH_FAST:-0}" == 1 ]]; then
  export CARGO_PROFILE_BENCH_LTO=false CARGO_PROFILE_BENCH_CODEGEN_UNITS=16
fi

candidate="$(git -C "$repo" rev-parse HEAD)"
baseline="${BENCH_BASELINE:-$(git -C "$repo" merge-base HEAD origin/main)}"
mkdir -p "$out"
work="$(mktemp -d "${TMPDIR:-/tmp}/bench-ab.XXXXXX")"
trap 'git -C "$repo" worktree remove --force "$work/baseline" >/dev/null 2>&1 || :; rm -rf "$work"' EXIT
git -C "$repo" worktree add --quiet --detach "$work/baseline" "$baseline"

{
  echo "candidate: $candidate"
  echo "baseline:  $baseline"
  echo "criterion: ${criterion_args[*]}"
  echo "RUSTFLAGS: ${RUSTFLAGS:-}"
  uname -a
  echo "nproc: $(nproc 2>/dev/null || sysctl -n hw.ncpu)"
  cat /proc/loadavg 2>/dev/null || uptime
} | tee "$out/run.txt"
(lscpu || sysctl -n machdep.cpu.brand_string) > "$out/lscpu.txt" 2>&1 || :

# run_side <baseline name> <checkout>: build first, then measure, so no compile overlaps a timing.
run_side() {
  local name=$1 src=$2 pair bench filter
  [[ -d "$CARGO_TARGET_DIR/criterion" ]] && find "$CARGO_TARGET_DIR/criterion" -type d -name "$name" -prune -exec rm -rf {} +
  (cd "$src/bottlecap" && rustc --version | tee -a "$out/run.txt")
  for pair in $list; do
    bench="${pair%%:*}"
    filter="${pair#*:}"
    if [[ ! -f "$src/bottlecap/benches/$bench.rs" ]]; then
      echo "$name: no bench target '$bench'; skipped" | tee -a "$out/run.txt"
      continue
    fi
    (cd "$src/bottlecap" && cargo bench --locked --bench "$bench" --no-run)
    (cd "$src/bottlecap" && cargo bench --locked --bench "$bench" -- --save-baseline "$name" \
      "${criterion_args[@]}" "$filter")
  done
}

run_side baseline "$work/baseline"
run_side candidate "$repo"

cd "$repo/bottlecap"
have() { find "$CARGO_TARGET_DIR/criterion" -path "*/$1/estimates.json" -print 2>/dev/null | grep -q .; }
for side in baseline candidate; do
  if have "$side"; then critcmp --export "$side" > "$out/$side.json"; fi
done
{
  echo "Informational: same-runner A/B, criterion ${criterion_args[*]}."
  if have baseline && have candidate; then
    critcmp baseline candidate
  elif have candidate; then
    echo "The baseline has none of these benches; candidate only."
    critcmp candidate
  else
    echo "No bench results."
  fi
} | tee "$out/comparison.txt"
