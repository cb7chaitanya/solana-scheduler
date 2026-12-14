//! The only module that touches memory shared with Agave.
//!
//! Callers refer to transactions by id. This module keeps the matching memory alive until
//! [`Session::free`], and refuses to free or resend anything Agave is still using.

use {
    crate::{
        locks::{Address, WorkerId},
        scheduler::TxId,
    },
    agave_scheduler_bindings::{
        MAX_TRANSACTIONS_PER_MESSAGE, PackToCheckWorkerMessage, PackToExecutionWorkerMessage,
        ProgressMessage, SharableTransactionBatchRegion, SharableTransactionRegion,
        check_message_flags, processed_codes, tpu_message_flags,
        worker_message_types::{CheckResponse, ExecutionResponse},
    },
    agave_scheduler_handshake::{
        ClientCheckWorkerSession, ClientLogon, ClientSession, ClientWorkerSession, client,
    },
    anyhow::{Context, Result, ensure},
    rts_alloc::Allocator,
    std::{collections::HashMap, path::Path, time::Duration},
};

/// Agave documents 64, but v4.5 check workers fail above 42: the replies no longer fit in one
/// 4096-byte allocation. See https://github.com/anza-xyz/agave/issues/17441.
pub const MAX_CHECK_BATCH: usize = 42;
pub const MAX_EXECUTE_BATCH: usize = MAX_TRANSACTIONS_PER_MESSAGE;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CHECK_WORKERS: usize = 4;
const QUEUE_CAPACITY: usize = 1024;
/// An Agave worker exits, which ends our session, if its reply queue is full. Staying well
/// below the capacity rules that out.
const MAX_BATCHES_IN_FLIGHT: usize = QUEUE_CAPACITY / 4;
/// A worker also exits if it cannot allocate a reply, so this leaves plenty of room beyond the
/// transactions we hold. Pages are only used once touched.
const SHARED_MEMORY: usize = 512 * 1024 * 1024;

const CHECKS: u16 = check_message_flags::STATUS_CACHE_CHECKS
    | check_message_flags::AGE_NONCE_CHECKS
    | check_message_flags::LOAD_FEE_PAYER_BALANCE
    | check_message_flags::LOAD_ADDRESS_LOOKUP_TABLES
    | check_message_flags::CALCULATE_SCHEDULING_DETAILS;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Incoming {
    pub id: TxId,
    pub is_vote: bool,
}

#[derive(Debug)]
pub struct Checked {
    pub id: TxId,
    pub response: CheckResponse,
    /// Accounts named through lookup tables, writable ones first.
    pub looked_up: Vec<Address>,
}

#[derive(Debug)]
pub struct Executed {
    pub id: TxId,
    /// `None` if Agave did not try, because the slot was already over.
    pub response: Option<ExecutionResponse>,
}

struct Held {
    region: SharableTransactionRegion,
    with_agave: bool,
}

struct Batch {
    ids: Vec<TxId>,
    region: SharableTransactionBatchRegion,
}

/// Batches Agave is working on, by the offset of their memory.
type InFlight = HashMap<usize, Batch>;

pub struct Session {
    allocator: Allocator,
    tpu: shaq::spsc::Consumer<agave_scheduler_bindings::TpuToPackMessage>,
    progress: shaq::spsc::Consumer<ProgressMessage>,
    check: ClientCheckWorkerSession,
    workers: Vec<ClientWorkerSession>,
    held: HashMap<TxId, Held>,
    checking: InFlight,
    executing: Vec<InFlight>,
    next_id: TxId,
}

/// What we ask Agave to set up for us.
pub fn logon(workers: usize) -> ClientLogon {
    ClientLogon {
        worker_count: workers,
        check_worker_count: CHECK_WORKERS,
        allocator_size: SHARED_MEMORY,
        allocator_handles: 1,
        tpu_to_pack_capacity: 16 * 1024,
        progress_tracker_capacity: QUEUE_CAPACITY,
        pack_to_worker_capacity: QUEUE_CAPACITY,
        worker_to_pack_capacity: QUEUE_CAPACITY,
        pack_to_check_worker_capacity: QUEUE_CAPACITY,
        check_worker_to_pack_capacity: QUEUE_CAPACITY,
        ..ClientLogon::default()
    }
}

impl Session {
    pub fn connect(path: &Path, workers: usize) -> Result<Self> {
        let session = client::connect(path, logon(workers), CONNECT_TIMEOUT)
            .with_context(|| format!("could not connect to {}", path.display()))?;
        Self::new(session)
    }

