mod rpc;
mod send;
mod traffic;

use {
    anyhow::{Context, Result, anyhow, bail, ensure},
    clap::Parser,
    rpc::{BlockTransaction, Rpc},
    send::Sender,
    solana_compute_budget_interface::ComputeBudgetInstruction,
    solana_hash::Hash,
    solana_keypair::{Keypair, read_keypair_file},
    solana_message::{Instruction, Message, VersionedMessage},
    solana_signer::Signer,
    solana_system_interface::instruction::transfer,
    solana_transaction::versioned::VersionedTransaction,
    std::{
        collections::HashMap,
        path::{Path, PathBuf},
        time::{Duration, Instant},
    },
    tokio::sync::watch,
    traffic::{Shape, Traffic},
};

const PAYER_FUNDS: u64 = 1_000_000_000;
/// Enough for an account to exist without paying rent.
const RECEIVER_FUNDS: u64 = 1_000_000;
const TRANSFERS_PER_FUNDING: usize = 10;
/// Three small built-in instructions need 450.
const COMPUTE_LIMIT: u32 = 450;
const BASE_FEE: u64 = 5000;
/// Long enough to be sure that nothing sent earlier can still land.
const GIVE_UP_AFTER_SLOTS: u64 = 170;
const REFRESH_EVERY: Duration = Duration::from_millis(200);

/// Sends repeatable traffic to a local test validator and reports what landed in its blocks.
#[derive(Parser)]
struct Args {
    #[arg(long, default_value = "http://127.0.0.1:8899")]
    rpc: String,
    /// The validator's ledger folder, for its identity key.
    #[arg(long, default_value = "test-ledger")]
    ledger: PathBuf,
    /// Key file of an account with SOL to share out, such as the test validator's mint.
    #[arg(long)]
    funder: PathBuf,
    #[arg(long, value_enum, default_value = "unrelated")]
    shape: Shape,
    /// How many transactions to send.
    #[arg(long, default_value_t = 10_000)]
    count: usize,
    /// Transactions per second.
    #[arg(long, default_value_t = 1000, value_parser = clap::value_parser!(u32).range(1..=100_000))]
    rate: u32,
    /// Number of paying accounts.
    #[arg(long, default_value_t = 1000, value_parser = clap::value_parser!(u32).range(10..=50_000))]
    accounts: u32,
    /// Highest normal priority fee bid, in micro-lamports per compute unit.
    #[arg(long, default_value_t = 1_000_000)]
    max_price: u64,
    #[arg(long, default_value_t = 1)]
    seed: u64,
}

struct Sent {
    slot: u64,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let rpc = Rpc::new(args.rpc.clone());
    let identity = key_file(&args.ledger.join("validator-keypair.json"))?;
    let funder = key_file(&args.funder)?;
    println!("validator {} at {}", rpc.version()?, args.rpc);

    let accounts = args.accounts as usize;
    let payers: Vec<_> = (0..accounts).map(|i| account("payer", i)).collect();
    let receivers: Vec<_> = (0..accounts).map(|i| account("receiver", i)).collect();
    let mut sender = Sender::connect(rpc.tpu_address()?, &identity).await?;
    fund(&rpc, &mut sender, &funder, &payers, &receivers).await?;

