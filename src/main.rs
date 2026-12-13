use {
    agave_scheduler_bindings::{LEADER_READY, LEADER_STARTING, NOT_LEADER},
    anyhow::{Context, Result, bail},
    solana_scheduler::shm,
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
    let mut session = shm::Session::connect(&path)?;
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

        idle &= !session.next_transaction(|tx| {
            if tx.is_vote {
                votes += 1;
                return;
            }
            let signature = first_signature(tx.bytes)
                .map(|signature| bs58::encode(signature).into_string())
                .unwrap_or_else(|| "unknown format".to_string());
            println!("transaction {signature} ({} bytes)", tx.bytes.len());
        });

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

/// Legacy and v0 transactions start with a signature count, then 64 bytes per signature.
fn first_signature(transaction: &[u8]) -> Option<&[u8]> {
    match transaction.first()? {
        1..=127 => transaction.get(1..65),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_first_signature() {
        let mut transaction = vec![1];
        transaction.extend([7; 64]);
        transaction.extend([9; 100]);
        assert_eq!(first_signature(&transaction), Some(&[7; 64][..]));
    }

    #[test]
    fn rejects_bytes_without_a_leading_signature() {
        assert_eq!(first_signature(&[]), None);
        assert_eq!(first_signature(&[1, 2, 3]), None);
        assert_eq!(first_signature(&[0; 100]), None);
        assert_eq!(first_signature(&[0x81; 100]), None);
    }
}
