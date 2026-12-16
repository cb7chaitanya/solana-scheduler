#!/bin/bash
# Run on Linux with Agave v4.5.0 installed. Passes if our scheduler lands every transfer on a real
# validator, frees all their memory, keeps its session, and notices when the validator is gone.
# usage: live-check.sh [fifo|priority] [count] [rate] [unrelated|hot|mix]
set -euo pipefail

order=${1:-priority}
count=${2:-10000}
rate=${3:-1000}
shape=${4:-mix}

dir=$(mktemp -d)
ledger=$dir/ledger
socket=$ledger/scheduler_bindings.ipc
bin=${CARGO_TARGET_DIR:-target}/release
trap 'kill $(jobs -p) 2>/dev/null || true' EXIT

fail() {
  echo "FAIL: $1"
  echo "--- validator"
  grep -hE "panicked|ERROR" "$dir/validator.log" "$ledger/validator.log" 2>/dev/null | tail -n 15 || true
  echo "--- scheduler"
  tail -n 15 "$dir/scheduler.log" 2>/dev/null || true
  exit 1
}

cargo build --release --locked --quiet --workspace
solana-keygen new --no-bip39-passphrase --silent --outfile "$dir/mint.json" >/dev/null
solana-test-validator --version

solana-test-validator --quiet --ledger "$ledger" --enable-scheduler-bindings \
  --mint "$(solana-keygen pubkey "$dir/mint.json")" >"$dir/validator.log" 2>&1 &
validator=$!
for _ in $(seq 120); do
  kill -0 $validator 2>/dev/null || fail "validator exited"
  [ -S "$socket" ] && solana -ul slot >/dev/null 2>&1 && break
  sleep 1
done
[ -S "$socket" ] || fail "validator did not open $socket"

"$bin/solana-scheduler" "$socket" --order "$order" >"$dir/scheduler.log" 2>&1 &
scheduler=$!
sleep 3
kill -0 $scheduler 2>/dev/null || fail "scheduler exited"

timeout 300 "$bin/load" --ledger "$ledger" --funder "$dir/mint.json" \
  --shape "$shape" --count "$count" --rate "$rate" | tee "$dir/load.log" || fail "load failed"
grep -q "^landed  *$count of $count$" "$dir/load.log" || fail "not every transfer landed"

sleep 3
kill -0 $scheduler 2>/dev/null || fail "scheduler exited"
grep -q "Spawning the default block production method" "$ledger/validator.log" &&
  fail "Agave went back to its built-in scheduler"
ours=$(grep -o " landed=[0-9]*" "$dir/scheduler.log" | awk -F= '{sum += $2} END {print sum}')
[ "$ours" -ge "$count" ] || fail "our scheduler only landed $ours"
echo "--- scheduler: busiest second, then the latest"
awk '/^slot=/ {split($4, a, "="); if (a[2] + 0 > max) {max = a[2] + 0; line = $0}} END {print line}' \
  "$dir/scheduler.log"
grep "^slot=" "$dir/scheduler.log" | tail -n 1
held=$(grep -o "held=[0-9]*" "$dir/scheduler.log" | tail -n 1 | cut -d= -f2)
# A few votes may be on their way at any moment.
[ "$held" -le 20 ] || fail "$held transactions are still in memory"

kill -9 $validator
for _ in $(seq 15); do kill -0 $scheduler 2>/dev/null || break; sleep 1; done
grep "SESSION LOST" "$dir/scheduler.log" || fail "scheduler did not notice the validator was gone"
echo "PASS"
