# solana-scheduler

A program that runs beside an [Agave](https://github.com/anza-xyz/agave) validator and decides
which transactions go into its blocks, and in what order.

**Status: works on a local Agave v4.5.0 test validator.** In both orders and all three traffic
shapes below, 10,000 of 10,000 transfers landed at 1,000 a second, with all memory freed and the
session intact. That is one node with made-up traffic, not mainnet.

In a [first comparison on a laptop](docs/laptop-comparison.md), with more traffic than fits, the
`priority` order earned more per block than Agave's built-in scheduler in all 5 rounds of unrelated
transfers (+11%) and of mixed traffic (+4.5%), and about the same when everyone pays one account
(-1.6%, 2 of 5 rounds won). A laptop is a noisy place to measure, so treat these as a direction,
not a result.

## How it works

Agave v4.5 can hand block building to an outside program through queues in shared memory:

```text
            incoming transactions, slot progress
   Agave ------------------------------------------> scheduler
     ^                                                  |
     |   1. check these  (valid? fee? cost? accounts?)  |
     +--------------------------------------------------+
     |   2. run these    (one queue per worker)         |
     +--------------------------------------------------+
```

1. Each transaction is checked by Agave, which reports its fee, cost and accounts.
2. Good ones wait in order: `priority` (most reward per unit of cost first) or `fifo` (first
   come, first served). Votes always go first.
3. While the validator is building a block, the best ones that fit are handed to workers.
4. Anything that did not fit, or ran too late, is tried again. The rest is freed.

Two transactions that clash, meaning one writes an account the other uses, never run on
different workers at the same time. They may queue on the same worker, which runs them in order.
A transaction that has to wait also holds its accounts against lower ranked ones, so it cannot
be starved.

| File | What it does |
|---|---|
| `src/scheduler.rs` | picks what runs next and where |
| `src/locks.rs` | tracks which worker uses which account |
| `src/engine.rs` | the main loop |
| `src/shm.rs` | all access to shared memory |
| `src/transaction.rs` | reads the accounts out of a transaction |

## Run it

It needs Linux and Agave **v4.5.0** exactly, because Agave refuses other versions.

```sh
solana-test-validator --enable-scheduler-bindings
cargo run --release -- test-ledger/scheduler_bindings.ipc --order priority
```

If Agave stops talking to it, the program exits with `SESSION LOST`. Agave then builds blocks
with its own scheduler, so treat any measurement after that message as invalid.

`scripts/live-check.sh` starts a validator, lands 10,000 transfers and checks the result.

## Make some traffic

`load` sends repeatable transfers to a local test validator and reports what its blocks held. The
same `--seed` always gives the same traffic.

```sh
cargo run --release -p load -- --funder mint.json --shape mix --count 50000 --rate 10000
```

| Shape | Traffic |
|---|---|
| `unrelated` | transfers that share no accounts |
| `hot` | everyone pays one account |
| `mix` | some popular accounts and a few high bids, in made-up shares |

## Compare schedulers

```sh
scripts/compare.sh
```

This sends more traffic than fits, to Agave's built-in scheduler and to both of ours, and writes
tables to `results/summary.md`. Every run gets a fresh validator and the same seeds. Only blocks
made while traffic is arriving count, because given time everything lands and all schedulers earn
the same. A run stops with an error if our scheduler was not the one in charge.

## Test it

```sh
docker build --platform linux/amd64 -t solana-scheduler-dev .
docker run --rm --platform linux/amd64 -v "$PWD":/work solana-scheduler-dev cargo test --workspace
```

On macOS `cargo test --workspace` works too, but skips the shared memory tests. On
Apple silicon the released validator does not run in Docker: it needs `io_uring`, which the x86
emulation lacks. Building Agave v4.5.0 from source in an arm64 container does work.

## Related work

[OliverNChalk/agave-scheduler](https://github.com/OliverNChalk/agave-scheduler) has several
schedulers for an earlier version of this interface.
