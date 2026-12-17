use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use libreboox::error::Error;
use libreboox::{app, config};

#[derive(Parser)]
#[command(name = "libreboox", version, about = "Self-hosted replacement for the BOOX cloud services")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server.
    Serve {
        /// TOML config file; LIBREBOOX__SECTION__KEY environment variables override it.
        #[arg(long)]
        config: PathBuf,
    },
    /// Write Sync Gateway's config file (legacy format, mode 0600) defining libreboox's database.
    GatewayConfigure {
        #[arg(long)]
        config: PathBuf,
        /// Where to write the file, such as /etc/sync-gateway/libreboox.json.
        #[arg(long)]
        out: PathBuf,
        /// Sync Gateway's rosmar (SQLite) data directory.
        #[arg(long, default_value = libreboox::gateway::DEFAULT_ROSMAR_DIR)]
        rosmar_dir: PathBuf,
    },
    /// Give the owner's account a new password and print it once, with the account's name.
    OwnerPassword {
        #[arg(long)]
        config: PathBuf,
    },
    /// Validate the config without touching data; prints bind, public_url and companion_apk.
    CheckConfig {
        #[arg(long)]
        config: PathBuf,
    },
    /// Read an APK's package, version and signing certificate; prints key=value lines (the release
    /// workflow checks the bundled companion against companion.lock with it).
    InspectApk { apk: PathBuf },
    /// Internal: writes a book's text to stdout (the server runs it as a limited child process).
    #[command(hide = true)]
    Extract {
        #[arg(long)]
        format: String,
        path: PathBuf,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    // Before any logger or runtime: the child limits its own address space and logs nothing.
    if let Command::Extract { format, path } = &cli.command {
        return libreboox::ai::extract::child_main(path, format);
    }
    match tokio::runtime::Runtime::new() {
        Ok(rt) => rt.block_on(serve_cli(cli)),
        Err(e) => {
            eprintln!("Cannot start the runtime: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn serve_cli(cli: Cli) -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();
    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        // A non-zero code, so systemd (`Restart=on-failure`) starts the restored server.
        Err(e @ Error::Restart) => {
            eprintln!("{e}");
            ExitCode::from(75)
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<(), Error> {
    match cli.command {
        // Answered in `main`, before the runtime starts.
        Command::Extract { .. } => Ok(()),
        Command::CheckConfig { config } => {
            let cfg = config::load_for_check(&config)?;
            cfg.kit.deployment()?;
            println!("bind={}\npublic_url={}\ncompanion_apk={}", cfg.bind, cfg.base(), cfg.companion_apk.display());
            Ok(())
        }
        Command::InspectApk { apk } => {
            let i = libreboox::apk::inspect(&apk).map_err(|e| Error::Config(format!("{}: {e}", apk.display())))?;
            println!(
                "package={}\nversion_name={}\nversion_code={}\nsha256={}\ncert_sha256={}",
                i.package, i.version_name, i.version_code, i.sha256, i.cert_sha256
            );
            Ok(())
        }
        Command::OwnerPassword { config } => {
            let cfg = config::load(&config)?;
            let store = libreboox::store::Store::open(&cfg.data_dir).await?;
            let (name, pw) = libreboox::web::reset_owner_password_in(store.pool(), &cfg.data_dir).await?;
            println!("New password for {name} (shown once): {pw}");
            Ok(())
        }
        Command::GatewayConfigure { config, out, rosmar_dir } => {
            let cfg = config::load_for_check(&config)?;
            libreboox::gateway::write_config(&cfg.gateway, &out, &rosmar_dir)?;
            println!(
                "Wrote {}. With deploy/sync-gateway.service (it loads the file as a credential), apply it with:\n  \
                 systemctl restart sync-gateway\nWithout that unit, run:\n  sync_gateway {} {}",
                out.display(),
                libreboox::gateway::FLAGS,
                out.display()
            );
            Ok(())
        }
        Command::Serve { config } => serve(config::load(&config)?).await,
    }
}

async fn serve(cfg: config::Config) -> Result<(), Error> {
    let bind = cfg.bind;
    // A restore marked ready replaces the database and files before they are opened.
    match libreboox::backup::restore::apply_pending(&cfg).await? {
        libreboox::backup::restore::Applied::None => {}
        libreboox::backup::restore::Applied::Restored { .. } => tracing::info!("Restored a backup"),
        libreboox::backup::restore::Applied::Failed(why) => tracing::warn!("{why}"),
    }
    let st = app::AppState::open(cfg).await?;
    if let Some(file) = libreboox::web::ensure_owner_to_file(st.store.pool(), &st.cfg.data_dir).await? {
        tracing::warn!("Created user {}; its first password is in {}", libreboox::web::OWNER, file.display());
    }
    let gateway = st.gateway.clone();
    tokio::spawn(async move {
        // Sync Gateway may start after libreboox; sync answers 503 until it is there.
        match gateway.check_db().await {
            Ok(()) => tracing::info!("Sync Gateway database {:?} is libreboox's", gateway.db()),
            Err(e) => tracing::warn!("Sync Gateway check failed: {e}"),
        }
    });
    // Books from the owner's WebDAV directories, now and every `poll_minutes`.
    tokio::spawn(libreboox::library::run(st.clone()));
    // The notebooks Sync Gateway holds, counted now and every minute.
    tokio::spawn(libreboox::notes::run(st.clone()));
    let router = app::build(st.clone()).await?;
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .map_err(|e| Error::Config(format!("Cannot listen on {bind}: {e}.")))?;
    tracing::info!("Listening on {bind} for {}", st.cfg.base());
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Ready]);
    spawn_watchdog();
    // `restart` is one permit: a watch lets both the shutdown and the deadline see it.
    let (asked_tx, asked) = tokio::sync::watch::channel(false);
    let restart = st.backup.restart.clone();
    tokio::spawn(async move {
        restart.notified().await;
        asked_tx.send_replace(true);
    });
    let (mut stop, mut deadline) = (asked.clone(), asked.clone());
    let server = axum::serve(listener, router.into_make_service_with_connect_info::<std::net::SocketAddr>())
        .with_graceful_shutdown(async move {
            tokio::select! {
                () = shutdown() => {},
                _ = stop.wait_for(|a| *a) => {
                    let _ = sd_notify::notify(&[sd_notify::NotifyState::Stopping]);
                },
            }
        });
    // After a restore, a long-lived request (an AI stream) must not keep the tablets out: the
    // graceful shutdown gets `RESTART_GRACE`, then the process leaves anyway.
    let ended = tokio::select! {
        r = server.into_future() => Some(r),
        _ = async {
            let _ = deadline.wait_for(|a| *a).await;
            tokio::time::sleep(RESTART_GRACE).await;
        } => None,
    };
    if let Some(r) = ended {
        r.map_err(|e| Error::Kit(oc_kit::OcError::internal(e)))?;
    }
    if *asked.borrow() { Err(Error::Restart) } else { Ok(()) }
}

/// How long open requests may take to end once a restore asked for the restart.
const RESTART_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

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
