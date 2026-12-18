# solana-scheduler

A program that runs beside an [Agave](https://github.com/anza-xyz/agave) validator and decides
which transactions go into its blocks, and in what order.

When more transactions arrive than fit in a block, a validator has to choose. Picking the ones
that pay most for the space they use earns the validator more. Running transactions that touch
different accounts side by side fits more in. This program makes those choices for Agave v4.5.

## Results

On a local test validator with more traffic than fits, earnings per block against Agave's
built-in scheduler, comparing runs on the same traffic:

| Traffic | `priority` | `fifo` |
|---|---|---|
| Transfers that share no accounts | +11.1%, more in 5 of 5 rounds | -2.7%, more in 2 of 5 |
| A made-up mix | +4.5%, more in 5 of 5 rounds | -15.4%, more in 0 of 5 |
| Everyone pays one account | -1.6%, more in 2 of 5 rounds | -28.7%, more in 0 of 5 |

**Limits.** This ran on one laptop, in Docker, with other programs open. It is one node with
made-up traffic, not mainnet, where real traffic and other validators change everything. Blocks
were limited by how fast the laptop could run transactions, not by Agave's block limit. So these
numbers show a direction, not what a validator would earn. Full tables, including how long
transactions waited: [docs/laptop-comparison.md](docs/laptop-comparison.md).

`fifo`, first come first served, is there as a floor: it ignores fees, so it should lose. When
everyone pays one account, transactions have to run one at a time, which leaves little room for
better ordering.

Separately, in both orders and all three traffic shapes, 10,000 of 10,000 transfers landed at
1,000 a second with all memory freed and the session intact.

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

With Docker, on Linux or a Mac:

```sh
scripts/docker.sh
```

The first run downloads Agave v4.5.0, or on arm64 builds it from source, which takes about an
hour. On Linux with Agave v4.5.0 installed, `scripts/compare.sh` does the same without Docker.

This sends more traffic than fits, to Agave's built-in scheduler and to both of ours, and writes
tables to `results/summary.md`. Every run gets a fresh validator and the same seeds. Only blocks
made while traffic is arriving count, because given time everything lands and all schedulers earn
the same. A run stops with an error if our scheduler was not the one in charge.

## Test it

```sh
scripts/docker.sh cargo test --workspace
scripts/docker.sh scripts/live-check.sh
```

On macOS `cargo test --workspace` also works without Docker, but skips the shared memory tests.

## Related work

[OliverNChalk/agave-scheduler](https://github.com/OliverNChalk/agave-scheduler) has several
schedulers for an earlier version of this interface.

## Licence

[Apache-2.0](LICENSE).
