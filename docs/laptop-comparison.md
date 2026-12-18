# First comparison, on a laptop

**This is not a benchmark.** It ran on one laptop with other programs open, a test validator and
made-up traffic, not mainnet. It shows a direction, nothing more. Fair numbers need a quiet server
with dedicated cores.

Made by running `scripts/compare.sh` in Docker with 8 arm64 cores on an Apple laptop, with Agave
built from source the same way `scripts/docker.sh` builds it. These were the first runs with seeds 201 to 205. Seeds 1 to 3 and 101 to 103 were
used while tuning the scheduler, so they are left out.

- solana-test-validator 4.5.0 (src:889c59a6; feat:426a0837, client:Agave)
- 8 CPUs, Linux 7.0.12-linuxkit aarch64
- 30000 transactions at 3000 a second, 45 signature checks each, tips up to 200000 lamports, seeds from 201

### hot

| Scheduler | Runs | Earned per block, lamports | Against builtin, same round | Rounds won | Transactions per block | Cost units per block | Slots waited, typical / slowest 5% |
|---|---|---|---|---|---|---|---|
| builtin | 5 | 47,052,575 (42,983,737 to 51,593,629) | - | - | 158 (144 to 175) | 17,475,589 (15,904,370 to 19,294,495) | 2 / 2 |
| fifo | 5 | 34,436,302 (32,115,381 to 35,075,938) | -28.7% | 0 of 5 | 160 (149 to 163) | 17,606,938 (16,415,629 to 17,996,885) | 16 / 28 |
| priority | 5 | 48,305,501 (46,320,081 to 48,581,095) | -1.6% | 2 of 5 | 163 (156 to 164) | 17,968,607 (17,179,289 to 18,072,290) | 1 / 2 |

### mix

| Scheduler | Runs | Earned per block, lamports | Against builtin, same round | Rounds won | Transactions per block | Cost units per block | Slots waited, typical / slowest 5% |
|---|---|---|---|---|---|---|---|
| builtin | 5 | 217,327,430 (210,877,156 to 232,757,766) | - | - | 555 (518 to 613) | 61,138,597 (56,975,124 to 67,475,751) | 2 / 2 |
| fifo | 5 | 178,401,107 (170,955,755 to 211,257,502) | -15.4% | 0 of 5 | 578 (549 to 669) | 63,645,757 (60,451,303 to 73,602,484) | 7 / 12 |
| priority | 5 | 227,358,775 (220,322,233 to 243,150,227) | +4.5% | 5 of 5 | 611 (557 to 665) | 67,253,984 (61,346,312 to 73,150,048) | 1 / 2 |

### unrelated

| Scheduler | Runs | Earned per block, lamports | Against builtin, same round | Rounds won | Transactions per block | Cost units per block | Slots waited, typical / slowest 5% |
|---|---|---|---|---|---|---|---|
| builtin | 5 | 140,026,881 (104,387,419 to 149,013,861) | - | - | 567 (386 to 612) | 62,452,092 (42,530,570 to 67,406,629) | 2 / 2 |
| fifo | 5 | 138,693,012 (115,424,600 to 142,434,097) | -2.7% | 2 of 5 | 645 (537 to 662) | 70,959,261 (59,153,082 to 72,892,411) | 5 / 9 |
| priority | 5 | 156,458,494 (131,902,444 to 158,559,617) | +11.1% | 5 of 5 | 657 (523 to 670) | 72,251,460 (57,595,216 to 73,737,586) | 1 / 2 |

Each figure is the middle run, with the lowest and highest in brackets. A round runs every scheduler on the same traffic, one after another, so comparing within a round cancels out slow changes in the machine's speed.
