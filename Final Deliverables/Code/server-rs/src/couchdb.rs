//! Supervises a local CouchDB process.
//!
//! CouchDB is an Erlang service, not a library, so it cannot be linked into
//! this binary the way NeDB was embedded in the Bun server. The next best
//! thing -- and what this module does -- is to own its lifecycle: the server
//! starts CouchDB as a child process on boot, waits for it to become healthy,
//! and stops it on shutdown. One command, one process tree, no Docker.
//!
//! The managed instance is entirely self-contained. It gets its own data
//! directory, its own generated admin credentials and its own `local.ini`,
//! written fresh on each boot, so it never touches (or is affected by) a
//! system-wide CouchDB installation under `/opt/homebrew/etc` or `/etc/couchdb`.
//!
//! Supervision is deliberately conservative: if something is already answering
//! on the configured URL, that server is used as-is and nothing is spawned.
//! An externally managed CouchDB -- a shared instance, a container, a
//! production cluster -- always wins.
//!
//! Install CouchDB with `brew install couchdb`, `apt install couchdb`, or from
//! <https://couchdb.apache.org/>. Set `EZBASE_MANAGE_COUCHDB=0` to disable
//! supervision entirely.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Where a packaged CouchDB usually puts its launcher.
const CANDIDATE_BINARIES: [&str; 5] = [
    "/opt/homebrew/opt/couchdb/bin/couchdb",
    "/usr/local/opt/couchdb/bin/couchdb",
    "/opt/couchdb/bin/couchdb",
    "/usr/local/bin/couchdb",
    "/usr/bin/couchdb",
];

/// How long to wait for a freshly spawned CouchDB to answer `/_up`.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Debug, thiserror::Error)]
pub enum SupervisorError {
    #[error(
        "no CouchDB binary found. Install it (`brew install couchdb`, \
         `apt install couchdb`), set COUCHDB_BIN to its path, or start CouchDB \
         yourself and set COUCHDB_URL"
    )]
    NotFound,

    #[error("CouchDB's default.ini could not be located next to {0:?}")]
    MissingDefaultIni(PathBuf),

    #[error("failed to prepare {0:?}: {1}")]
    Io(PathBuf, std::io::Error),

    #[error("CouchDB did not become healthy within {0:?}; check {1:?}")]
    StartupTimeout(Duration, PathBuf),

    #[error("CouchDB exited during startup with {0}; check {1:?}")]
    ExitedEarly(std::process::ExitStatus, PathBuf),
}

/// A running, supervised CouchDB. Dropping this stops the process.
pub struct ManagedCouchDb {
    child: Child,
    log_path: PathBuf,
}

impl ManagedCouchDb {
    pub fn log_path(&self) -> &Path {
        &self.log_path
    }

    /// Asks the process to stop and waits briefly for it to do so.
    ///
    /// CouchDB flushes its databases on `SIGTERM`; killing it outright would
    /// leave the `.couch` files to be recovered on next boot. `SIGKILL` is
    /// only a fallback if it does not exit in time.
    pub fn shutdown(&mut self) {
        let pid = self.child.id() as i32;
        tracing::info!(pid, "stopping managed CouchDB");

        // SAFETY: `pid` came from a child this process spawned and has not
        // been reaped, so the signal cannot be delivered to an unrelated
        // process.
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }

        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                Err(_) => break,
            }
        }

        tracing::warn!("managed CouchDB did not stop in time; killing it");
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ManagedCouchDb {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Settings for the managed instance, derived from the same environment
/// variables the client uses.
#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    pub base_dir: PathBuf,
    pub bind_address: String,
    pub port: u16,
    pub username: String,
    pub password: String,
}

impl SupervisorConfig {
    pub fn from_env(url: &str, username: &str, password: &str) -> Self {
        Self {
            base_dir: std::env::var("EZBASE_COUCHDB_DIR")
                .unwrap_or_else(|_| "./couchdb".into())
                .into(),
            bind_address: "127.0.0.1".into(),
            port: port_of(url).unwrap_or(5984),
            username: if username.is_empty() { "ezbase".into() } else { username.into() },
            password: password.to_string(),
        }
    }
}

/// `scheme://host:port/path` -> `host:port`, without pulling in a URL parser.
fn authority_of(url: &str) -> &str {
    let without_scheme = match url.split_once("://") {
        Some((_, rest)) => rest,
        None => url,
    };
    without_scheme.split('/').next().unwrap_or(without_scheme)
}

/// Extracts the port, if the URL states one.
fn port_of(url: &str) -> Option<u16> {
    authority_of(url)
        .rsplit_once(':')
        .and_then(|(_, port)| port.parse().ok())
}

