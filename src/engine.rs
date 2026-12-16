//! The main loop: receive, check, choose, execute, free.

use {
    crate::{
        scheduler::{Config, Outcome, Scheduler, Transaction, TxId},
        shm::{Checked, Executed, MAX_CHECK_BATCH, MAX_EXECUTE_BATCH, Session},
        transaction,
    },
    agave_scheduler_bindings::{
        LEADER_READY, ProgressMessage,
        worker_message_types::{
            CheckResponse, age_nonce_check_flags, execution_statuses, fee_payer_balance_flags,
            not_included_reasons, parsing_and_sanitization_flags, resolve_flags,
            scheduling_details_flags, status_cache_check_flags,
        },
    },
    anyhow::{Result, bail, ensure},
    std::{
        collections::{HashMap, VecDeque},
        time::{Duration, Instant},
    },
};

/// Agave sends progress every few milliseconds and has no "disconnected" message,
/// so a long silence is the only sign that it dropped us.
const SILENCE_LIMIT: Duration = Duration::from_secs(5);

/// Bounds how long one step spends receiving, so that execution is never left waiting.
const RECEIVE_LIMIT: usize = 1024;

/// A transaction's blockhash is only valid for 150 slots.
const MAX_AGE_SLOTS: u64 = 150;

/// Running totals since the start.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub received: u64,
    /// Failed a check, such as being too old or already processed.
    pub rejected: u64,
    /// Dropped because we were full.
    pub evicted: u64,
    pub expired: u64,
    /// Included in a block, whether or not the transaction itself succeeded.
    pub landed: u64,
    /// The part of `landed` that failed but still paid its fee.
    pub landed_failed: u64,
    pub retried: u64,
    /// Executed but refused for good.
    pub dropped: u64,
    /// What the validator should earn from `landed`, in lamports.
    pub reward: u64,
    /// Cost units used by `landed`.
    pub cost: u64,
}

pub struct Engine {
    session: Session,
    scheduler: Scheduler,
    capacity: usize,
    unchecked: VecDeque<TxId>,
    in_check: usize,
    details: HashMap<TxId, Details>,
    progress: Option<ProgressMessage>,
    /// Cost that landed since the last progress message, so is not in its numbers yet.
    landed_cost: u64,
    /// Agave said the block is closed, which its last progress message did not know yet. Sending
    /// more before the next message would only bounce.
    block_closed: bool,
    last_heard: Instant,
    /// The first id that could have arrived in each recent slot, oldest first.
    slot_starts: VecDeque<(u64, TxId)>,
    next_id: TxId,
    stats: Stats,
    log_transactions: bool,
}

#[derive(Debug, Clone, Copy)]
struct Details {
    is_vote: bool,
    reward: u64,
}

