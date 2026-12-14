//! Plays Agave's side of the queues, so the scheduler can be tested without a validator.

use {
    agave_scheduler_bindings::{
        CheckResponseRegion, CheckWorkerToPackMessage, ExecutionResponseRegion,
        ExecutionWorkerToPackMessage, PackToExecutionWorkerMessage, ProgressMessage,
        SharablePubkeys, SharableTransactionBatchRegion, SharableTransactionRegion,
        TpuToPackMessage, processed_codes, tpu_message_flags,
        worker_message_types::{
            CheckResponse, ExecutionResponse, age_nonce_check_flags, execution_statuses,
            fee_payer_balance_flags, not_included_reasons, resolve_flags, scheduling_details_flags,
            status_cache_check_flags,
        },
    },
    agave_scheduler_handshake::{AgaveSession, ClientLogon, setup_local_session},
    rts_alloc::Allocator,
    solana_scheduler::shm::{self, Session},
    std::collections::VecDeque,
};

/// Small, so that tests run out of memory if anything is not freed.
const SHARED_MEMORY: usize = 32 * 1024 * 1024;

/// A transfer-like transaction. The fake reads its fee and cost back out of the blockhash.
#[derive(Debug, Clone, Copy)]
pub struct Transfer {
    pub number: u64,
    pub from: u8,
    pub to: u8,
    pub priority_fee: u64,
    pub cost: u64,
    pub looked_up: bool,
}

impl Transfer {
    pub fn new(number: u64, from: u8, to: u8) -> Self {
        Self {
            number,
            from,
            to,
            priority_fee: 0,
            cost: 1000,
            looked_up: false,
        }
    }

    pub fn bytes(&self) -> Vec<u8> {
        let mut bytes = vec![1];
        bytes.extend([7; 64]);
        if self.looked_up {
            bytes.push(0x80);
        }
        bytes.extend([1, 0, 1, 3]);
        bytes.extend([self.from; 32]);
        bytes.extend([self.to; 32]);
        bytes.extend([0; 32]);
        for field in [self.number, self.priority_fee, self.cost, 0] {
            bytes.extend(field.to_le_bytes());
        }
        bytes.extend([1, 2, 2, 0, 1, 0]);
        if self.looked_up {
            // One table, with one writable account.
            bytes.push(1);
            bytes.extend([50; 32]);
            bytes.extend([1, 0, 0]);
        }
        bytes
    }

    fn parse(bytes: &[u8]) -> Self {
        let looked_up = bytes[65] == 0x80;
        let keys = 69 + usize::from(looked_up);
        let field = |index: usize| {
            let start = keys + 96 + index * 8;
            u64::from_le_bytes(bytes[start..start + 8].try_into().unwrap())
        };
        Self {
            number: field(0),
            from: bytes[keys],
            to: bytes[keys + 32],
            priority_fee: field(1),
            cost: field(2),
            looked_up,
        }
    }
}

pub struct FakeAgave {
    session: AgaveSession,
    /// Requests each execution worker has read but not answered.
    pub queued: Vec<VecDeque<PackToExecutionWorkerMessage>>,
}

/// What a fake execution worker reports for one transaction.
#[derive(Debug, Clone, Copy)]
pub struct Verdict {
    pub reason: u8,
    pub slot: u64,
}

impl Verdict {
    pub const LANDED: Self = Self {
        reason: not_included_reasons::NONE,
        slot: 1,
    };
}

#[allow(dead_code)]
impl FakeAgave {
    pub fn start(workers: usize) -> (Self, Session) {
        let logon = ClientLogon {
            allocator_size: SHARED_MEMORY,
            ..shm::logon(workers)
        };
        let (session, client) = setup_local_session(logon).unwrap();
        let fake = Self {
            queued: session.workers.iter().map(|_| VecDeque::new()).collect(),
            session,
        };
        (fake, Session::new(client).unwrap())
    }

    pub fn send(&mut self, transfer: Transfer, is_vote: bool) {
        let tpu = &mut self.session.tpu_to_pack;
        tpu.allocator.clean_remote_frees();
        let bytes = transfer.bytes();
        let offset = store(&tpu.allocator, &bytes);
        let message = TpuToPackMessage {
            transaction: SharableTransactionRegion {
                offset,
                length: bytes.len() as u32,
            },
            flags: if is_vote {
                tpu_message_flags::IS_SIMPLE_VOTE
            } else {
                tpu_message_flags::NONE
            },
            src_addr: [0; 16],
        };
        assert!(tpu.producer.try_write(message).is_ok(), "queue is full");
    }

    pub fn progress(&mut self, slot: u64, leader_state: u8, space: u64) {
        let message = ProgressMessage {
            leader_state,
            current_slot_progress: 0,
            epoch: 0,
            current_slot: slot,
            next_leader_slot: slot + 1,
            leader_range_end: u64::MAX,
            remaining_cost_units: space,
            remaining_allocated_accounts_data_size: u64::MAX,
            latest_blockhash: [0; 32],
            target_bank_time_ms: 400,
        };
        assert!(self.session.progress_tracker.try_write(message).is_ok());
    }

    /// Answers every waiting check request. `adjust` can turn a pass into a failure.
    pub fn answer_checks(&mut self, adjust: impl Fn(Transfer, &mut CheckResponse)) -> Vec<usize> {
        let worker = &self.session.check_workers[0];
        worker.allocator.clean_remote_frees();
        let mut sizes = Vec::new();
        while let Some(message) = worker.pack_to_check_worker.try_read() {
            let responses: Vec<_> = read_batch(&worker.allocator, &message.batch)
                .into_iter()
                .map(|transfer| {
                    let mut response = passing_check(&worker.allocator, transfer);
                    adjust(transfer, &mut response);
                    response
                })
                .collect();
            sizes.push(responses.len());
            let reply = CheckWorkerToPackMessage {
                batch: message.batch,
                processed_code: processed_codes::PROCESSED,
                responses: CheckResponseRegion {
                    num_transaction_responses: responses.len() as u8,
                    transaction_responses_offset: store(&worker.allocator, &responses),
                },
            };
            assert!(worker.check_worker_to_pack.try_write(reply).is_ok());
        }
        sizes
    }