    pub fn new(session: ClientSession) -> Result<Self> {
        Ok(Self {
            allocator: session.allocator,
            tpu: session.tpu_to_pack,
            progress: session.progress_tracker,
            check: session.check_workers.context("no check workers")?,
            executing: session.workers.iter().map(|_| InFlight::new()).collect(),
            workers: session.workers,
            held: HashMap::new(),
            checking: InFlight::new(),
            next_id: 0,
        })
    }

    pub fn workers(&self) -> usize {
        self.workers.len()
    }

    /// Transactions whose memory we have not freed yet.
    pub fn held(&self) -> usize {
        self.held.len()
    }

    pub fn next_progress(&mut self) -> Option<ProgressMessage> {
        self.progress.try_read()
    }

    pub fn next_transaction(&mut self) -> Option<Incoming> {
        let message = self.tpu.try_read()?;
        let id = self.next_id;
        self.next_id += 1;
        self.held.insert(
            id,
            Held {
                region: message.transaction,
                with_agave: false,
            },
        );
        Some(Incoming {
            id,
            is_vote: message.flags & tpu_message_flags::IS_SIMPLE_VOTE != 0,
        })
    }

    pub fn bytes(&self, id: TxId) -> &[u8] {
        let region = self.held[&id].region;
        // SAFETY: Agave gave us this region with `length` bytes written and nobody writes to it
        // again. It is freed only by `free`, which needs `&mut self`, so not during the borrow.
        unsafe {
            let ptr = self.allocator.ptr_from_offset(region.offset);
            std::slice::from_raw_parts(ptr.as_ptr(), region.length as usize)
        }
    }

    pub fn free(&mut self, id: TxId) {
        let held = self.held.remove(&id).expect("transaction is not held");
        assert!(!held.with_agave, "Agave is still using transaction {id}");
        // SAFETY: we own the region, and removing it from `held` means it is freed only once.
        unsafe { self.allocator.free_offset(held.region.offset) };
    }

    /// Returns false, having sent nothing, if there is no room right now.
    #[must_use]
    pub fn send_check(&mut self, ids: &[TxId]) -> bool {
        assert!(ids.len() <= MAX_CHECK_BATCH);
        if self.checking.len() >= MAX_BATCHES_IN_FLIGHT {
            return false;
        }
        let Some(region) = self.write_batch(ids) else {
            return false;
        };
        let message = PackToCheckWorkerMessage {
            flags: CHECKS,
            batch: region,
        };
        if self.check.pack_to_check_worker.try_write(message).is_err() {
            self.free_batch_list(&region);
            return false;
        }
        self.mark(ids, true);
        self.checking.insert(
            region.transactions_offset,
            Batch {
                ids: ids.to_vec(),
                region,
            },
        );
        true
    }

    /// Asks `worker` to run `ids` in order, in `slot` or earlier.
    /// Returns false, having sent nothing, if there is no room right now.
    #[must_use]
    pub fn send_execute(&mut self, worker: WorkerId, ids: &[TxId], slot: u64) -> bool {
        assert!(ids.len() <= MAX_EXECUTE_BATCH);
        if self.executing[worker].len() >= MAX_BATCHES_IN_FLIGHT {
            return false;
        }
        let Some(region) = self.write_batch(ids) else {
            return false;
        };
        let message = PackToExecutionWorkerMessage {
            flags: 0,
            max_working_slot: slot,
            batch: region,
        };
        let queue = &mut self.workers[worker].pack_to_worker;
        if queue.try_write(message).is_err() {
            self.free_batch_list(&region);
            return false;
        }
        self.mark(ids, true);
        self.executing[worker].insert(
            region.transactions_offset,
            Batch {
                ids: ids.to_vec(),
                region,
            },
        );
        true
    }

