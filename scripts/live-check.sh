#!/bin/bash
# Run on x86_64 Linux with Agave v4.5.0 installed. Passes if our scheduler lands transfers on a
# real validator and notices when the validator goes away.
# usage: live-check.sh [fifo|priority] [number of transfers]
set -euo pipefail

order=${1:-priority}
count=${2:-20}

dir=$(mktemp -d)
ledger=$dir/ledger
socket=$ledger/scheduler_bindings.ipc
trap 'kill $(jobs -p) 2>/dev/null || true' EXIT

fail() {
  echo "FAIL: $1"
  echo "--- validator"; tail -n 30 "$dir/validator.log" "$ledger/validator.log" 2>/dev/null || true
  echo "--- scheduler"; tail -n 30 "$dir/scheduler.log" 2>/dev/null || true
  exit 1
}

cargo build --release --locked --quiet
solana-keygen new --no-bip39-passphrase --silent --outfile "$dir/payer.json"
solana-keygen new --no-bip39-passphrase --silent --outfile "$dir/receiver.json"
receiver=$(solana-keygen pubkey "$dir/receiver.json")

solana-test-validator --quiet --ledger "$ledger" --enable-scheduler-bindings \
  --mint "$(solana-keygen pubkey "$dir/payer.json")" >"$dir/validator.log" 2>&1 &
validator=$!

for _ in $(seq 120); do
  kill -0 $validator 2>/dev/null || fail "validator exited"
  [ -S "$socket" ] && solana -ul cluster-version >/dev/null 2>&1 && break
  sleep 1
done
[ -S "$socket" ] || fail "validator did not open $socket"

target/release/solana-scheduler "$socket" --order "$order" --log-transactions >"$dir/scheduler.log" 2>&1 &
scheduler=$!
sleep 5
kill -0 $scheduler 2>/dev/null || fail "scheduler exited"

signatures=()
for amount in $(seq "$count"); do
  # A different amount each time, or identical transfers would count as duplicates.
  signature=$(solana -ul --keypair "$dir/payer.json" transfer --no-wait \
    --allow-unfunded-recipient "$receiver" "1.$(printf %06d "$amount")" | awk '/Signature/ {print $2}')
  [ -n "$signature" ] || fail "transfer $amount was not sent"
  signatures+=("$signature")
done

for signature in "${signatures[@]}"; do
  for _ in $(seq 30); do
    grep -q "^landed $signature" "$dir/scheduler.log" && break
    sleep 1
  done
  grep -q "^landed $signature" "$dir/scheduler.log" || fail "$signature did not land"
  solana -ul confirm "$signature" | grep -qE "Processed|Confirmed|Finalized" ||
    fail "the validator does not know $signature"
done
kill -0 $scheduler 2>/dev/null || fail "scheduler exited"
echo "$count transfers landed"
grep "^slot=" "$dir/scheduler.log" | tail -n 3

kill -9 $validator
for _ in $(seq 15); do kill -0 $scheduler 2>/dev/null || break; sleep 1; done
grep "SESSION LOST" "$dir/scheduler.log" || fail "scheduler did not notice the validator was gone"
echo "PASS"
