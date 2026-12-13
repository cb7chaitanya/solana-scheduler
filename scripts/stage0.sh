#!/bin/bash
# Run inside the dev container. Passes if a transfer we send shows up in our program.
set -euo pipefail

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

cargo build --locked --quiet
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

target/debug/solana-scheduler "$socket" >"$dir/scheduler.log" 2>&1 &
scheduler=$!
sleep 5
kill -0 $scheduler 2>/dev/null || fail "scheduler exited"

signature=$(solana -ul --keypair "$dir/payer.json" transfer --no-wait \
  --allow-unfunded-recipient "$receiver" 1 | awk '/Signature/ {print $2}')
[ -n "$signature" ] || fail "transfer was not sent"
echo "sent $signature"

for _ in $(seq 30); do
  grep -q "transaction $signature" "$dir/scheduler.log" && break
  sleep 1
done
grep -q "transaction $signature" "$dir/scheduler.log" || fail "transfer never arrived"

echo "--- scheduler output"
head -n 8 "$dir/scheduler.log"
echo ...
grep -m1 -B3 -A3 "transaction $signature" "$dir/scheduler.log"

kill -9 $validator
for _ in $(seq 15); do kill -0 $scheduler 2>/dev/null || break; sleep 1; done
grep "SESSION LOST" "$dir/scheduler.log" || fail "scheduler did not notice the validator was gone"
echo "PASS"