    pub fn next_checked(&mut self) -> Result<Option<Vec<Checked>>> {
        let Some(message) = self.check.check_worker_to_pack.try_read() else {
            return Ok(None);
        };
        let ids = take_batch(&mut self.checking, &message.batch)?;
        self.take_back(&ids, &message.batch);
        ensure!(
            message.processed_code == processed_codes::PROCESSED,
            "Agave refused a check batch, code {}",
            message.processed_code
        );

        // SAFETY: a processed reply points to this many responses, and is ours to free once.
        let responses: Vec<CheckResponse> = unsafe {
            self.take_array(
                message.responses.transaction_responses_offset,
                usize::from(message.responses.num_transaction_responses),
            )
        };
        ensure!(
            responses.len() == ids.len(),
            "wrong number of check results"
        );

        let checked = ids.into_iter().zip(responses).map(|(id, response)| {
            let keys = response.resolved_pubkeys;
            let looked_up = if keys.num_pubkeys == 0 {
                Vec::new()
            } else {
                // SAFETY: as above, for an array of 32-byte public keys.
                unsafe { self.take_array(keys.offset, keys.num_pubkeys as usize) }
            };
            Checked {
                id,
                response,
                looked_up,
            }
        });
        Ok(Some(checked.collect()))
    }

    pub fn next_executed(&mut self, worker: WorkerId) -> Result<Option<Vec<Executed>>> {
        let Some(message) = self.workers[worker].worker_to_pack.try_read() else {
            return Ok(None);
        };
        let ids = take_batch(&mut self.executing[worker], &message.batch)?;
        self.take_back(&ids, &message.batch);

        match message.processed_code {
            processed_codes::PROCESSED => {}
            processed_codes::MAX_WORKING_SLOT_EXCEEDED => {
                let skipped = ids.into_iter().map(|id| Executed { id, response: None });
                return Ok(Some(skipped.collect()));
            }
            code => anyhow::bail!("Agave refused an execution batch, code {code}"),
        }

        // SAFETY: a processed reply points to this many responses, and is ours to free once.
        let responses: Vec<ExecutionResponse> = unsafe {
            self.take_array(
                message.responses.transaction_responses_offset,
                usize::from(message.responses.num_transaction_responses),
            )
        };
        ensure!(
            responses.len() == ids.len(),
            "wrong number of execution results"
        );
        let executed = ids.into_iter().zip(responses).map(|(id, response)| {
            let response = Some(response);
            Executed { id, response }
        });
        Ok(Some(executed.collect()))
    }

    fn write_batch(&self, ids: &[TxId]) -> Option<SharableTransactionBatchRegion> {
        assert!(!ids.is_empty());
        self.allocator.clean_remote_frees();
        // Agave works out addresses as if the list had its full length, so allocate that much.
        let size = MAX_TRANSACTIONS_PER_MESSAGE * size_of::<SharableTransactionRegion>();
        let list = self.allocator.allocate(size as u32)?;
        for (index, id) in ids.iter().enumerate() {
            let held = &self.held[id];
            assert!(!held.with_agave, "Agave is still using transaction {id}");
            // SAFETY: the list has room for the maximum batch, and `ids` is no longer than that.
            unsafe { list.cast().add(index).write(held.region) };
        }
        Some(SharableTransactionBatchRegion {
            num_transactions: ids.len() as u8,
            // SAFETY: `list` came from this allocator.
            transactions_offset: unsafe { self.allocator.offset(list) },
        })
    }

    /// Only for batches that Agave never got or has already returned.
    fn free_batch_list(&self, region: &SharableTransactionBatchRegion) {
        // SAFETY: `write_batch` allocated it, and each batch is sent back or rejected once.
        unsafe { self.allocator.free_offset(region.transactions_offset) };
    }

    fn take_back(&mut self, ids: &[TxId], region: &SharableTransactionBatchRegion) {
        self.mark(ids, false);
        self.free_batch_list(region);
    }

    fn mark(&mut self, ids: &[TxId], with_agave: bool) {
        for id in ids {
            self.held.get_mut(id).expect("not held").with_agave = with_agave;
        }
    }

    /// Copies an array out of shared memory and frees it.
    ///
    /// # Safety
    /// `offset` must point to `length` initialized values that we own and never free again.
    unsafe fn take_array<T: Copy>(&self, offset: usize, length: usize) -> Vec<T> {
        // SAFETY: guaranteed by the caller.
        unsafe {
            let ptr = self.allocator.ptr_from_offset(offset).cast::<T>();
            let values = std::slice::from_raw_parts(ptr.as_ptr(), length).to_vec();
            self.allocator.free_offset(offset);
            values
        }
    }
}

fn take_batch(
    in_flight: &mut InFlight,
    returned: &SharableTransactionBatchRegion,
) -> Result<Vec<TxId>> {
    let batch = in_flight
        .remove(&returned.transactions_offset)
        .context("Agave returned a batch we did not send")?;
    ensure!(batch.region == *returned, "Agave returned a changed batch");
    Ok(batch.ids)
}
