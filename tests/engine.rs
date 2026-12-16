// macOS cannot create the shared queues.
#![cfg(target_os = "linux")]

mod support;

use {
    agave_scheduler_bindings::{
        LEADER_READY, LEADER_STARTING, NOT_LEADER,
        worker_message_types::{
            age_nonce_check_flags, not_included_reasons, resolve_flags, status_cache_check_flags,
        },
    },
    solana_scheduler::{
        engine::Engine,
        scheduler::{Config, Order},
    },
    std::{collections::HashMap, time::Duration},
    support::{FakeAgave, Transfer, Verdict},
};

const SPACE: u64 = 60_000_000;
const CONFIG: Config = Config {
    order: Order::Fifo,
    workers: 2,
    capacity: 10_000,
    worker_depth: 128,
    worker_cost: u64::MAX,
};

fn start(config: Config) -> (FakeAgave, Engine) {
    let (agave, session) = FakeAgave::start(config.workers);
    (agave, Engine::new(session, config, false).unwrap())
}

/// Receives and checks everything already sent, then hands out work.
fn settle(agave: &mut FakeAgave, engine: &mut Engine) {
    loop {
        let busy = engine.step().unwrap();
        let checked = !agave.answer_checks(|_, _| {}).is_empty();
        if !busy && !checked {
            break;
        }
    }
    agave.collect_work();
}

fn queued(agave: &FakeAgave, worker: usize) -> Vec<u64> {
    agave.queued[worker]
        .iter()
        .flat_map(|message| agave.transfers(worker, message))
        .map(|transfer| transfer.number)
        .collect()
}

#[test]
fn only_sends_work_while_the_block_is_open() {
    let (mut agave, mut engine) = start(CONFIG);
    agave.send(Transfer::new(1, 1, 2), false);
    for state in [NOT_LEADER, LEADER_STARTING] {
        agave.progress(1, state, SPACE);
        settle(&mut agave, &mut engine);
        assert_eq!((engine.waiting(), engine.running()), (1, 0));
    }

    agave.progress(1, LEADER_READY, SPACE);
    settle(&mut agave, &mut engine);
    assert_eq!(queued(&agave, 0), [1]);
    assert_eq!(agave.queued[0][0].max_working_slot, 1);

    agave.run_next(0, |_| Verdict::LANDED);
    settle(&mut agave, &mut engine);
    let stats = engine.stats();
    assert_eq!((stats.landed, stats.reward, stats.cost), (1, 2500, 1000));
    assert_eq!(engine.held(), 0);
}

#[test]
fn checks_are_sent_in_batches_agave_can_answer() {
    let (mut agave, mut engine) = start(CONFIG);
    for number in 0..100 {
        agave.send(Transfer::new(number, 1, 2), false);
    }
    engine.step().unwrap();
    assert_eq!(agave.answer_checks(|_, _| {}), [42, 42, 16]);
}

#[test]
fn drops_transactions_that_fail_a_check() {
    let (mut agave, mut engine) = start(CONFIG);
    for number in 0..6 {
        agave.send(Transfer::new(number, 1, 2), false);
    }
    agave.progress(1, LEADER_READY, SPACE);
    engine.step().unwrap();
    agave.answer_checks(|transfer, response| match transfer.number {
        0 => response.parsing_and_sanitization_flags = 1,
        1 => response.status_cache_check_flags |= status_cache_check_flags::ALREADY_PROCESSED,
        2 => response.age_nonce_check_flags |= age_nonce_check_flags::TOO_OLD,
        3 => response.resolve_flags |= resolve_flags::FAILED,
        4 => response.fee_payer_balance = 4999,
        _ => {}
    });
    settle(&mut agave, &mut engine);
    assert_eq!(engine.stats().rejected, 5);
    assert_eq!(engine.held(), 1);
    assert_eq!(queued(&agave, 0), [5]);
}

#[test]
fn higher_payers_and_votes_go_first() {
    let (mut agave, mut engine) = start(Config {
        order: Order::Priority,
        ..CONFIG
    });
    for (number, priority_fee) in [(1, 10), (2, 5_000), (3, 100)] {
        let transfer = Transfer {
            priority_fee,
            ..Transfer::new(number, 1, 2)
        };
        agave.send(transfer, false);
    }
    agave.send(Transfer::new(4, 1, 2), true);
    settle(&mut agave, &mut engine);
    agave.progress(1, LEADER_READY, SPACE);
    settle(&mut agave, &mut engine);
    assert_eq!(queued(&agave, 0), [4, 2, 3, 1]);
}

#[test]
fn accounts_from_lookup_tables_are_locked_too() {
    let (mut agave, mut engine) = start(CONFIG);
    for number in 1..=2 {
        let key = number as u8 * 10;
        let transfer = Transfer {
            looked_up: true,
            ..Transfer::new(number, key, key + 1)
        };
        agave.send(transfer, false);
    }
    agave.progress(1, LEADER_READY, SPACE);
    settle(&mut agave, &mut engine);
    assert_eq!(queued(&agave, 0), [1, 2]);
}

#[test]
fn full_blocks_wait_for_the_next_slot() {
    let (mut agave, mut engine) = start(CONFIG);
    agave.send(Transfer::new(1, 1, 2), false);
    agave.progress(1, LEADER_READY, SPACE);
    settle(&mut agave, &mut engine);
    agave.run_next(0, |_| Verdict {
        reason: not_included_reasons::WOULD_EXCEED_MAX_BLOCK_COST_LIMIT,
        slot: 1,
    });
    settle(&mut agave, &mut engine);
    assert_eq!((engine.waiting(), engine.running()), (1, 0));

    // Agave may also skip a batch because its slot has passed.
    agave.progress(2, LEADER_READY, SPACE);
    settle(&mut agave, &mut engine);
    agave.skip_next(0);
    settle(&mut agave, &mut engine);
    agave.progress(3, LEADER_READY, SPACE);
    settle(&mut agave, &mut engine);
    assert_eq!(queued(&agave, 0), [1]);
    assert_eq!(engine.stats().retried, 2);
}