/// Extracts the host, tolerating bracketed IPv6 literals.
fn host_of(url: &str) -> &str {
    let authority = authority_of(url);
    match authority.rsplit_once(':') {
        // Only treat the tail as a port if it actually looks like one, so
        // `[::1]` is not mangled into `[:`.
        Some((host, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => host,
        _ => authority,
    }
}

/// Is the URL pointing at this machine? Only loopback instances are ever
/// managed -- spawning a local process because a remote cluster is unreachable
/// would be actively wrong.
pub fn is_loopback(url: &str) -> bool {
    matches!(
        host_of(url),
        "localhost" | "127.0.0.1" | "::1" | "[::1]" | "0.0.0.0"
    )
}

/// Locates the CouchDB launcher script.
pub fn find_binary() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("COUCHDB_BIN")
        && !explicit.is_empty()
    {
        let path = PathBuf::from(explicit);
        return path.exists().then_some(path);
    }

    if let Ok(output) = Command::new("sh").arg("-c").arg("command -v couchdb").output()
        && output.status.success()
    {
        let found = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !found.is_empty() {
            return Some(PathBuf::from(found));
        }
    }

    CANDIDATE_BINARIES
        .iter()
        .map(PathBuf::from)
        .find(|path| path.exists())
}

/// `<prefix>/bin/couchdb` -> `<prefix>/etc/default.ini`.
///
/// The shipped `default.ini` is required: it carries the httpd handler wiring
/// and query-server definitions, and CouchDB will not boot on a bare
/// `local.ini` alone.
fn default_ini_for(binary: &Path) -> Option<PathBuf> {
    let prefix = binary.parent()?.parent()?;
    let candidate = prefix.join("etc/default.ini");
    candidate.exists().then_some(candidate)
}

fn vm_args_for(binary: &Path) -> Option<PathBuf> {
    let prefix = binary.parent()?.parent()?;
    let candidate = prefix.join("etc/vm.args");
    candidate.exists().then_some(candidate)
}

/// Renders the `local.ini` for the managed instance.
///
/// Written fresh on every boot, which makes the configuration reproducible
/// from this source rather than from accumulated runtime edits. The tradeoff
/// is that changes made through CouchDB's `/_node/.../_config` HTTP API do not
/// survive a restart -- deliberate for an instance this server owns.
fn render_local_ini(config: &SupervisorConfig, data_dir: &Path, log_file: &Path) -> String {
    format!(
        "; Generated by ezbase on each start -- edits here are overwritten.\n\
         ; Configure through the ezbase environment variables instead.\n\
         \n\
         [couchdb]\n\
         database_dir = {data}\n\
         view_index_dir = {data}\n\
         ; Creates _users/_replicator/_global_changes automatically, so the\n\
         ; cluster-setup wizard never has to be run.\n\
         single_node = true\n\
         \n\
         [chttpd]\n\
         port = {port}\n\
         bind_address = {bind}\n\
         \n\
         [httpd]\n\
         enable_cors = false\n\
         \n\
         [chttpd_auth]\n\
         require_valid_user = true\n\
         \n\
         [log]\n\
         level = warning\n\
         writer = file\n\
         file = {log}\n\
         \n\
         [admins]\n\
         ; Replaced with a salted hash by CouchDB on first read.\n\
         {user} = {password}\n",
        data = data_dir.display(),
        port = config.port,
        bind = config.bind_address,
        log = log_file.display(),
        user = config.username,
        password = config.password,
    )
}

/// Builds the `-couch_ini` argument list. Later files win, so ours is last.
///
/// Each path is a separate argument, never a space-joined string -- see the
/// note in [`start`].
fn ini_arguments(default_ini: &Path, local_ini: &Path) -> Vec<String> {
    vec![
        "-couch_ini".to_string(),
        default_ini.display().to_string(),
        local_ini.display().to_string(),
    ]
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    // The file holds the admin password until CouchDB hashes it.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn restrict_permissions(_: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Starts CouchDB and waits for it to answer `/_up`.
pub async fn start(config: &SupervisorConfig) -> Result<ManagedCouchDb, SupervisorError> {
    let binary = find_binary().ok_or(SupervisorError::NotFound)?;
    let default_ini =
        default_ini_for(&binary).ok_or_else(|| SupervisorError::MissingDefaultIni(binary.clone()))?;

    let base = &config.base_dir;
    let data_dir = base.join("data");
    let etc_dir = base.join("etc");
    let log_dir = base.join("logs");

    for directory in [&data_dir, &etc_dir, &log_dir] {
        std::fs::create_dir_all(directory)
            .map_err(|err| SupervisorError::Io(directory.clone(), err))?;
    }

    // CouchDB resolves relative paths against its own working directory, which
    // is the installation prefix -- so everything it is told about must be
    // absolute.
    let data_dir = data_dir
        .canonicalize()
        .map_err(|err| SupervisorError::Io(data_dir.clone(), err))?;
    let log_file = log_dir
        .canonicalize()
        .map_err(|err| SupervisorError::Io(log_dir.clone(), err))?
        .join("couch.log");

    let local_ini = etc_dir.join("local.ini");
    std::fs::write(&local_ini, render_local_ini(config, &data_dir, &log_file))
        .map_err(|err| SupervisorError::Io(local_ini.clone(), err))?;
    restrict_permissions(&local_ini)
        .map_err(|err| SupervisorError::Io(local_ini.clone(), err))?;

    let local_ini = local_ini
        .canonicalize()
        .map_err(|err| SupervisorError::Io(local_ini.clone(), err))?;

    // Config files are passed as arguments rather than through
    // `COUCHDB_INI_FILES`.
    //
    // The launcher expands that variable unquoted -- `INI_ARGS="-couch_ini
    // $COUCHDB_INI_FILES"` -- so it word-splits on spaces, and any install
    // path containing a space is silently truncated at the first one. It
    // forwards its own arguments with a quoted `"$@"`, so passing them there
    // survives spaces intact.
    let ini_arguments = ini_arguments(&default_ini, &local_ini);

    let stdout_log = std::fs::File::create(log_dir.join("stdout.log"))
        .map_err(|err| SupervisorError::Io(log_dir.clone(), err))?;
    let stderr_log = stdout_log
        .try_clone()
        .map_err(|err| SupervisorError::Io(log_dir.clone(), err))?;

    tracing::info!(
        binary = %binary.display(),
        data = %data_dir.display(),
        port = config.port,
        "starting managed CouchDB"
    );

    let mut command = Command::new(&binary);
    command
        .args(&ini_arguments)
        // Cleared so a value inherited from the environment cannot reintroduce
        // the space-splitting problem alongside our arguments.
        .env_remove("COUCHDB_INI_FILES")
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_log))
        .stderr(Stdio::from(stderr_log));

    if let Some(vm_args) = vm_args_for(&binary) {
        command.env("COUCHDB_ARGS_FILE", vm_args);
    }

    let child = command
        .spawn()
        .map_err(|err| SupervisorError::Io(binary.clone(), err))?;

    let mut managed = ManagedCouchDb { child, log_path: log_file.clone() };

    // Poll `/_up` until it answers or the process dies.
    let health_url = format!("http://{}:{}/_up", config.bind_address, config.port);
    let http = reqwest::Client::new();
    let deadline = Instant::now() + STARTUP_TIMEOUT;

    while Instant::now() < deadline {
        if let Ok(Some(status)) = managed.child.try_wait() {
            // Take the child so `Drop` does not try to signal a dead process.
            std::mem::forget(std::mem::replace(
                &mut managed.child,
                Command::new("true").spawn().expect("spawning `true` cannot fail"),
            ));
            return Err(SupervisorError::ExitedEarly(status, log_file));
        }

        let response = http
            .get(&health_url)
            .basic_auth(&config.username, Some(&config.password))
            .timeout(Duration::from_secs(2))
            .send()
            .await;

        if response.map(|r| r.status().is_success()).unwrap_or(false) {
            tracing::info!(port = config.port, "managed CouchDB is up");
            return Ok(managed);
        }

        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    Err(SupervisorError::StartupTimeout(STARTUP_TIMEOUT, log_file))
}

/// Is something already answering on this URL?
pub async fn already_running(url: &str, username: &str, password: &str) -> bool {
    let http = reqwest::Client::new();
    http.get(format!("{}/_up", url.trim_end_matches('/')))
        .basic_auth(username, Some(password))
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .map(|response| response.status().is_success())
        .unwrap_or(false)
}

/// Generates and persists an admin password for the managed instance.
///
/// Stored in `.env` next to `USER_AUTH_KEY` so it survives restarts; without
/// that, every boot would rewrite `local.ini` with a new password while the
/// existing hash in the data directory kept the old one.
pub fn ensure_password() -> String {
    if let Ok(existing) = std::env::var("COUCHDB_PASSWORD")
        && !existing.is_empty()
    {
        return existing;
    }

    use rand::prelude::*;
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::rng();
    let generated: String = (0..32)
        .map(|_| ALPHABET[rng.random_range(0..ALPHABET.len())] as char)
        .collect();

    if let Err(err) = append_env("COUCHDB_PASSWORD", &generated) {
        tracing::warn!(%err, "could not persist COUCHDB_PASSWORD to .env");
    }

    unsafe {
        // Startup is single-threaded at this point.
        std::env::set_var("COUCHDB_PASSWORD", &generated);
    }
    generated
}

fn append_env(key: &str, value: &str) -> std::io::Result<()> {
    use std::io::Write;

    let existing = std::fs::read_to_string(".env").unwrap_or_default();
    if existing.lines().any(|line| line.starts_with(&format!("{key}="))) {
        return Ok(());
    }

    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(".env")?;
    writeln!(file, "{key}={value}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports_are_read_out_of_urls() {
        assert_eq!(port_of("http://127.0.0.1:5984"), Some(5984));
        assert_eq!(port_of("http://localhost:15984/"), Some(15984));
        assert_eq!(port_of("https://couch.example.com:6984"), Some(6984));
        assert_eq!(port_of("http://localhost"), None);
    }

    #[test]
    fn only_loopback_urls_are_managed() {
        assert!(is_loopback("http://127.0.0.1:5984"));
        assert!(is_loopback("http://localhost:5984"));
        assert!(is_loopback("http://localhost"));
        assert!(!is_loopback("http://couch.internal:5984"));
        assert!(!is_loopback("https://cluster.example.com"));
    }

    #[test]
    fn generated_ini_is_self_contained() {
        let config = SupervisorConfig {
            base_dir: "/tmp/ez".into(),
            bind_address: "127.0.0.1".into(),
            port: 5984,
            username: "ezbase".into(),
            password: "secret".into(),
        };
        let ini = render_local_ini(
            &config,
            Path::new("/tmp/ez/data"),
            Path::new("/tmp/ez/logs/couch.log"),
        );

        assert!(ini.contains("database_dir = /tmp/ez/data"));
        assert!(ini.contains("view_index_dir = /tmp/ez/data"));
        // Without this the cluster-setup wizard has to be run by hand.
        assert!(ini.contains("single_node = true"));
        assert!(ini.contains("port = 5984"));
        // Never listen on a public interface by default.
        assert!(ini.contains("bind_address = 127.0.0.1"));
        assert!(ini.contains("require_valid_user = true"));
        assert!(ini.contains("ezbase = secret"));
    }

    #[test]
    fn default_ini_is_resolved_relative_to_the_binary() {
        // Layout every packaged CouchDB uses: <prefix>/bin and <prefix>/etc.
        let temp = std::env::temp_dir().join(format!("ezbase_couch_{}", std::process::id()));
        let bin = temp.join("bin");
        let etc = temp.join("etc");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&etc).unwrap();
        std::fs::write(etc.join("default.ini"), "[couchdb]\n").unwrap();

        let binary = bin.join("couchdb");
        std::fs::write(&binary, "#!/bin/sh\n").unwrap();

        assert_eq!(default_ini_for(&binary), Some(etc.join("default.ini")));

        std::fs::remove_dir_all(&temp).ok();
    }

    #[test]
    fn a_missing_default_ini_is_reported() {
        assert_eq!(default_ini_for(Path::new("/nonexistent/bin/couchdb")), None);
    }

    /// Regression: the launcher word-splits `COUCHDB_INI_FILES`, so a path
    /// containing a space (`.../Final Deliverables/...`) was truncated at the
    /// first space and CouchDB died with "Couldn't find server configuration
    /// file". Paths must stay one argument each.
    #[test]
    fn ini_paths_with_spaces_stay_separate_arguments() {
        let arguments = ini_arguments(
            Path::new("/opt/homebrew/opt/couchdb/etc/default.ini"),
            Path::new("/Users/me/Final Deliverables/server-rs/couchdb/etc/local.ini"),
        );

        assert_eq!(arguments.len(), 3, "flag plus exactly two paths");
        assert_eq!(arguments[0], "-couch_ini");
        assert_eq!(arguments[1], "/opt/homebrew/opt/couchdb/etc/default.ini");
        assert_eq!(
            arguments[2],
            "/Users/me/Final Deliverables/server-rs/couchdb/etc/local.ini",
            "the path with a space must survive as a single argument"
        );
    }

    #[test]
    fn the_local_ini_is_listed_last_so_it_wins() {
        let arguments = ini_arguments(Path::new("/a/default.ini"), Path::new("/b/local.ini"));
        assert_eq!(arguments.last().unwrap(), "/b/local.ini");
    }
}