    /// Moves execution requests into [`Self::queued`].
    pub fn collect_work(&mut self) {
        for (worker, queued) in self.session.workers.iter_mut().zip(&mut self.queued) {
            while let Some(message) = worker.pack_to_worker.try_read() {
                queued.push_back(message);
            }
        }
    }

    pub fn transfers(
        &self,
        worker: usize,
        message: &PackToExecutionWorkerMessage,
    ) -> Vec<Transfer> {
        read_batch(&self.session.workers[worker].allocator, &message.batch)
    }

    /// Answers the oldest request of one worker and returns what was in it.
    pub fn run_next(
        &mut self,
        worker: usize,
        mut verdict: impl FnMut(Transfer) -> Verdict,
    ) -> Option<Vec<Transfer>> {
        let message = self.queued[worker].pop_front()?;
        let transfers = self.transfers(worker, &message);
        let endpoint = &mut self.session.workers[worker];
        endpoint.allocator.clean_remote_frees();
        let responses: Vec<_> = transfers
            .iter()
            .map(|transfer| {
                let Verdict { reason, slot } = verdict(*transfer);
                let landed = reason == not_included_reasons::NONE;
                ExecutionResponse {
                    execution_slot: slot,
                    not_included_reason: reason,
                    execution_status: if landed {
                        execution_statuses::SUCCESS
                    } else {
                        execution_statuses::NOT_INCLUDED
                    },
                    cost_units: if landed { transfer.cost } else { 0 },
                    fee_payer_balance: 0,
                }
            })
            .collect();
        let reply = ExecutionWorkerToPackMessage {
            batch: message.batch,
            processed_code: processed_codes::PROCESSED,
            responses: ExecutionResponseRegion {
                num_transaction_responses: responses.len() as u8,
                transaction_responses_offset: store(&endpoint.allocator, &responses),
            },
        };
        assert!(endpoint.worker_to_pack.try_write(reply).is_ok());
        Some(transfers)
    }

    /// Answers the oldest request of one worker as Agave does when the slot has passed.
    pub fn skip_next(&mut self, worker: usize) {
        let message = self.queued[worker].pop_front().unwrap();
        let reply = ExecutionWorkerToPackMessage {
            batch: message.batch,
            processed_code: processed_codes::MAX_WORKING_SLOT_EXCEEDED,
            responses: ExecutionResponseRegion {
                num_transaction_responses: 0,
                transaction_responses_offset: 0,
            },
        };
        let queue = &mut self.session.workers[worker].worker_to_pack;
        assert!(queue.try_write(reply).is_ok());
    }
}

fn passing_check(allocator: &Allocator, transfer: Transfer) -> CheckResponse {
    let looked_up: &[[u8; 32]] = if transfer.looked_up { &[[60; 32]] } else { &[] };
    CheckResponse {
        parsing_and_sanitization_flags: 0,
        status_cache_check_flags: status_cache_check_flags::REQUESTED
            | status_cache_check_flags::PERFORMED,
        fee_payer_balance_flags: fee_payer_balance_flags::REQUESTED
            | fee_payer_balance_flags::PERFORMED,
        resolve_flags: resolve_flags::REQUESTED | resolve_flags::PERFORMED,
        scheduling_details_flags: scheduling_details_flags::REQUESTED
            | scheduling_details_flags::PERFORMED,
        age_nonce_check_flags: age_nonce_check_flags::REQUESTED | age_nonce_check_flags::PERFORMED,
        included_slot: 0,
        transaction_fee: 5000,
        prioritization_fee: transfer.priority_fee,
        estimated_cost_units: transfer.cost,
        allocated_accounts_data_size: 0,
        balance_slot: 0,
        fee_payer_balance: 1_000_000_000,
        resolution_slot: 0,
        min_alt_deactivation_slot: u64::MAX,
        resolved_pubkeys: SharablePubkeys {
            offset: if looked_up.is_empty() {
                0
            } else {
                store(allocator, looked_up)
            },
            num_pubkeys: looked_up.len() as u32,
        },
    }
}

fn store<T: Copy>(allocator: &Allocator, values: &[T]) -> usize {
    let ptr = allocator
        .allocate(size_of_val(values) as u32)
        .expect("out of shared memory");
    // SAFETY: just allocated with enough room, and allocations are at least 256-byte aligned.
    unsafe {
        ptr.cast::<T>()
            .as_ptr()
            .copy_from_nonoverlapping(values.as_ptr(), values.len());
        allocator.offset(ptr)
    }
}

fn read_batch(allocator: &Allocator, batch: &SharableTransactionBatchRegion) -> Vec<Transfer> {
    // SAFETY: the scheduler keeps the batch and its transactions alive until we answer.
    unsafe {
        let list = allocator
            .ptr_from_offset(batch.transactions_offset)
            .cast::<SharableTransactionRegion>();
        (0..usize::from(batch.num_transactions))
            .map(|index| {
                let region = list.add(index).read();
                let ptr = allocator.ptr_from_offset(region.offset);
                let bytes = std::slice::from_raw_parts(ptr.as_ptr(), region.length as usize);
                Transfer::parse(bytes)
            })
            .collect()
    }
}