    let first_slot = rpc.slot("processed")?;
    let started = Instant::now();
    let mut sent = HashMap::with_capacity(args.count);
    let chain = follow(rpc.clone())?;
    let traffic = Traffic::new(args.shape, accounts, args.max_price, args.seed);
    for (index, payment) in traffic.take(args.count).enumerate() {
        let due = Duration::from_secs_f64(index as f64 / f64::from(args.rate));
        if let Some(early) = due.checked_sub(started.elapsed())
            && early > Duration::from_millis(1)
        {
            tokio::time::sleep(early).await;
        }

        let (slot, blockhash) = chain.borrow().clone();
        let payer = &payers[payment.payer];
        let (signature, bytes) = signed(
            payer,
            &[
                ComputeBudgetInstruction::set_compute_unit_limit(COMPUTE_LIMIT),
                ComputeBudgetInstruction::set_compute_unit_price(payment.price),
                // A different amount each time, or repeats would count as duplicates.
                transfer(
                    &payer.pubkey(),
                    &receivers[payment.receiver].pubkey(),
                    index as u64 + 1,
                ),
            ],
            &blockhash,
        )?;
        sent.insert(signature, Sent { slot });
        sender.send(bytes).await?;
    }
    let sending = sender.finish().await? - started;
    ensure!(sent.len() == args.count, "two transactions were identical");
    println!(
        "sent {} ({:?}) in {:.1}s, {:.0} per second (asked for {})",
        args.count,
        args.shape,
        sending.as_secs_f64(),
        args.count as f64 / sending.as_secs_f64(),
        args.rate
    );

    let blocks = collect(&rpc, first_slot, &sent).await?;
    report(&sent, &blocks);
    Ok(())
}

/// Keeps the newest slot and blockhash at hand, so that a slow reply never holds up sending.
fn follow(rpc: Rpc) -> Result<watch::Receiver<(u64, Hash)>> {
    let read = move || anyhow::Ok((rpc.slot("processed")?, rpc.latest_blockhash()?));
    let (update, newest) = watch::channel(read()?);
    std::thread::spawn(move || {
        while !update.is_closed() {
            std::thread::sleep(REFRESH_EVERY);
            // A failed read keeps the old values, which stay valid for about a minute.
            if let Ok(values) = read() {
                update.send_replace(values);
            }
        }
    });
    Ok(newest)
}

fn key_file(path: &Path) -> Result<Keypair> {
    read_keypair_file(path).map_err(|error| anyhow!("{}: {error}", path.display()))
}

/// Test accounts with guessable keys. They must never hold real money.
fn account(role: &str, index: usize) -> Keypair {
    let mut secret = [0; 32];
    secret[..role.len()].copy_from_slice(role.as_bytes());
    secret[24..].copy_from_slice(&(index as u64).to_le_bytes());
    Keypair::new_from_array(secret)
}

fn signed(
    payer: &Keypair,
    instructions: &[Instruction],
    blockhash: &Hash,
) -> Result<(String, Vec<u8>)> {
    let message = Message::new_with_blockhash(instructions, Some(&payer.pubkey()), blockhash);
    let transaction = VersionedTransaction::try_new(VersionedMessage::Legacy(message), &[payer])?;
    let signature = transaction.signatures[0].to_string();
    Ok((signature, wincode::serialize(&transaction)?))
}

async fn fund(
    rpc: &Rpc,
    sender: &mut Sender,
    funder: &Keypair,
    payers: &[Keypair],
    receivers: &[Keypair],
) -> Result<()> {
    let wanted: Vec<_> = payers
        .iter()
        .map(|key| (key.pubkey(), PAYER_FUNDS))
        .chain(receivers.iter().map(|key| (key.pubkey(), RECEIVER_FUNDS)))
        .collect();
    let mut missing = wanted;
    for _ in 0..10 {
        missing.retain(|(address, _)| rpc.balance(&address.to_string()).unwrap_or(0) == 0);
        if missing.is_empty() {
            println!("{} accounts ready", payers.len() + receivers.len());
            return Ok(());
        }
        let blockhash = rpc.latest_blockhash()?;
        for group in missing.chunks(TRANSFERS_PER_FUNDING) {
            let transfers: Vec<_> = group
                .iter()
                .map(|(address, amount)| transfer(&funder.pubkey(), address, *amount))
                .collect();
            sender
                .send(signed(funder, &transfers, &blockhash)?.1)
                .await?;
        }
        tokio::time::sleep(Duration::from_secs(4)).await;
    }
    bail!(
        "could not fund {} accounts. Is the funder rich enough, and is the validator landing \
         transactions?",
        missing.len()
    )
}

