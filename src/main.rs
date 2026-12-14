use {
    agave_scheduler_bindings::{LEADER_READY, LEADER_STARTING, NOT_LEADER},
    anyhow::{Context, Result, bail},
    solana_scheduler::{shm, transaction::first_signature},
    std::{
        path::PathBuf,
        thread::sleep,
        time::{Duration, Instant},
    },
};

/// Agave sends progress every few milliseconds and has no "disconnected" message,
/// so a long silence is the only sign that it dropped us.
const SILENCE_LIMIT: Duration = Duration::from_secs(5);
const IDLE_SLEEP: Duration = Duration::from_micros(200);

fn main() -> Result<()> {
    let path: PathBuf = std::env::args_os()
        .nth(1)
        .context("usage: solana-scheduler <ledger-path>/scheduler_bindings.ipc")?
        .into();
    let mut session = shm::Session::connect(&path, 1)?;
    println!("connected to {}", path.display());

    let mut last_heard = Instant::now();
    let mut last_shown = None;
    let mut votes = 0u64;

    loop {
        let mut idle = true;

        while let Some(progress) = session.next_progress() {
            idle = false;
            last_heard = Instant::now();
            let current = (progress.current_slot, progress.leader_state);
            if last_shown != Some(current) {
                last_shown = Some(current);
                println!(
                    "slot {} {} progress={}% space_left={} votes_seen={votes}",
                    progress.current_slot,
                    leader_state_name(progress.leader_state),
                    progress.current_slot_progress,
                    progress.remaining_cost_units,
                );
            }
        }

        if let Some(incoming) = session.next_transaction() {
            idle = false;
            if incoming.is_vote {
                votes += 1;
            } else {
                let bytes = session.bytes(incoming.id);
                let signature = first_signature(bytes).unwrap_or_else(|| "unknown format".into());
                println!("transaction {signature} ({} bytes)", bytes.len());
            }
            session.free(incoming.id);
        }

        if last_heard.elapsed() > SILENCE_LIMIT {
            bail!(
                "SESSION LOST: no progress from Agave for {SILENCE_LIMIT:?}. \
                 It has stopped or gone back to its built-in scheduler."
            );
        }
        if idle {
            sleep(IDLE_SLEEP);
        }
    }
}

fn leader_state_name(state: u8) -> &'static str {
    match state {
        NOT_LEADER => "not-leader",
        LEADER_STARTING => "leader-starting",
        LEADER_READY => "leader-ready",
        _ => "unknown-state",
    }
}
