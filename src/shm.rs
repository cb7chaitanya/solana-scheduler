//! The only module that touches memory shared with Agave.

use {
    agave_scheduler_bindings::{ProgressMessage, tpu_message_flags},
    agave_scheduler_handshake::{ClientLogon, ClientSession, client},
    anyhow::{Context, Result},
    std::{path::Path, time::Duration},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Session {
    inner: ClientSession,
}

/// A transaction borrowed from shared memory.
pub struct Incoming<'a> {
    pub bytes: &'a [u8],
    pub is_vote: bool,
}

fn logon() -> ClientLogon {
    ClientLogon {
        // Agave requires at least one execution worker, even though stage 0 sends it nothing.
        worker_count: 1,
        allocator_size: 128 * 1024 * 1024,
        allocator_handles: 1,
        tpu_to_pack_capacity: 16 * 1024,
        progress_tracker_capacity: 1024,
        pack_to_worker_capacity: 1024,
        worker_to_pack_capacity: 1024,
        ..ClientLogon::default()
    }
}

impl Session {
    pub fn connect(path: &Path) -> Result<Self> {
        let inner = client::connect(path, logon(), CONNECT_TIMEOUT)
            .with_context(|| format!("could not connect to {}", path.display()))?;
        Ok(Self { inner })
    }

    pub fn next_progress(&mut self) -> Option<ProgressMessage> {
        self.inner.progress_tracker.try_read()
    }

    /// Passes the next transaction to `handle`, then frees its memory.
    /// Returns false if none was waiting.
    pub fn next_transaction(&mut self, handle: impl FnOnce(Incoming)) -> bool {
        let Some(message) = self.inner.tpu_to_pack.try_read() else {
            return false;
        };
        let region = message.transaction;

        // SAFETY: Agave gave us ownership of this region, wrote `length` bytes to it before
        // publishing the message, and does not touch it again.
        let bytes = unsafe {
            let ptr = self.inner.allocator.ptr_from_offset(region.offset);
            std::slice::from_raw_parts(ptr.as_ptr(), region.length as usize)
        };
        handle(Incoming {
            bytes,
            is_vote: message.flags & tpu_message_flags::IS_SIMPLE_VOTE != 0,
        });

        // SAFETY: we own the region, free it once, and `bytes` cannot outlive `handle`.
        unsafe { self.inner.allocator.free_offset(region.offset) };
        true
    }
}

// macOS cannot create the shared queues, see PLAN.md.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use {
        super::*,
        agave_scheduler_bindings::{SharableTransactionRegion, TpuToPackMessage},
        agave_scheduler_handshake::setup_local_session,
    };

    #[test]
    fn reads_transactions_and_frees_their_memory() {
        let (mut agave, inner) = setup_local_session(logon()).unwrap();
        let mut session = Session { inner };
        let tpu = &mut agave.tpu_to_pack;

        // About 240 MB in total, so this runs out of memory unless we free it.
        for i in 0..200_000u32 {
            tpu.allocator.clean_remote_frees();
            let data = [i as u8; 1232];
            let ptr = tpu.allocator.allocate(1232).expect("memory was not freed");
            // SAFETY: `ptr` was just allocated with room for `data`.
            let offset = unsafe {
                ptr.as_ptr().copy_from_nonoverlapping(data.as_ptr(), 1232);
                tpu.allocator.offset(ptr)
            };
            let message = TpuToPackMessage {
                transaction: SharableTransactionRegion {
                    offset,
                    length: 1232,
                },
                flags: tpu_message_flags::IS_SIMPLE_VOTE,
                src_addr: [0; 16],
            };
            assert!(tpu.producer.try_write(message).is_ok());

            assert!(session.next_transaction(|tx| {
                assert_eq!(tx.bytes, data);
                assert!(tx.is_vote);
            }));
        }
        assert!(!session.next_transaction(|_| panic!("queue should be empty")));
    }
}