type Blocks = Vec<(u64, Vec<BlockTransaction>)>;

/// Reads blocks until everything landed or can no longer land. Keeps only our transactions.
async fn collect(rpc: &Rpc, first_slot: u64, sent: &HashMap<String, Sent>) -> Result<Blocks> {
    let last_sent = sent
        .values()
        .map(|sent| sent.slot)
        .max()
        .context("nothing sent")?;
    let mut blocks = Blocks::new();
    let mut next = first_slot;
    let mut landed = 0;
    loop {
        let newest = rpc.slot("confirmed")?;
        for slot in rpc.blocks(next, newest)? {
            let mut ours = rpc.block(slot)?;
            ours.retain(|transaction| sent.contains_key(&transaction.signature));
            landed += ours.len();
            blocks.push((slot, ours));
        }
        next = next.max(newest + 1);
        if landed >= sent.len() || newest > last_sent + GIVE_UP_AFTER_SLOTS {
            return Ok(blocks);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

fn report(sent: &HashMap<String, Sent>, blocks: &Blocks) {
    // Blocks before the first or after the last landing say nothing about the scheduler.
    let used = |(_, transactions): &&(u64, Vec<BlockTransaction>)| !transactions.is_empty();
    let first = blocks.iter().position(|block| used(&block));
    let last = blocks.iter().rposition(|block| used(&block));
    let (Some(first), Some(last)) = (first, last) else {
        println!("nothing landed");
        return;
    };
    let blocks = &blocks[first..=last];

    let all: Vec<_> = blocks
        .iter()
        .flat_map(|(_, transactions)| transactions)
        .collect();
    let failed = all.iter().filter(|transaction| transaction.failed).count();
    let cost: u64 = all.iter().map(|transaction| transaction.cost).sum();
    // Half of the base fee is burned. The validator keeps the rest.
    let earned: u64 = all
        .iter()
        .map(|transaction| transaction.fee - BASE_FEE / 2)
        .sum();
    let mut waits: Vec<_> = blocks
        .iter()
        .flat_map(|(slot, transactions)| {
            transactions
                .iter()
                .map(|transaction| slot.saturating_sub(sent[&transaction.signature].slot))
        })
        .collect();
    waits.sort_unstable();
    let percentile = |percent: usize| waits[(waits.len() - 1) * percent / 100];
    let count = blocks.len() as u64;

    println!("landed        {} of {}", all.len(), sent.len());
    println!("failed        {failed}");
    println!(
        "blocks        {count} (slots {} to {})",
        blocks[0].0,
        blocks[blocks.len() - 1].0
    );
    println!("per block     {} transactions", all.len() as u64 / count);
    println!("              {} cost units", cost / count);
    println!("              {} lamports earned", earned / count);
    println!("total earned  {earned} lamports");
    println!(
        "slots waited  {} typical, {} for the slowest 5%, {} at most",
        percentile(50),
        percentile(95),
        percentile(100)
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_keys_are_distinct_and_repeatable() {
        assert_eq!(account("payer", 1).pubkey(), account("payer", 1).pubkey());
        assert_ne!(account("payer", 1).pubkey(), account("payer", 2).pubkey());
        assert_ne!(
            account("payer", 1).pubkey(),
            account("receiver", 1).pubkey()
        );
    }

    #[test]
    fn transactions_fit_in_a_packet() {
        let payer = account("payer", 0);
        let transfers: Vec<_> = (0..TRANSFERS_PER_FUNDING)
            .map(|i| transfer(&payer.pubkey(), &account("receiver", i).pubkey(), 1))
            .collect();
        let (_, bytes) = signed(&payer, &transfers, &Hash::default()).unwrap();
        assert!(bytes.len() <= 1232, "{}", bytes.len());
    }
}
