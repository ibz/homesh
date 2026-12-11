mod pairing;
mod simulate;
mod store;
mod usb;
mod watch;
mod web;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use ed25519_dalek::SigningKey;

#[derive(Parser)]
#[command(version, about = "homesh: home sensor mesh server")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the HTTP server (ingest + dashboard).
    Serve {
        /// Data directory (one folder per node).
        #[arg(long, default_value = "data")]
        data: PathBuf,
        /// Address to listen on.
        #[arg(long, default_value = "0.0.0.0:8081")]
        listen: String,
        /// Directory for the server's key, the approved gateways and devices,
        /// and the network key backup (made if missing; keep it private and
        /// backed up, and never under --data). Not used with --read-only.
        #[arg(long, default_value = "secrets")]
        secrets: PathBuf,
        /// Serve the dashboard and API only, never accept writes (VPS mirror).
        #[arg(long)]
        read_only: bool,
        /// A gateway board plugged into this computer by USB, without a W5500:
        /// `auto` greets ESP32-C3 USB ports and offers USB-serial chips (CH340,
        /// CP2102) on the dashboard, a port (e.g. /dev/ttyACM0) uses that one,
        /// `off` doesn't look.
        #[arg(long, default_value = "auto")]
        usb: usb::Mode,
    },
    /// Generate a keypair (for the simulator). Writes the secret key, prints the public key.
    Keygen {
        /// Where to write the secret key (hex).
        #[arg(long)]
        out: PathBuf,
    },
    /// Pretend to be a gateway: send fake history, then optionally live readings.
    Simulate(simulate::Args),
    /// List serial ports as `serve --usb auto` sees them (which it would greet).
    Ports,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().with_target(false).init();
    match Cli::parse().cmd {
        Cmd::Serve {
            data,
            listen,
            secrets,
            read_only,
            usb,
        } => serve(data, listen, secrets, read_only, usb).await,
        Cmd::Keygen { out } => keygen(&out),
        Cmd::Simulate(args) => simulate::run(args).await,
        Cmd::Ports => {
            usb::print_ports();
            Ok(())
        }
    }
}

async fn serve(
    data: PathBuf,
    listen: String,
    secrets: PathBuf,
    read_only: bool,
    usb: usb::Mode,
) -> Result<()> {
    let usb = match (read_only, usb) {
        (true, usb::Mode::Port(_)) => bail!("--usb takes readings in: not with --read-only"),
        (true, _) => usb::Mode::Off,
        (false, usb) => usb,
    };
    let (pairing, server_key) = match read_only {
        true => (pairing::Pairing::default(), None),
        false => {
            if secrets
                .canonicalize()
                .ok()
                .zip(data.canonicalize().ok())
                .is_some_and(|(s, d)| s.starts_with(&d))
            {
                bail!("--secrets must not be inside --data (a read-only mirror may copy the data)");
            }
            let p = pairing::Pairing::open(&secrets)?;
            let sk = pairing::server_key(&secrets)?;
            if p.authorized_count() == 0 {
                tracing::info!(
                    "no gateway approved yet: approve it on the dashboard when it connects"
                );
            }
            (p, Some(sk))
        }
    };
    let panel = Arc::new(usb::Panel::default());
    let state = Arc::new(web::AppState::new(
        store::Store::new(&data)?,
        pairing,
        server_key,
        read_only,
        panel.clone(),
    ));
    if !read_only {
        // Log nodes that go quiet (the ones coming back are logged on arrival),
        // starting from when each was last heard before this start.
        for n in state.store.list_nodes()? {
            if let Some(t) = n.last_seen {
                state.watch.seed(&n.id, t, web::now());
            }
        }
        let st = state.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                every.tick().await;
                for (id, gap) in st.watch.check(web::now()) {
                    tracing::warn!(
                        "node {}quiet for {gap}: nothing from it since",
                        st.store.label(&id)
                    );
                }
            }
        });
    }
    let app = web::router(state);
    tokio::spawn(usb::run(
        usb,
        app.clone(),
        panel,
        (!read_only).then_some(secrets),
    ));
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .with_context(|| format!("bind {listen}"))?;
    tracing::info!(%listen, data = %data.display(), read_only, "serving");
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

fn keygen(out: &Path) -> Result<()> {
    if out.exists() {
        bail!("{} already exists, refusing to overwrite", out.display());
    }
    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret).map_err(|e| anyhow::anyhow!("getrandom: {e}"))?;
    let sk = SigningKey::from_bytes(&secret);
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(out)?;
        writeln!(f, "{}", hex::encode(secret))?;
    }
    println!("{}", hex::encode(sk.verifying_key().to_bytes()));
    eprintln!("secret key written to {}", out.display());
    Ok(())
}

pub fn load_signing_key(path: &Path) -> Result<SigningKey> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let bytes: [u8; 32] = hex::decode(text.trim())
        .ok()
        .and_then(|b| b.try_into().ok())
        .with_context(|| format!("{}: not a 32-byte hex key", path.display()))?;
    Ok(SigningKey::from_bytes(&bytes))
}