#[test]
fn does_not_resend_to_a_closed_block() {
    let no_block = Verdict {
        reason: not_included_reasons::BANK_NOT_AVAILABLE,
        slot: 0,
    };
    for reported_late in [true, false] {
        let (mut agave, mut engine) = start(CONFIG);
        agave.send(Transfer::new(1, 1, 2), false);
        agave.progress(1, LEADER_READY, SPACE);
        settle(&mut agave, &mut engine);
        if reported_late {
            agave.skip_next(0);
        } else {
            agave.run_next(0, |_| no_block);
        }
        settle(&mut agave, &mut engine);
        assert!(
            queued(&agave, 0).is_empty(),
            "resent without fresh progress"
        );

        agave.progress(2, LEADER_READY, SPACE);
        settle(&mut agave, &mut engine);
        assert_eq!(queued(&agave, 0), [1]);
    }
}

#[test]
fn never_sends_more_than_fits_in_the_block() {
    let (mut agave, mut engine) = start(CONFIG);
    for number in 0..10 {
        agave.send(Transfer::new(number, 1, 2), false);
    }
    agave.progress(1, LEADER_READY, 3500);
    settle(&mut agave, &mut engine);
    assert_eq!(queued(&agave, 0).len(), 3);

    // Landed work still counts until Agave's next progress message includes it.
    while agave.run_next(0, |_| Verdict::LANDED).is_some() {}
    settle(&mut agave, &mut engine);
    assert_eq!(queued(&agave, 0).len(), 0);
}

#[test]
fn old_transactions_expire() {
    let (mut agave, mut engine) = start(CONFIG);
    agave.progress(1, NOT_LEADER, 0);
    agave.send(Transfer::new(1, 1, 2), false);
    settle(&mut agave, &mut engine);
    for slot in 2..=151 {
        agave.progress(slot, NOT_LEADER, 0);
        settle(&mut agave, &mut engine);
    }
    assert_eq!(engine.held(), 1);
    agave.progress(152, NOT_LEADER, 0);
    settle(&mut agave, &mut engine);
    assert_eq!((engine.held(), engine.stats().expired), (0, 1));
}

#[test]
fn a_silent_agave_is_an_error() {
    let (_agave, mut engine) = start(CONFIG);
    engine.step().unwrap();
    std::thread::sleep(Duration::from_millis(5100));
    let error = engine.step().unwrap_err().to_string();
    assert!(error.contains("SESSION LOST"), "{error}");
}

/// Small and repeatable.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % limit
    }
}

fn assert_workers_never_share_accounts(agave: &FakeAgave) {
    // Both accounts of a transfer are writable.
    let mut users: HashMap<u8, usize> = HashMap::new();
    for (worker, queue) in agave.queued.iter().enumerate() {
        for transfer in queue.iter().flat_map(|m| agave.transfers(worker, m)) {
            for account in [transfer.from, transfer.to] {
                let user = *users.entry(account).or_insert(worker);
                assert_eq!(user, worker, "account {account} is on two workers");
            }
        }
    }
}

#[test]
fn random_traffic_all_lands_without_overlap_or_leaks() {
    const TOTAL: u64 = 10_000;
    for order in [Order::Fifo, Order::Priority] {
        let config = Config {
            order,
            workers: 4,
            capacity: 20_000,
            worker_depth: 100,
            worker_cost: 20_000,
        };
        let (mut agave, mut engine) = start(config);
        let mut random = Random(7);
        let (mut sent, mut slot, mut steps) = (0, 1, 0);
        let mut landed = vec![0u8; TOTAL as usize];

        while engine.stats().landed < TOTAL {
            steps += 1;
            assert!(steps < 500_000, "stuck: {:?}", engine.stats());
            for _ in 0..random.below(50).min(TOTAL - sent) {
                let from = 1 + random.below(60) as u8;
                let to = 100 + random.below(60) as u8;
                let transfer = Transfer {
                    priority_fee: random.below(100_000),
                    ..Transfer::new(sent, from, to)
                };
                agave.send(transfer, false);
                sent += 1;
            }
            if steps % 20 == 0 {
                slot += 1;
            }
            let state = if steps % 20 < 2 {
                LEADER_STARTING
            } else {
                LEADER_READY
            };
            agave.progress(slot, state, SPACE);
            engine.step().unwrap();
            agave.answer_checks(|_, _| {});
            agave.collect_work();
            assert_workers_never_share_accounts(&agave);

            for worker in 0..4 {
                if random.below(2) == 0 {
                    continue;
                }
                agave.run_next(worker, |transfer| {
                    let reason = match random.below(20) {
                        0 => not_included_reasons::ACCOUNT_IN_USE,
                        1 => not_included_reasons::BANK_NOT_AVAILABLE,
                        2 => not_included_reasons::WOULD_EXCEED_MAX_ACCOUNT_COST_LIMIT,
                        _ => {
                            landed[transfer.number as usize] += 1;
                            not_included_reasons::NONE
                        }
                    };
                    Verdict { reason, slot }
                });
            }
        }
        assert!(landed.iter().all(|&times| times == 1));
        assert_eq!(
            (engine.held(), engine.waiting(), engine.running()),
            (0, 0, 0)
        );
        assert!(engine.stats().retried > 0);
    }
}
