use {
    agave_scheduler_bindings::{LEADER_READY, LEADER_STARTING, NOT_LEADER},
    anyhow::Result,
    clap::{Parser, ValueEnum},
    solana_scheduler::{
        engine::{Engine, Stats},
        scheduler::{Config, Order},
        shm::Session,
    },
    std::{
        path::PathBuf,
        thread::sleep,
        time::{Duration, Instant},
    },
};

const IDLE_SLEEP: Duration = Duration::from_micros(100);
const REPORT_EVERY: Duration = Duration::from_secs(1);

/// Chooses which transactions an Agave v4.5.0 validator puts in its blocks.
#[derive(Parser)]
struct Args {
    /// The validator's <ledger-path>/scheduler_bindings.ipc
    socket: PathBuf,
    #[arg(long, value_enum, default_value = "priority")]
    order: OrderArg,
    /// Execution workers to ask Agave for.
    #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u8).range(1..=64))]
    workers: u8,
    /// Most transactions kept waiting before the worst are dropped. The limit keeps us within
    /// shared memory even if every transaction has the largest size.
    #[arg(long, default_value_t = 32_768, value_parser = clap::value_parser!(u32).range(1..=32_768))]
    capacity: u32,
    /// Most transactions queued on one worker.
    #[arg(long, default_value_t = 128, value_parser = clap::value_parser!(u32).range(1..=4096))]
    worker_depth: u32,
    /// Cost units to queue on one worker. More keeps workers busy, less wastes less work when a
    /// slot ends. At Agave's rate of 30 units per microsecond, the default is about 17 ms.
    #[arg(long, default_value_t = 500_000, value_parser = clap::value_parser!(u64).range(1..))]
    worker_cost: u64,
    /// Print the signature of every transaction that arrives, lands or is dropped.
    #[arg(long)]
    log_transactions: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum OrderArg {
    /// First come, first served.
    Fifo,
    /// Highest reward per unit of cost first.
    Priority,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let config = Config {
        order: match args.order {
            OrderArg::Fifo => Order::Fifo,
            OrderArg::Priority => Order::Priority,
        },
        workers: usize::from(args.workers),
        capacity: args.capacity as usize,
        worker_depth: args.worker_depth as usize,
        worker_cost: args.worker_cost,
    };
    let session = Session::connect(&args.socket, config.workers)?;
    let mut engine = Engine::new(session, config, args.log_transactions)?;
    println!("connected to {}", args.socket.display());

    let mut last_report = Instant::now();
    let mut last_stats = Stats::default();
    loop {
        if !engine.step()? {
            sleep(IDLE_SLEEP);
        }
        if last_report.elapsed() >= REPORT_EVERY {
            last_report = Instant::now();
            report(&engine, &last_stats);
            last_stats = engine.stats();
        }
    }
}

/// Counts are since the last report, apart from `waiting`, `running` and `held`.
fn report(engine: &Engine, last: &Stats) {
    let now = engine.stats();
    let (slot, state) = engine.progress().map_or((0, "unknown"), |progress| {
        let state = match progress.leader_state {
            NOT_LEADER => "not-leader",
            LEADER_STARTING => "leader-starting",
            LEADER_READY => "leader-ready",
            _ => "unknown",
        };
        (progress.current_slot, state)
    });
    println!(
        "slot={slot} state={state} received={} landed={} failed={} rejected={} evicted={} \
         expired={} retried={} dropped={} reward={} cost={} waiting={} running={} held={}",
        now.received - last.received,
        now.landed - last.landed,
        now.landed_failed - last.landed_failed,
        now.rejected - last.rejected,
        now.evicted - last.evicted,
        now.expired - last.expired,
        now.retried - last.retried,
        now.dropped - last.dropped,
        now.reward - last.reward,
        now.cost - last.cost,
        engine.waiting(),
        engine.running(),
        engine.held(),
    );
}
