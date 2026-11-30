use clap::Parser;
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::atomic::Ordering,
};

#[derive(Parser)]
#[command(about = "Persistent local JSON-RPC debug server")]
struct Args {
    #[arg(long, default_value_t = 3000)]
    port: u16,
    /// Use a deterministic simulated target without loading MCD.
    #[arg(long)]
    mock: bool,
    /// Explicit vendor DLL path (must match this executable's architecture).
    #[arg(long)]
    mcd_dll: Option<std::path::PathBuf>,
    /// Deadline per worker command, including exclusive operations.
    #[arg(long, default_value_t = 30000)]
    worker_timeout_ms: u64,
    #[arg(long, hide = true)]
    worker_address: Option<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::init();
    let args = Args::parse();
    if let Some(address) = args.worker_address {
        return tricore_rpc::child::run(&address);
    }
    let mut config = tricore_rpc::WorkerConfig::new(args.mock)?;
    config.dll = args.mcd_dll.map(|p| p.canonicalize()).transpose()?;
    config.timeout = std::time::Duration::from_millis(args.worker_timeout_ms);
    let listener =
        tokio::net::TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), args.port))
            .await?;
    let (worker, thread) = tricore_rpc::Worker::spawn_config(config)?;
    let stopping = worker.stopping.clone();
    let (shutdown, mut receiver) = tokio::sync::mpsc::channel(1);
    ctrlc::set_handler(move || {
        stopping.store(true, Ordering::Release);
        let _ = shutdown.try_send(());
    })?;
    eprintln!(
        "RPC listening at http://{}/rpc (backend: {})",
        listener.local_addr()?,
        if args.mock { "mock" } else { "mcd" }
    );
    let stopping = worker.stopping.clone();
    let result = axum::serve(listener, tricore_rpc::router(worker))
        .with_graceful_shutdown(async move {
            receiver.recv().await;
        })
        .await;
    stopping.store(true, Ordering::Release);
    // Supervisor bounds cleanup time and terminates an unresponsive child.
    thread
        .join()
        .map_err(|_| anyhow::anyhow!("MCD worker panicked"))?;
    result?;
    Ok(())
}
