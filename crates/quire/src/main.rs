use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use quire::error::Error;
use quire::{app, config};

#[derive(Parser)]
#[command(name = "quire", version, about = "Self-hosted replacement for the BOOX cloud services")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server.
    Serve {
        /// TOML config file; QUIRE__SECTION__KEY environment variables override it.
        #[arg(long)]
        config: PathBuf,
    },
    /// Print one single-use enrollment code, valid for 10 minutes.
    EnrollCode {
        #[arg(long)]
        config: PathBuf,
    },
    /// Validate the config without touching data; prints bind and public_url.
    CheckConfig {
        #[arg(long)]
        config: PathBuf,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();
    match run(Cli::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<(), Error> {
    match cli.command {
        Command::CheckConfig { config } => {
            let cfg = config::load_for_check(&config)?;
            cfg.kit.deployment()?;
            println!("bind={}\npublic_url={}", cfg.bind, cfg.base());
            Ok(())
        }
        Command::EnrollCode { config } => {
            let cfg = config::load(&config)?;
            let store = quire::store::Store::open(&cfg.data_dir).await?;
            println!("{}", store.issue_enrollment_code().await?);
            Ok(())
        }
        Command::Serve { config } => serve(config::load(&config)?).await,
    }
}

async fn serve(cfg: config::Config) -> Result<(), Error> {
    let bind = cfg.bind;
    let st = app::AppState::open(cfg).await?;
    let router = app::build(st.clone()).await?;
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .map_err(|e| Error::Config(format!("Cannot listen on {bind}: {e}.")))?;
    tracing::info!("Listening on {bind} for {}", st.cfg.base());
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Ready]);
    spawn_watchdog();
    axum::serve(listener, router.into_make_service_with_connect_info::<std::net::SocketAddr>())
        .with_graceful_shutdown(shutdown())
        .await
        .map_err(|e| Error::Kit(oc_kit::OcError::internal(e)))
}

fn spawn_watchdog() {
    let Some(timeout) = sd_notify::watchdog_enabled() else {
        return;
    };
    let every = timeout / 2;
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(every).await;
            let _ = sd_notify::notify(&[sd_notify::NotifyState::Watchdog]);
        }
    });
}

async fn shutdown() {
    let ctrl_c = tokio::signal::ctrl_c();
    let mut term = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(s) => s,
        Err(_) => return std::future::pending().await,
    };
    tokio::select! {
        _ = ctrl_c => {},
        _ = term.recv() => {},
    }
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Stopping]);
}