impl Engine {
    pub fn new(session: Session, config: Config, log_transactions: bool) -> Result<Self> {
        ensure!(
            session.workers() == config.workers,
            "the session has {} workers, not {}",
            session.workers(),
            config.workers
        );
        Ok(Self {
            session,
            scheduler: Scheduler::new(config),
            capacity: config.capacity,
            unchecked: VecDeque::new(),
            in_check: 0,
            details: HashMap::new(),
            progress: None,
            landed_cost: 0,
            block_closed: false,
            last_heard: Instant::now(),
            slot_starts: VecDeque::new(),
            next_id: 0,
            stats: Stats::default(),
            log_transactions,
        })
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    pub fn progress(&self) -> Option<&ProgressMessage> {
        self.progress.as_ref()
    }

    pub fn waiting(&self) -> usize {
        self.unchecked.len() + self.in_check + self.scheduler.waiting()
    }

    pub fn running(&self) -> usize {
        self.scheduler.running()
    }

    /// Transactions whose shared memory is not freed yet.
    pub fn held(&self) -> usize {
        self.session.held()
    }

    /// Does whatever can be done now. Returns false if there was nothing to do.
    pub fn step(&mut self) -> Result<bool> {
        let mut busy = self.read_progress()?;
        busy |= self.read_executed()?;
        busy |= self.read_checked()?;
        busy |= self.receive();
        busy |= self.send_checks();
        busy |= self.send_work();
        Ok(busy)
    }

    fn read_progress(&mut self) -> Result<bool> {
        let mut busy = false;
        while let Some(progress) = self.session.next_progress() {
            busy = true;
            self.last_heard = Instant::now();
            self.landed_cost = 0;
            self.block_closed = false;
            let slot = progress.current_slot;
            let previous = self.progress.replace(progress);
            if previous.is_none_or(|previous| previous.current_slot != slot) {
                self.start_slot(slot);
            }
        }
        if self.last_heard.elapsed() > SILENCE_LIMIT {
            bail!(
                "SESSION LOST: no progress from Agave for {SILENCE_LIMIT:?}. \
                 It has stopped or gone back to its built-in scheduler."
            );
        }
        Ok(busy)
    }

    fn start_slot(&mut self, slot: u64) {
        self.scheduler.start_slot();
        self.slot_starts.push_back((slot, self.next_id));
        // Everything before the second entry arrived in the first entry's slot or earlier.
        while let Some(&(next_slot, first_id)) = self.slot_starts.get(1)
            && next_slot + MAX_AGE_SLOTS <= slot
        {
            self.slot_starts.pop_front();
            for id in self.scheduler.expire(first_id) {
                self.stats.expired += 1;
                self.forget(id);
            }
        }
    }

    fn receive(&mut self) -> bool {
        for count in 0..RECEIVE_LIMIT {
            let Some(incoming) = self.session.next_transaction() else {
                return count > 0;
            };
            self.next_id = incoming.id + 1;
            self.stats.received += 1;
            if self.log_transactions && !incoming.is_vote {
                self.log("received", incoming.id);
            }
            if self.unchecked.len() >= self.capacity && !incoming.is_vote {
                self.stats.evicted += 1;
                self.session.free(incoming.id);
                continue;
            }
            let details = Details {
                is_vote: incoming.is_vote,
                reward: 0,
            };
            self.details.insert(incoming.id, details);
            if incoming.is_vote {
                self.unchecked.push_front(incoming.id);
            } else {
                self.unchecked.push_back(incoming.id);
            }
        }
        true
    }

    fn send_checks(&mut self) -> bool {
        let mut busy = false;
        while !self.unchecked.is_empty() {
            let size = self.unchecked.len().min(MAX_CHECK_BATCH);
            let batch = &self.unchecked.make_contiguous()[..size];
            if !self.session.send_check(batch) {
                break;
            }
            self.unchecked.drain(..size);
            self.in_check += size;
            busy = true;
        }
        busy
    }

    fn read_checked(&mut self) -> Result<bool> {
        let mut busy = false;
        while let Some(batch) = self.session.next_checked()? {
            busy = true;
            self.in_check -= batch.len();
            for checked in batch {
                self.on_checked(checked);
            }
        }
        Ok(busy)
    }

    fn on_checked(&mut self, checked: Checked) {
        let Checked {
            id,
            response,
            looked_up,
        } = checked;
        let accounts = if passed(&response) {
            transaction::accounts(self.session.bytes(id), &looked_up)
        } else {
            None
        };
        let Some(accounts) = accounts else {
            self.stats.rejected += 1;
            self.forget(id);
            return;
        };

        // Half of the base fee is burned. The validator keeps the rest.
        let burned = response.transaction_fee / 2;
        let reward =
            (response.transaction_fee - burned).saturating_add(response.prioritization_fee);
        let details = self.details.get_mut(&id).expect("unknown transaction");
        details.reward = reward;
        let dropped = self.scheduler.insert(Transaction {
            id,
            is_vote: details.is_vote,
            reward,
            cost: response.estimated_cost_units,
            accounts,
        });
        if let Some(dropped) = dropped {
            self.stats.evicted += 1;
            self.forget(dropped);
        }
    }

    fn send_work(&mut self) -> bool {
        let Some(progress) = self.progress else {
            return false;
        };
        if progress.leader_state != LEADER_READY || self.block_closed {
            return false;
        }
        let space = progress
            .remaining_cost_units
            .saturating_sub(self.landed_cost);
        let mut busy = false;
        for (worker, ids) in self.scheduler.schedule(space).into_iter().enumerate() {
            let mut batches = ids.chunks(MAX_EXECUTE_BATCH);
            for batch in batches.by_ref() {
                if self
                    .session
                    .send_execute(worker, batch, progress.current_slot)
                {
                    busy = true;
                    continue;
                }
                // Later batches must not run first, so give back all that is left.
                for id in batch.iter().chain(batches.by_ref().flatten()) {
                    self.scheduler.finish(*id, Outcome::Retry);
                }
                break;
            }
        }
        busy
    }

    fn read_executed(&mut self) -> Result<bool> {
        let mut busy = false;
        for worker in 0..self.session.workers() {
            while let Some(batch) = self.session.next_executed(worker)? {
                busy = true;
                for executed in batch {
                    self.on_executed(executed);
                }
            }
        }
        Ok(busy)
    }

    fn on_executed(&mut self, executed: Executed) {
        let id = executed.id;
        let Some(response) = executed.response else {
            self.block_closed = true;
            self.stats.retried += 1;
            self.scheduler.finish(id, Outcome::Retry);
            return;
        };
        if response.not_included_reason == not_included_reasons::BANK_NOT_AVAILABLE {
            self.block_closed = true;
        }

        let outcome = outcome(response.not_included_reason);
        self.scheduler.finish(id, outcome);
        if outcome != Outcome::Done {
            self.stats.retried += 1;
            return;
        }

        let details = self.details[&id];
        let landed = response.not_included_reason == not_included_reasons::NONE;
        if landed {
            self.stats.landed += 1;
            self.stats.landed_failed +=
                u64::from(response.execution_status == execution_statuses::FAILED);
            self.stats.reward += details.reward;
            self.stats.cost += response.cost_units;
            self.landed_cost += response.cost_units;
        } else {
            self.stats.dropped += 1;
        }
        if self.log_transactions && !details.is_vote {
            self.log(if landed { "landed" } else { "dropped" }, id);
        }
        self.forget(id);
    }

    fn forget(&mut self, id: TxId) {
        self.details.remove(&id);
        self.session.free(id);
    }

    fn log(&self, what: &str, id: TxId) {
        let signature = transaction::first_signature(self.session.bytes(id));
        println!("{what} {}", signature.as_deref().unwrap_or("malformed"));
    }
}

/// True if every check we asked for was done and came back clean.
fn passed(response: &CheckResponse) -> bool {
    let clean = |flags: u8, performed: u8, bad: u8| flags & performed != 0 && flags & bad == 0;
    response.parsing_and_sanitization_flags & parsing_and_sanitization_flags::FAILED == 0
        && clean(
            response.resolve_flags,
            resolve_flags::PERFORMED,
            resolve_flags::FAILED,
        )
        && clean(
            response.scheduling_details_flags,
            scheduling_details_flags::PERFORMED,
            scheduling_details_flags::FAILED,
        )
        && clean(
            response.status_cache_check_flags,
            status_cache_check_flags::PERFORMED,
            status_cache_check_flags::ALREADY_PROCESSED,
        )
        && clean(
            response.age_nonce_check_flags,
            age_nonce_check_flags::PERFORMED,
            age_nonce_check_flags::TOO_OLD
                | age_nonce_check_flags::INVALID_NONCE
                | age_nonce_check_flags::UNSUPPORTED_VERSION,
        )
        && clean(
            response.fee_payer_balance_flags,
            fee_payer_balance_flags::PERFORMED,
            0,
        )
        && response.fee_payer_balance
            >= response
                .transaction_fee
                .saturating_add(response.prioritization_fee)
}

fn outcome(not_included_reason: u8) -> Outcome {
    match not_included_reason {
        not_included_reasons::BANK_NOT_AVAILABLE | not_included_reasons::ACCOUNT_IN_USE => {
            Outcome::Retry
        }
        not_included_reasons::WOULD_EXCEED_MAX_BLOCK_COST_LIMIT
        | not_included_reasons::WOULD_EXCEED_MAX_ACCOUNT_COST_LIMIT
        | not_included_reasons::WOULD_EXCEED_MAX_VOTE_COST_LIMIT
        | not_included_reasons::WOULD_EXCEED_ACCOUNT_DATA_BLOCK_LIMIT
        | not_included_reasons::WOULD_EXCEED_ACCOUNT_DATA_TOTAL_LIMIT => Outcome::RetryNextSlot,
        _ => Outcome::Done,
    }
}
