//! EZBase server entrypoint -- the Rust/CouchDB port of `src/index.ts`.
//!
//! Usage:
//!   server-rs                  start the server
//!   server-rs migrate [dir]    import an existing NeDB `./data` directory

use std::sync::Arc;

use server_rs::api;
use server_rs::auth;
use server_rs::config::{CollectionType, ConfigStore};
use server_rs::couchdb;
use server_rs::files::DisabledBlobStore;
use server_rs::jobs;
use server_rs::migrate;
use server_rs::realtime::RealtimeHub;
use server_rs::rules::cache::RulesCache;
use server_rs::state::{AppState, Inner};
use server_rs::store::couch::{CouchClient, CouchConfig, CouchStore};
use server_rs::store::{IndexSpec, Store};

/// HTTP port. The original defaulted to 3690.
fn http_port() -> u16 {
    std::env::var("PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(3690)
}

/// socket.io port. The SDK defaults to `http://localhost:3691`, so this stays
/// a separate listener rather than being folded into the main server.
fn socket_port() -> u16 {
    std::env::var("SOCKET_PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(3691)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,server_rs=debug".into()),
        )
        .init();

    // Starts CouchDB as a child process unless one is already running. Held
    // for the lifetime of the server; dropping it stops the database.
    let managed_couchdb = start_couchdb_if_needed().await?;

    let couch = CouchConfig::from_env();
    tracing::info!(url = %couch.url, "connecting to couchdb");

    let client = CouchClient::new(couch)?;
    let store = Arc::new(CouchStore::connect(client).await.map_err(|err| {
        anyhow::anyhow!(
            "could not reach CouchDB ({err}). Set COUCHDB_URL, COUCHDB_USER and \
             COUCHDB_PASSWORD, and make sure the server is running."
        )
    })?);

    // `server-rs migrate [data-dir] [metadata-dir]`
    let arguments: Vec<String> = std::env::args().collect();
    if arguments.get(1).map(String::as_str) == Some("migrate") {
        let data_dir = arguments
            .get(2)
            .map(Into::into)
            .unwrap_or_else(migrate::default_data_dir);
        let metadata_dir = arguments
            .get(3)
            .map(Into::into)
            .unwrap_or_else(migrate::default_metadata_dir);

        tracing::info!(?data_dir, ?metadata_dir, "starting migration");
        let report = migrate::run(Arc::clone(&store), &data_dir, &metadata_dir).await?;
        println!("{report}");
        drop(managed_couchdb);
        return Ok(());
    }

    initialize(&store).await?;

    let config = ConfigStore::load(Arc::clone(&store)).await?;
    config.watch();

    let rules = RulesCache::load(Arc::clone(&store)).await?;
    rules.watch();

    let realtime = RealtimeHub::new(Arc::clone(&store));
    let socket_layer = realtime.layer().await;

    let state = AppState::new(Inner {
        store: Arc::clone(&store),
        config,
        rules,
        realtime,
        blob: Arc::new(DisabledBlobStore),
        auth_key: auth::user_auth_key(),
        http: reqwest::Client::new(),
    });

    jobs::spawn_all(state.clone());

    // socket.io listener, matching `io.listen(3691)`.
    let socket_app = axum::Router::new().layer(socket_layer);
    let socket_listener =
        tokio::net::TcpListener::bind(("0.0.0.0", socket_port())).await?;
    tokio::spawn(async move {
        if let Err(err) = axum::serve(socket_listener, socket_app).await {
            tracing::error!(%err, "socket.io listener stopped");
        }
    });

    let app = api::build(state);
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", http_port())).await?;

    banner(http_port());

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    // Stops the child CouchDB, if this process started it.
    drop(managed_couchdb);
    Ok(())
}

/// Decides whether to supervise CouchDB, and starts it if so.
///
/// Never spawns when something is already answering on the configured URL, or
/// when that URL is not loopback -- an externally managed database always
/// wins. Set `EZBASE_MANAGE_COUCHDB=0` to opt out entirely.
async fn start_couchdb_if_needed() -> anyhow::Result<Option<couchdb::ManagedCouchDb>> {
    if std::env::var("EZBASE_MANAGE_COUCHDB").as_deref() == Ok("0") {
        return Ok(None);
    }

    let url = std::env::var("COUCHDB_URL").unwrap_or_else(|_| "http://127.0.0.1:5984".into());
    let username = std::env::var("COUCHDB_USER").unwrap_or_default();
    let password = std::env::var("COUCHDB_PASSWORD").unwrap_or_default();

    if couchdb::already_running(&url, &username, &password).await {
        tracing::info!(%url, "using the CouchDB that is already running");
        return Ok(None);
    }

    if !couchdb::is_loopback(&url) {
        // A remote database that is unreachable is an error to report, not a
        // reason to start a local one.
        return Ok(None);
    }

    if couchdb::find_binary().is_none() {
        tracing::warn!(
            "no CouchDB found to start. Install it with `brew install couchdb` \
             or `apt install couchdb`, or start one yourself and set COUCHDB_URL."
        );
        return Ok(None);
    }

    // Credentials for the instance this server owns.
    let password = couchdb::ensure_password();
    let username = if username.is_empty() { "ezbase".to_string() } else { username };
    unsafe {
        // Single-threaded startup, before any handler exists.
        std::env::set_var("COUCHDB_USER", &username);
        std::env::set_var("COUCHDB_PASSWORD", &password);
    }

    let config = couchdb::SupervisorConfig::from_env(&url, &username, &password);
    let managed = couchdb::start(&config).await?;
    Ok(Some(managed))
}

/// Ctrl-C, or SIGTERM under a process manager.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }

    tracing::info!("shutting down");
}

/// `core/init.ts` -- create the system collections and their indexes.
async fn initialize(store: &Arc<CouchStore>) -> anyhow::Result<()> {
    tracing::info!("Initializing Ezbase");

    // `users` and `logs` are ordinary collections addressable through the
    // record API; the rest of the system state lives in the `ezsys_` databases
    // created by `CouchStore::connect`.
    for collection in ["users", "logs", "user_rules"] {
        if !store.collection_exists(collection).await? {
            store.create_collection(collection).await?;
        }
    }

    // `LoadUsers()` declared these two, and the unique flags are what the
    // reservation mechanism in the store keys off.
    for (field, unique) in [("username", true), ("email", true)] {
        let spec = IndexSpec {
            collection: "users".into(),
            field: field.into(),
            unique,
        };
        if let Err(err) = store.ensure_index(&spec).await {
            tracing::warn!(field, %err, "could not create users index");
        }
    }

    Ok(())
}

fn banner(port: u16) {
    println!("\x1b[34m    ___________   ____  ___   _____ ______");
    println!("   / ____/__  /  / __ )/   | / ___// ____/");
    println!("  / __/    / /  / __  / /| | \\__ \\/ __/   ");
    println!(" / /___   / /__/ /_/ / ___ |___/ / /___   ");
    println!("/_____/  /____/_____/_/  |_/____/_____/   ");
    println!("                                          ");
    println!(
        "\x1b[37mThe admin UI is available at: \x1b[4mhttp://localhost:{port}/api/index.html"
    );
    println!("\x1b[0m");
}

/// Referenced so the collection type enum stays in the binary's dependency
/// graph for future bootstrap work.
#[allow(dead_code)]
fn user_collection_type() -> CollectionType {
    CollectionType::User
}
