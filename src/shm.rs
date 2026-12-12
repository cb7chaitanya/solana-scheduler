//! The only module that touches memory shared with Agave.

use {
    agave_scheduler_bindings::ProgressMessage,
    agave_scheduler_handshake::{ClientLogon, ClientSession, client},
    anyhow::{Context, Result},
    std::{path::Path, time::Duration},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Session {
    inner: ClientSession,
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
}
