//! Decides which transaction runs next, and on which worker.
//!
//! This is plain logic: it never touches shared memory, so it can be tested anywhere.

use {
    crate::locks::{AccountLocks, AccountUse, Address, WorkerId},
    std::{
        cmp::Reverse,
        collections::{BTreeSet, HashMap},
    },
};

/// Ids are handed out in arrival order, so a smaller id arrived earlier.
pub type TxId = u64;

/// How many waiting transactions one pass looks at, which bounds the time a pass can take.
const SCAN_LIMIT: usize = 1024;

/// Keeps some precision when dividing reward by cost.
const PRIORITY_SCALE: u128 = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    /// First come, first served.
    Fifo,
    /// Highest reward per unit of cost first, then first come, first served.
    Priority,
}

#[derive(Debug, Clone, Copy)]
pub struct Config {
    pub order: Order,
    pub workers: usize,
    /// Most transactions kept waiting.
    pub capacity: usize,
    /// Most transactions queued on one worker. Deeper queues keep workers busy, but a better
    /// transaction that arrives later has to wait behind them.
    pub worker_depth: usize,
    /// Stop adding to a worker once its queue costs this much. When a slot ends, queued work
    /// bounces, and a batch that is only partly done is lost, so this bounds the waste.
    pub worker_cost: u64,
}

/// A transaction that passed its checks.
#[derive(Debug, Clone)]
pub struct Transaction {
    pub id: TxId,
    /// Votes always go first: the validator needs them to keep the chain moving.
    pub is_vote: bool,
    /// What the validator earns, in lamports.
    pub reward: u64,
    pub cost: u64,
    pub accounts: Vec<AccountUse>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Landed, or failed for good.
    Done,
    /// Did not run, but can be tried again right away.
    Retry,
    /// Does not fit in this block, so wait for the next one.
    RetryNextSlot,
}

/// Sorts best first, so field order matters.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
struct Rank {
    is_vote: Reverse<bool>,
    priority: Reverse<u64>,
    id: TxId,
}

#[derive(Debug, Default, Clone)]
struct Load {
    transactions: usize,
    cost: u64,
}

#[derive(Debug)]
pub struct Scheduler {
    config: Config,
    transactions: HashMap<TxId, Transaction>,
    /// Best first.
    waiting: BTreeSet<Rank>,
    next_slot: Vec<Rank>,
    running: HashMap<TxId, WorkerId>,
    locks: AccountLocks,
    load: Vec<Load>,
}

impl Scheduler {
    pub fn new(config: Config) -> Self {
        assert!(config.workers > 0 && config.capacity > 0 && config.worker_depth > 0);
        assert!(config.worker_cost > 0);
        Self {
            config,
            transactions: HashMap::new(),
            waiting: BTreeSet::new(),
            next_slot: Vec::new(),
            running: HashMap::new(),
            locks: AccountLocks::default(),
            load: vec![Load::default(); config.workers],
        }
    }

    pub fn waiting(&self) -> usize {
        self.waiting.len() + self.next_slot.len()
    }

    pub fn running(&self) -> usize {
        self.running.len()
    }

    /// Adds a transaction. If we are full, returns the one that was dropped to make room, which
    /// may be the new one.
    #[must_use]
    pub fn insert(&mut self, transaction: Transaction) -> Option<TxId> {
        let rank = self.rank(&transaction);
        let id = transaction.id;
        let mut dropped = None;
        if self.waiting() >= self.config.capacity {
            match self.waiting.last().copied() {
                Some(worst) if rank < worst => {
                    self.waiting.remove(&worst);
                    self.transactions.remove(&worst.id);
                    dropped = Some(worst.id);
                }
                _ => return Some(id),
            }
        }
        let previous = self.transactions.insert(id, transaction);
        assert!(previous.is_none(), "transaction {id} was added twice");
        self.waiting.insert(rank);
        dropped
    }

