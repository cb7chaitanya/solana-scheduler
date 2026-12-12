use {
    anyhow::{Context, Result},
    std::path::PathBuf,
};

fn main() -> Result<()> {
    let path: PathBuf = std::env::args_os()
        .nth(1)
        .context("usage: solana-scheduler <ledger-path>/scheduler_bindings.ipc")?
        .into();
    println!("validator socket: {}", path.display());
    Ok(())
}
