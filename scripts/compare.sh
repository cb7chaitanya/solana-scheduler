#!/bin/bash
# Compares Agave's built-in scheduler with ours on the same traffic. Run on Linux with Agave
# v4.5.0 installed, and nothing else busy on the machine.
#
# usage: compare.sh [results folder]
# Settings, with their defaults:
#   RUNS=5 SHAPES="unrelated hot mix" RATE=3000 COUNT=30000 WORK=45 MAX_TIP=200000
#   FIRST_SEED=1   change this after tuning, so results are not judged on the same traffic
set -euo pipefail

runs=${RUNS:-5}
shapes=${SHAPES:-unrelated hot mix}
rate=${RATE:-3000}
count=${COUNT:-30000}
work=${WORK:-45}
max_tip=${MAX_TIP:-200000}
first_seed=${FIRST_SEED:-1}
schedulers=(builtin fifo priority)

out=${1:-results}
bin=${CARGO_TARGET_DIR:-target}/release
results=$out/runs.jsonl
dir=$(mktemp -d)
validator=
scheduler=

stop() {
  [ -z "$scheduler" ] || kill "$scheduler" 2>/dev/null || true
  [ -z "$validator" ] || kill -9 "$validator" 2>/dev/null || true
  wait 2>/dev/null || true
  validator= scheduler=
}
trap 'stop; rm -rf "$dir"' EXIT

fail() {
  echo "FAIL: $1"
  tail -n 5 "$dir"/*.log 2>/dev/null || true
  exit 1
}

run() {
  local name=$1 shape=$2 seed=$3
  local ledger=$dir/ledger socket=$dir/ledger/scheduler_bindings.ipc
  rm -rf "$ledger" "$dir"/*.log

  # The flag stays on for the built-in scheduler too, so that is the only difference.
  solana-test-validator --quiet --ledger "$ledger" --enable-scheduler-bindings \
    --mint "$(solana-keygen pubkey "$dir/mint.json")" >"$dir/validator.log" 2>&1 &
  validator=$!
  for _ in $(seq 120); do
    kill -0 $validator 2>/dev/null || fail "validator exited"
    [ -S "$socket" ] && solana -ul slot >/dev/null 2>&1 && break
    sleep 1
  done

  if [ "$name" != builtin ]; then
    "$bin/solana-scheduler" "$socket" --order "$name" >"$dir/scheduler.log" 2>&1 &
    scheduler=$!
  fi
  sleep 3

  timeout 300 "$bin/load" --ledger "$ledger" --funder "$dir/mint.json" --overload \
    --shape "$shape" --seed "$seed" --count "$count" --rate "$rate" --work "$work" \
    --max-tip "$max_tip" --label "$name" --json "$dir/run.json" >"$dir/load.log" 2>&1 ||
    fail "load failed"

  # Without these checks we could credit our scheduler with the built-in one's work.
  local external
  external=$(grep -c "Spawning external scheduler" "$ledger/validator.log" || true)
  if [ "$name" = builtin ]; then
    [ "$external" = 0 ] || fail "an external scheduler was used"
  else
    [ "$external" = 1 ] || fail "our scheduler was not used"
    kill -0 "$scheduler" 2>/dev/null || fail "our scheduler exited"
    ! grep -q "Spawning the default block production method" "$ledger/validator.log" ||
      fail "Agave went back to its built-in scheduler"
  fi
  stop
  cat "$dir/run.json" >>"$results"
  rm "$dir/run.json"
}

cargo build --release --locked --quiet --workspace
mkdir -p "$out"
: >"$results"
solana-keygen new --no-bip39-passphrase --silent --outfile "$dir/mint.json" >/dev/null

for ((i = 0; i < runs; i++)); do
  for shape in $shapes; do
    # Take turns going first, in case the machine slows down over time.
    for ((j = 0; j < ${#schedulers[@]}; j++)); do
      name=${schedulers[(i + j) % ${#schedulers[@]}]}
      echo "run $((i + 1)) of $runs: $shape, $name"
      run "$name" "$shape" $((first_seed + i))
      grep -E "asked for|per block" "$dir/load.log" | sed 's/^/  /'
    done
  done
done

{
  echo "- $(solana-test-validator --version)"
  echo "- $(nproc) CPUs, $(uname -srm)"
  echo "- $count transactions at $rate a second, $work signature checks each, tips up to $max_tip lamports, seeds from $first_seed"
  echo
  "$bin/summary" "$results"
} | tee "$out/summary.md"