    /// Picks transactions to run now. `block_space` is the cost still free in the block.
    /// Returns one ordered list per worker.
    pub fn schedule(&mut self, block_space: u64) -> Vec<Vec<TxId>> {
        let mut picked = vec![Vec::new(); self.config.workers];
        let queued: u64 = self.load.iter().map(|load| load.cost).sum();
        let mut space = block_space.saturating_sub(queued);
        let mut passed_over = PassedOver::default();
        let mut started = Vec::new();

        for rank in self.waiting.iter().take(SCAN_LIMIT) {
            if !self.any_worker_has_room() {
                break;
            }
            let transaction = &self.transactions[&rank.id];
            if transaction.cost > space {
                continue;
            }
            let worker = if passed_over.clashes_with(&transaction.accounts) {
                None
            } else {
                self.pick_worker(&transaction.accounts)
            };
            let Some(worker) = worker else {
                passed_over.add(&transaction.accounts);
                continue;
            };

            space -= transaction.cost;
            self.locks.lock(worker, &transaction.accounts);
            self.load[worker].transactions += 1;
            self.load[worker].cost += transaction.cost;
            self.running.insert(rank.id, worker);
            picked[worker].push(rank.id);
            started.push(*rank);
        }

        for rank in started {
            self.waiting.remove(&rank);
        }
        picked
    }

    /// Reports what happened to a transaction returned by [`Self::schedule`].
    pub fn finish(&mut self, id: TxId, outcome: Outcome) {
        let worker = self
            .running
            .remove(&id)
            .expect("finished a transaction that is not running");
        let transaction = &self.transactions[&id];
        self.locks.unlock(worker, &transaction.accounts);
        self.load[worker].transactions -= 1;
        self.load[worker].cost -= transaction.cost;

        let rank = self.rank(transaction);
        match outcome {
            Outcome::Done => {
                self.transactions.remove(&id);
            }
            Outcome::Retry => {
                self.waiting.insert(rank);
            }
            Outcome::RetryNextSlot => self.next_slot.push(rank),
        }
    }

    pub fn start_slot(&mut self) {
        self.waiting.extend(self.next_slot.drain(..));
    }

    /// Drops waiting transactions that arrived before `id` and returns them.
    pub fn expire(&mut self, id: TxId) -> Vec<TxId> {
        let mut expired = Vec::new();
        let mut keep = |rank: &Rank| {
            let fresh = rank.id >= id;
            if !fresh {
                expired.push(rank.id);
            }
            fresh
        };
        self.waiting.retain(&mut keep);
        self.next_slot.retain(&mut keep);
        for id in &expired {
            self.transactions.remove(id);
        }
        expired
    }

    fn rank(&self, transaction: &Transaction) -> Rank {
        let priority = match self.config.order {
            Order::Fifo => 0,
            Order::Priority => {
                let cost = u128::from(transaction.cost.max(1));
                let priority = u128::from(transaction.reward) * PRIORITY_SCALE / cost;
                u64::try_from(priority).unwrap_or(u64::MAX)
            }
        };
        Rank {
            is_vote: Reverse(transaction.is_vote),
            priority: Reverse(priority),
            id: transaction.id,
        }
    }

    fn has_room(&self, worker: WorkerId) -> bool {
        self.load[worker].transactions < self.config.worker_depth
            && self.load[worker].cost < self.config.worker_cost
    }

    fn any_worker_has_room(&self) -> bool {
        (0..self.config.workers).any(|worker| self.has_room(worker))
    }

    /// The least busy worker that can run this without clashing.
    fn pick_worker(&self, accounts: &[AccountUse]) -> Option<WorkerId> {
        (0..self.config.workers)
            .filter(|&worker| self.has_room(worker) && self.locks.can_lock(worker, accounts))
            .min_by_key(|&worker| (self.load[worker].cost, self.load[worker].transactions))
    }
}

