use std::error::Error;

use atlas::{AppState, Config, app};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("atlas=info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    // A local `.env` file, if there is one, before anything reads the
    // environment. Its values only fill in what the environment does not
    // already provide.
    Config::load_local_env()?;

    let config = Config::from_env()?;
    let address = config.listen_addr.clone();
    let state = AppState::new(config).await?;
    let listener = TcpListener::bind(&address).await?;
    let bound_address = listener.local_addr()?;

    tracing::info!(%bound_address, "Atlas API listening");

    let stopping = state.clone();
    axum::serve(
        listener,
        app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_signal().await;
        stopping.begin_shutdown();
    })
    .await?;

    Ok(())
}

#[cfg(unix)]
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};

    let mut terminate = signal(SignalKind::terminate()).expect("install SIGTERM handler");
    tokio::select! {
        result = tokio::signal::ctrl_c() => {
            if let Err(error) = result {
                tracing::error!(%error, "failed to listen for Ctrl-C");
            }
        }
        _ = terminate.recv() => {}
    }

    tracing::info!("shutdown signal received");
}

#[cfg(not(unix))]
async fn shutdown_signal() {
    if let Err(error) = tokio::signal::ctrl_c().await {
        tracing::error!(%error, "failed to listen for Ctrl-C");
    }

    tracing::info!("shutdown signal received");
}
