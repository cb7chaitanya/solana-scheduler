//! Tracks which worker is using which account.
//!
//! One worker runs its transactions one after another, so clashing transactions may share a
//! worker. They may never be on two workers at once.

use std::collections::HashMap;

pub type Address = [u8; 32];
pub type WorkerId = usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountUse {
    pub address: Address,
    pub writable: bool,
}

#[derive(Debug)]
struct Holder {
    worker: WorkerId,
    reads: u32,
    writes: u32,
}

#[derive(Debug, Default)]
pub struct AccountLocks {
    holders: HashMap<Address, Vec<Holder>>,
}

impl AccountLocks {
    /// True if `worker` can take these accounts without clashing with another worker.
    pub fn can_lock(&self, worker: WorkerId, accounts: &[AccountUse]) -> bool {
        accounts.iter().all(|account| {
            self.holders
                .get(&account.address)
                .into_iter()
                .flatten()
                .all(|holder| holder.worker == worker || !(account.writable || holder.writes > 0))
        })
    }

    pub fn lock(&mut self, worker: WorkerId, accounts: &[AccountUse]) {
        debug_assert!(self.can_lock(worker, accounts));
        for account in accounts {
            let holders = self.holders.entry(account.address).or_default();
            let index = holders
                .iter()
                .position(|holder| holder.worker == worker)
                .unwrap_or_else(|| {
                    holders.push(Holder {
                        worker,
                        reads: 0,
                        writes: 0,
                    });
                    holders.len() - 1
                });
            if account.writable {
                holders[index].writes += 1;
            } else {
                holders[index].reads += 1;
            }
        }
    }

    /// `accounts` must be exactly what was passed to [`Self::lock`] for this worker.
    pub fn unlock(&mut self, worker: WorkerId, accounts: &[AccountUse]) {
        for account in accounts {
            let holders = self
                .holders
                .get_mut(&account.address)
                .expect("account is not locked");
            let index = holders
                .iter()
                .position(|holder| holder.worker == worker)
                .expect("account is locked by another worker");
            let holder = &mut holders[index];
            if account.writable {
                holder.writes -= 1;
            } else {
                holder.reads -= 1;
            }
            if holder.reads == 0 && holder.writes == 0 {
                holders.swap_remove(index);
            }
            if holders.is_empty() {
                self.holders.remove(&account.address);
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.holders.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn workers_can_share_reads_but_not_writes() {
        let mut locks = AccountLocks::default();
        locks.lock(0, &[read(1), write(2)]);

        assert!(locks.can_lock(1, &[read(1)]));
        assert!(!locks.can_lock(1, &[write(1)]));
        assert!(!locks.can_lock(1, &[read(2)]));
        assert!(!locks.can_lock(1, &[write(2)]));
        assert!(locks.can_lock(1, &[write(3)]));
    }

    #[test]
    fn one_worker_can_queue_clashing_transactions() {
        let mut locks = AccountLocks::default();
        locks.lock(0, &[write(1)]);
        assert!(locks.can_lock(0, &[write(1)]));
        locks.lock(0, &[write(1)]);

        locks.unlock(0, &[write(1)]);
        assert!(!locks.can_lock(1, &[write(1)]));
        locks.unlock(0, &[write(1)]);
        assert!(locks.can_lock(1, &[write(1)]));
        assert!(locks.is_empty());
    }

    #[test]
    fn a_shared_read_blocks_writes_until_everyone_is_done() {
        let mut locks = AccountLocks::default();
        locks.lock(0, &[read(1)]);
        locks.lock(1, &[read(1)]);
        assert!(!locks.can_lock(0, &[write(1)]));

        locks.unlock(1, &[read(1)]);
        assert!(locks.can_lock(0, &[write(1)]));
        assert!(!locks.can_lock(1, &[write(1)]));
    }
}
