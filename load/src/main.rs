mod result;
mod rpc;
mod send;
mod traffic;

use {
    anyhow::{Result, anyhow, bail, ensure},
    clap::Parser,
    result::{Blocks, RunResult},
    rpc::Rpc,
    send::Sender,
    solana_compute_budget_interface::ComputeBudgetInstruction,
    solana_hash::Hash,
    solana_keypair::{Keypair, read_keypair_file},
    solana_message::{Instruction, Message, VersionedMessage},
    solana_pubkey::Pubkey,
    solana_signer::Signer,
    solana_system_interface::instruction::transfer,
    solana_transaction::versioned::VersionedTransaction,
    std::{
        collections::HashMap,
        fs::OpenOptions,
        io::Write,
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
/// For each signature, including those in signature checks.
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
    /// Highest normal priority fee, in lamports per transaction.
    #[arg(long, default_value_t = 1000)]
    max_tip: u64,
    /// Signature checks each transaction asks for. Each costs 2,400 cost units and real CPU time,
    /// so this is how to fill blocks.
    #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u8).range(0..=45))]
    work: u8,
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// Stop as soon as the blocks made while sending are known. Use this with more traffic than
    /// fits, where waiting for the rest would hide which transactions were chosen first.
    #[arg(long)]
    overload: bool,
    /// Add the result to this file, as one line of JSON.
    #[arg(long)]
    json: Option<PathBuf>,
    /// What to call this run in the JSON.
    #[arg(long, default_value = "")]
    label: String,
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
    let work = signature_checks(args.work);
    let traffic = Traffic::new(args.shape, accounts, args.max_tip, args.seed);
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
                ComputeBudgetInstruction::set_compute_unit_price(price(payment.tip)),
                // A different amount each time, or repeats would count as duplicates.
                transfer(
                    &payer.pubkey(),
                    &receivers[payment.receiver].pubkey(),
                    index as u64 + 1,
                ),
            ]
            .into_iter()
            .chain(work.clone())
            .collect::<Vec<_>>(),
            &blockhash,
        )?;
        sent.insert(signature, slot);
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

    let last_slot = rpc.slot("processed")?;

    let give_up = if args.overload {
        last_slot
    } else {
        last_slot + GIVE_UP_AFTER_SLOTS
    };
    let blocks = collect(&rpc, first_slot, give_up, &sent).await?;
    // The last slot may have gone on after sending stopped.
    let while_sending = first_slot..last_slot;
    let base_fee = BASE_FEE * (1 + u64::from(args.work));
    let Some(result) = RunResult::new(&sent, &blocks, while_sending, base_fee) else {
        bail!("nothing landed while sending");
    };
    print!("{result}");
    if let Some(path) = &args.json {
        let mut line = result.to_json();
        line["label"] = args.label.clone().into();
        line["shape"] = format!("{:?}", args.shape).to_lowercase().into();
        line["seed"] = args.seed.into();
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        writeln!(file, "{line}")?;
    }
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

/// Reads blocks until everything landed or `give_up` is reached. Keeps only our transactions.
async fn collect(
    rpc: &Rpc,
    first_slot: u64,
    give_up: u64,
    sent: &HashMap<String, u64>,
) -> Result<Blocks> {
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
        if landed >= sent.len() || newest >= give_up {
            return Ok(blocks);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// The compute unit price that comes to `tip` lamports for one of our transactions.
fn price(tip: u64) -> u64 {
    tip.saturating_mul(1_000_000) / u64::from(COMPUTE_LIMIT)
}

/// Asks the validator to check the same valid signature `count` times.
fn signature_checks(count: u8) -> Option<Instruction> {
    const ED25519_PROGRAM: Pubkey =
        Pubkey::from_str_const("Ed25519SigVerify111111111111111111111111111");
    const THIS_INSTRUCTION: u16 = u16::MAX;
    const MESSAGE: &[u8] = b"load";
    if count == 0 {
        return None;
    }
    let key = account("signer", 0);
    let key_at = 2 + 14 * u16::from(count);
    let signature_at = key_at + 32;
    let message_at = signature_at + 64;
    let mut data = vec![count, 0];
    for _ in 0..count {
        for field in [
            signature_at,
            THIS_INSTRUCTION,
            key_at,
            THIS_INSTRUCTION,
            message_at,
            MESSAGE.len() as u16,
            THIS_INSTRUCTION,
        ] {
            data.extend(field.to_le_bytes());
        }
    }
    data.extend(key.pubkey().to_bytes());
    data.extend(key.sign_message(MESSAGE).as_ref());
    data.extend(MESSAGE);
    Some(Instruction {
        program_id: ED25519_PROGRAM,
        accounts: Vec::new(),
        data,
    })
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

        let heaviest = [
            ComputeBudgetInstruction::set_compute_unit_limit(COMPUTE_LIMIT),
            ComputeBudgetInstruction::set_compute_unit_price(1),
            transfer(&payer.pubkey(), &account("receiver", 0).pubkey(), 1),
            signature_checks(45).unwrap(),
        ];
        let (_, bytes) = signed(&payer, &heaviest, &Hash::default()).unwrap();
        assert!(bytes.len() <= 1232, "{}", bytes.len());
    }
}