/// Accounts wanted by transactions that had to wait. Lower ranked transactions must not take
/// them first, or a better one could wait forever.
#[derive(Default)]
struct PassedOver {
    /// The value is true if the account will be written.
    accounts: HashMap<Address, bool>,
}

impl PassedOver {
    fn clashes_with(&self, accounts: &[AccountUse]) -> bool {
        accounts.iter().any(|account| {
            self.accounts
                .get(&account.address)
                .is_some_and(|writable| *writable || account.writable)
        })
    }

    fn add(&mut self, accounts: &[AccountUse]) {
        for account in accounts {
            *self.accounts.entry(account.address).or_default() |= account.writable;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: Config = Config {
        order: Order::Fifo,
        workers: 2,
        capacity: 100,
        worker_depth: 10,
        worker_cost: u64::MAX,
    };
    const LOTS: u64 = u64::MAX;

    fn read(id: u8) -> AccountUse {
        AccountUse {
            address: [id; 32],
            writable: false,
        }
    }

    fn write(id: u8) -> AccountUse {
        AccountUse {
            address: [id; 32],
            writable: true,
        }
    }

    fn tx(id: TxId, accounts: &[AccountUse]) -> Transaction {
        Transaction {
            id,
            is_vote: false,
            reward: 0,
            cost: 10,
            accounts: accounts.to_vec(),
        }
    }

    fn scheduler(config: Config, transactions: &[Transaction]) -> Scheduler {
        let mut scheduler = Scheduler::new(config);
        for transaction in transactions {
            assert_eq!(scheduler.insert(transaction.clone()), None);
        }
        scheduler
    }

    #[test]
    fn unrelated_transactions_spread_over_workers() {
        let mut scheduler = scheduler(CONFIG, &[tx(1, &[write(1)]), tx(2, &[write(2)])]);
        assert_eq!(scheduler.schedule(LOTS), [vec![1], vec![2]]);
    }

    #[test]
    fn clashing_transactions_stay_on_one_worker_in_arrival_order() {
        let hot: Vec<_> = (1..=3).map(|id| tx(id, &[write(1)])).collect();
        let mut scheduler = scheduler(CONFIG, &hot);
        assert_eq!(scheduler.schedule(LOTS), [vec![1, 2, 3], vec![]]);
    }

    #[test]
    fn later_transactions_do_not_overtake_one_they_clash_with() {
        let mut scheduler = scheduler(
            CONFIG,
            &[
                tx(1, &[write(1)]),
                tx(2, &[write(2)]),
                // Needs both workers' accounts, so it has to wait.
                tx(3, &[write(1), write(2), write(3)]),
                tx(4, &[read(3)]),
                tx(5, &[write(4)]),
            ],
        );
        assert_eq!(scheduler.schedule(LOTS), [vec![1, 5], vec![2]]);

        for id in [1, 2, 5] {
            scheduler.finish(id, Outcome::Done);
        }
        assert_eq!(scheduler.schedule(LOTS), [vec![3, 4], vec![]]);
    }

    #[test]
    fn respects_block_space_including_queued_work() {
        let all: Vec<_> = (1..=5).map(|id| tx(id, &[write(id as u8)])).collect();
        let mut scheduler = scheduler(CONFIG, &all);
        assert_eq!(scheduler.schedule(29), [vec![1], vec![2]]);
        assert_eq!(scheduler.schedule(29), [vec![], vec![]]);
        assert_eq!(scheduler.schedule(30).concat(), [3]);
    }

    #[test]
    fn respects_worker_depth() {
        let config = Config {
            worker_depth: 1,
            ..CONFIG
        };
        let all: Vec<_> = (1..=3).map(|id| tx(id, &[write(id as u8)])).collect();
        let mut scheduler = scheduler(config, &all);
        assert_eq!(scheduler.schedule(LOTS), [vec![1], vec![2]]);
        assert_eq!(scheduler.schedule(LOTS), [vec![], vec![]]);
        scheduler.finish(2, Outcome::Done);
        assert_eq!(scheduler.schedule(LOTS), [vec![], vec![3]]);
    }

    #[test]
    fn queues_few_expensive_transactions_but_never_none() {
        let config = Config {
            workers: 1,
            worker_cost: 25,
            ..CONFIG
        };
        let mut scheduler = scheduler(
            config,
            &[
                paying(1, 0, 1000, &[write(1)]),
                tx(2, &[write(2)]),
                tx(3, &[write(3)]),
                tx(4, &[write(4)]),
                tx(5, &[write(5)]),
            ],
        );
        assert_eq!(scheduler.schedule(LOTS), [vec![1]]);
        scheduler.finish(1, Outcome::Done);
        assert_eq!(scheduler.schedule(LOTS), [vec![2, 3, 4]]);
    }

    #[test]
    fn retries_keep_their_place_and_full_blocks_wait_for_the_next_slot() {
        let hot: Vec<_> = (1..=3).map(|id| tx(id, &[write(1)])).collect();
        let mut scheduler = scheduler(CONFIG, &hot);
        scheduler.schedule(LOTS);
        scheduler.finish(1, Outcome::RetryNextSlot);
        scheduler.finish(2, Outcome::Retry);
        scheduler.finish(3, Outcome::Done);
        assert_eq!(scheduler.schedule(LOTS), [vec![2], vec![]]);
        scheduler.finish(2, Outcome::Done);

        assert_eq!(scheduler.schedule(LOTS), [vec![], vec![]]);
        scheduler.start_slot();
        assert_eq!(scheduler.schedule(LOTS), [vec![1], vec![]]);
        scheduler.finish(1, Outcome::Done);
        assert_eq!((scheduler.waiting(), scheduler.running()), (0, 0));
        assert!(scheduler.locks.is_empty());
    }

    #[test]
    fn drops_the_newest_when_full() {
        let config = Config {
            capacity: 1,
            ..CONFIG
        };
        let mut scheduler = scheduler(config, &[tx(1, &[write(1)])]);
        assert_eq!(scheduler.insert(tx(2, &[write(2)])), Some(2));
        assert_eq!(scheduler.schedule(LOTS).concat(), [1]);
    }

    #[test]
    fn expires_old_transactions_but_not_running_ones() {
        let all: Vec<_> = (1..=4).map(|id| tx(id, &[write(1)])).collect();
        let mut scheduler = scheduler(CONFIG, &all);
        assert_eq!(scheduler.schedule(20).concat(), [1, 2]);
        scheduler.finish(2, Outcome::RetryNextSlot);

        assert_eq!(scheduler.expire(4), [3, 2]);
        assert_eq!((scheduler.waiting(), scheduler.running()), (1, 1));
        scheduler.finish(1, Outcome::Done);
        assert_eq!(scheduler.schedule(LOTS).concat(), [4]);
    }

    const PRIORITY: Config = Config {
        order: Order::Priority,
        ..CONFIG
    };

    fn paying(id: TxId, reward: u64, cost: u64, accounts: &[AccountUse]) -> Transaction {
        Transaction {
            reward,
            cost,
            ..tx(id, accounts)
        }
    }

    #[test]
    fn higher_payers_go_first_when_they_compete() {
        let mut scheduler = scheduler(
            PRIORITY,
            &[
                paying(1, 100, 10, &[write(1)]),
                paying(2, 300, 10, &[write(1)]),
                // Pays the most in total, but the least per unit of cost.
                paying(3, 400, 100, &[write(1)]),
                paying(4, 300, 10, &[write(1)]),
            ],
        );
        assert_eq!(scheduler.schedule(LOTS), [vec![2, 4, 1, 3], vec![]]);
    }

    #[test]
    fn a_better_transaction_is_not_starved_by_worse_ones() {
        let mut scheduler = scheduler(
            PRIORITY,
            &[
                paying(1, 900, 10, &[write(1)]),
                paying(2, 800, 10, &[write(2)]),
                paying(3, 700, 10, &[write(1), write(2)]),
                paying(4, 10, 10, &[write(1)]),
            ],
        );
        assert_eq!(scheduler.schedule(LOTS), [vec![1], vec![2]]);
        scheduler.finish(1, Outcome::Done);
        // 3 can now run behind 2, and 4 may only follow it.
        assert_eq!(scheduler.schedule(LOTS), [vec![], vec![3, 4]]);
    }

    #[test]
    fn votes_go_first() {
        for config in [CONFIG, PRIORITY] {
            let vote = Transaction {
                is_vote: true,
                ..tx(2, &[write(1)])
            };
            let mut scheduler = scheduler(config, &[paying(1, 900, 10, &[write(1)]), vote]);
            assert_eq!(scheduler.schedule(LOTS), [vec![2, 1], vec![]]);
        }
    }

    #[test]
    fn drops_the_lowest_payer_when_full() {
        let config = Config {
            capacity: 2,
            ..PRIORITY
        };
        let mut scheduler = scheduler(
            config,
            &[
                paying(1, 100, 10, &[write(1)]),
                paying(2, 200, 10, &[write(2)]),
            ],
        );
        assert_eq!(scheduler.insert(paying(3, 300, 10, &[write(3)])), Some(1));
        assert_eq!(scheduler.insert(paying(4, 50, 10, &[write(4)])), Some(4));
        assert_eq!(scheduler.schedule(LOTS), [vec![3], vec![2]]);
    }

    /// Small and repeatable, so a failure can be replayed from its seed.
    struct Random(u64);

    impl Random {
        fn below(&mut self, limit: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % limit
        }
    }

    #[test]
    fn random_load_never_overlaps_and_always_finishes() {
        for seed in 1..=20 {
            let mut random = Random(seed);
            let order = if seed % 2 == 0 {
                Order::Fifo
            } else {
                Order::Priority
            };
            let config = Config {
                order,
                workers: 4,
                capacity: 10_000,
                worker_depth: 5,
                worker_cost: 45,
            };
            let mut scheduler = Scheduler::new(config);
            let mut accounts = HashMap::new();
            let mut running: Vec<(TxId, WorkerId)> = Vec::new();
            let mut done = 0;
            let total = 300;

            for id in 0..total {
                let mut used: Vec<AccountUse> = Vec::new();
                for _ in 0..=random.below(3) {
                    let address = [random.below(12) as u8; 32];
                    if used.iter().all(|account| account.address != address) {
                        let writable = random.below(2) == 0;
                        used.push(AccountUse { address, writable });
                    }
                }
                accounts.insert(id, used.clone());
                let reward = random.below(1000);
                assert_eq!(scheduler.insert(paying(id, reward, 10, &used)), None);
            }

            let mut rounds = 0;
            while done < total {
                rounds += 1;
                assert!(rounds < 100_000, "stuck with seed {seed}");

                for (worker, ids) in scheduler.schedule(LOTS).into_iter().enumerate() {
                    running.extend(ids.into_iter().map(|id| (id, worker)));
                }
                for (i, (a, worker_a)) in running.iter().enumerate() {
                    for (b, worker_b) in &running[i + 1..] {
                        let clash = accounts[a].iter().any(|x| {
                            accounts[b]
                                .iter()
                                .any(|y| x.address == y.address && (x.writable || y.writable))
                        });
                        assert!(!clash || worker_a == worker_b, "overlap with seed {seed}");
                    }
                }

                let index = random.below(running.len() as u64) as usize;
                let (id, _) = running.swap_remove(index);
                let outcome = match random.below(4) {
                    0 => Outcome::Retry,
                    1 => Outcome::RetryNextSlot,
                    _ => Outcome::Done,
                };
                done += u64::from(outcome == Outcome::Done);
                scheduler.finish(id, outcome);
                scheduler.start_slot();
            }
            assert!(scheduler.locks.is_empty());
        }
    }
}
