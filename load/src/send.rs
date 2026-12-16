//! Sends transactions straight to the validator's QUIC port.
//!
//! The RPC `sendTransaction` call is capped at 1,000 a second, so it would limit the benchmark.

use {
    anyhow::{Context, Result},
    quinn::{
        ClientConfig, Connection, Endpoint, TransportConfig, crypto::rustls::QuicClientConfig,
    },
    solana_keypair::Keypair,
    solana_tls_utils::{QuicClientCertificate, tls_client_config_builder},
    std::{
        net::SocketAddr,
        sync::Arc,
        time::{Duration, Instant},
    },
    tokio::{sync::mpsc, task::JoinHandle},
};

/// The validator limits connections per sender, and streams per connection.
const CONNECTIONS: usize = 4;
const QUEUE: usize = 1024;

pub struct Sender {
    queues: Vec<mpsc::Sender<Vec<u8>>>,
    workers: Vec<JoinHandle<Result<()>>>,
    connections: Vec<Connection>,
    _endpoint: Endpoint,
    next: usize,
}

impl Sender {
    /// Senders without stake get at most 400 transactions a second, so `identity` should be the
    /// test validator's own key.
    pub async fn connect(address: SocketAddr, identity: &Keypair) -> Result<Self> {
        let certificate = QuicClientCertificate::new(Some(identity));
        let mut tls = tls_client_config_builder()
            .with_client_auth_cert(vec![certificate.certificate], certificate.key)?;
        tls.alpn_protocols = vec![b"solana-tpu".to_vec()];

        let mut transport = TransportConfig::default();
        transport.keep_alive_interval(Some(Duration::from_secs(1)));
        transport.send_fairness(false);
        let mut config = ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
        config.transport_config(Arc::new(transport));

        let mut endpoint = Endpoint::client("0.0.0.0:0".parse()?)?;
        endpoint.set_default_client_config(config);

        let mut sender = Self {
            queues: Vec::new(),
            workers: Vec::new(),
            connections: Vec::new(),
            _endpoint: endpoint.clone(),
            next: 0,
        };
        for _ in 0..CONNECTIONS {
            let connection = endpoint
                .connect(address, "solana")?
                .await
                .with_context(|| format!("could not connect to {address}"))?;
            let (queue, transactions) = mpsc::channel(QUEUE);
            sender
                .workers
                .push(tokio::spawn(run(connection.clone(), transactions)));
            sender.queues.push(queue);
            sender.connections.push(connection);
        }
        Ok(sender)
    }

    /// Waits if the validator is not keeping up.
    pub async fn send(&mut self, transaction: Vec<u8>) -> Result<()> {
        let queue = &self.queues[self.next % self.queues.len()];
        self.next += 1;
        queue.send(transaction).await.context("connection lost")
    }

    /// Waits until everything is delivered, and returns when that was.
    pub async fn finish(self) -> Result<Instant> {
        drop(self.queues);
        for worker in self.workers {
            worker.await??;
        }
        let delivered = Instant::now();
        // Closing a connection discards data still on its way, so leave a moment for stragglers.
        tokio::time::sleep(Duration::from_millis(500)).await;
        for connection in self.connections {
            connection.close(0u32.into(), b"done");
        }
        Ok(delivered)
    }
}

/// One stream per transaction is what the validator expects.
async fn run(connection: Connection, mut transactions: mpsc::Receiver<Vec<u8>>) -> Result<()> {
    let mut last = None;
    while let Some(transaction) = transactions.recv().await {
        let mut stream = connection.open_uni().await?;
        stream.write_all(&transaction).await?;
        stream.finish()?;
        last = Some(stream);
    }
    if let Some(last) = last {
        last.stopped().await?;
    }
    Ok(())
}
