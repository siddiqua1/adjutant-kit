//! Runs the hosted server with a configuration file, and prepares files for it.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::process::ExitCode;
use std::sync::Arc;

use adjkit_core::RedactionPolicy;
use adjkit_core::data_dir::write_private_bytes_atomic;
use adjkit_obs::logging::RedactingMakeWriter;
use adjkit_release::{Artifact, PublicKey, SigningKey, pack_folder};
use adjkit_remote::{RemoteConfig, router, serve, sign_again};
use clap::Parser;
use tokio::net::TcpListener;
use tokio::signal::ctrl_c;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

/// Serves releases and collects telemetry for several applications.
#[derive(Debug, Parser)]
#[command(version)]
enum Command {
    /// Run the server until Ctrl+C or a termination signal
    Serve {
        /// JSON file with the settings
        config: PathBuf,
    },
    /// Create a private key for signing releases, and print its public key
    Keygen {
        /// New file for the private key
        file: PathBuf,
    },
    /// Turn a folder into a data pack, and print its description for publishing
    Pack {
        /// Folder with the data
        folder: PathBuf,
        /// New file for the data pack
        file: PathBuf,
    },
    /// Sign the release of an application again after its key changed, while the server is stopped
    SignAgain {
        /// JSON file with the settings, which already name the new key
        config: PathBuf,
        /// Application with the new key
        app_id: String,
        /// Public key that signed the release before
        previous_key: PublicKey,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let result = match Command::parse() {
        Command::Serve { config } => run_server(&config).await,
        Command::Keygen { file } => create_key(&file),
        Command::Pack { folder, file } => create_pack(&folder, &file),
        Command::SignAgain {
            config,
            app_id,
            previous_key,
        } => sign_release_again(&config, &app_id, &previous_key),
    };
    if let Err(error) = result {
        eprintln!("error: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

async fn run_server(config: &Path) -> Result<(), Box<dyn Error>> {
    let policy = Arc::new(RedactionPolicy::standard());
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_writer(RedactingMakeWriter::new(io::stderr, policy))
        .with_ansi(false)
        .init();

    let config = RemoteConfig::load(config)?;
    let router = router(&config)?;
    let listener = TcpListener::bind(config.listen).await?;
    let address = listener.local_addr()?;
    tracing::info!(%address, apps = config.apps.len(), "the server is ready");

    let stop = CancellationToken::new();
    let mut server = pin!(serve(listener, router, stop.clone()));
    tokio::select! {
        result = &mut server => return Ok(result?),
        result = stop_requested() => result?,
    }
    tracing::info!("stopping");
    stop.cancel();
    Ok(server.await?)
}

/// Waits for Ctrl+C, or for the signal that containers get when they are stopped.
async fn stop_requested() -> io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result = ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    ctrl_c().await
}

fn create_key(file: &Path) -> Result<(), Box<dyn Error>> {
    // Losing a key means that no installed application can be updated any more.
    if file.exists() {
        return Err(format!("`{}` already exists", file.display()).into());
    }
    let secret = SigningKey::generate()?;
    write_private_bytes_atomic(file, secret.as_bytes())?;
    println!("{}", SigningKey::from_base64(&secret)?.public_key());
    Ok(())
}

fn create_pack(folder: &Path, file: &Path) -> Result<(), Box<dyn Error>> {
    let checksum = pack_folder(folder, file)?;
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    let artifact = Artifact::new(name, &checksum);
    println!("{}", serde_json::to_string_pretty(&artifact)?);
    Ok(())
}

fn sign_release_again(
    config: &Path,
    app_id: &str,
    previous_key: &PublicKey,
) -> Result<(), Box<dyn Error>> {
    let release = sign_again(&RemoteConfig::load(config)?, app_id, previous_key)?;
    println!(
        "signed version {} of {app_id} from {}",
        release.core_version, release.generated_at
    );
    Ok(())
}
