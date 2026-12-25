//! Russh-based session pool with concurrent connect, auth, and SFTP support.

use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::config::schema::ShellType;
use crate::host::sftp::{SourceAttrs, UploadAttrs};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use russh::client::{self, Handle};
use russh::keys::PublicKeyOrCertificate;
use russh_sftp::client::SftpSession;

use super::auth::{authenticate, SharedPassphraseCache, SshAuthSender};
use super::cancel::CancelFlag;
use super::codepage;
use crate::config::schema::HostEntry;
use crate::config::ssh_config::ResolvedHostConfig;

/// Trait abstracting the operations `init::core` and the `sync` phase helpers
/// actually invoke on a connection pool. The production implementation is
/// [`RusshSessionPool`]; test code supplies a [`MockSessionPool`]
/// (in `host::session_pool_mock`) that returns canned `exec` / `upload` /
/// `download` results so `init_core` and the sync orchestrator can be driven
/// end-to-end without a live SSH server (audit §2.8 HIGH ×2).
///
/// `async_trait` is used (rather than native `async fn` in traits) so the
/// returned futures are explicitly `Send` — required because the sync phase
/// helpers spawn tasks that hold `Arc<dyn SessionPool>` and `.await` its
/// methods inside `tokio::task::JoinSet::spawn`.
#[async_trait]
pub trait SessionPool: Send + Sync {
    /// Execute a command on the named host and return its stdout/stderr/exit.
    async fn exec(&self, host_alias: &str, cmd: &str, timeout_secs: u64) -> Result<RemoteOutput>;

    /// `exec` that stops the command when `cancel` is set.
    async fn exec_cancellable(
        &self,
        host_alias: &str,
        cmd: &str,
        timeout_secs: u64,
        cancel: &CancelFlag,
    ) -> Result<RemoteOutput>;

    /// Disconnect every session.
    async fn close(&self);

    /// Upload a local file to a remote host via SFTP.
    async fn upload(
        &self,
        host: &HostEntry,
        local_path: &Path,
        remote_path: &str,
        attrs: UploadAttrs,
        timeout_secs: u64,
    ) -> Result<()>;

    /// Download a remote file to a local path via SFTP.
    async fn download(
        &self,
        host: &HostEntry,
        remote_path: &str,
        local_path: &Path,
        timeout_secs: u64,
    ) -> Result<SourceAttrs>;

    /// Names of all successfully connected hosts.
    fn reachable_hosts(&self) -> Vec<String>;

    /// `ssh_host` keys (not config names) and error messages of hosts that
    /// failed to connect.
    fn failed_hosts(&self) -> Vec<(String, String)>;

    /// `ssh_host` keys (not config names) and error messages of hosts that
    /// failed the SFTP probe.
    fn sftp_failed_hosts(&self) -> Vec<(String, String)>;

    /// Hosts that passed the SFTP probe (i.e. are reachable AND SFTP-capable).
    fn sftp_capable_hosts(&self) -> Vec<String>;
}

/// russh client handler: verifies server host keys against ~/.ssh/known_hosts.
pub struct SshHandler {
    /// Hostname used for known_hosts lookup (may differ from the ssh alias)
    pub hostname: String,
    pub port: u16,
}

impl client::Handler for SshHandler {
    type Error = anyhow::Error;

    async fn check_server_key(
        &mut self,
        server_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        {
            let server_public_key = match server_key {
                PublicKeyOrCertificate::PublicKey { key, .. } => key,
                PublicKeyOrCertificate::Certificate(_) => bail!(
                    "Host {}:{} presented an SSH certificate; certificate host keys are not supported",
                    self.hostname,
                    self.port
                ),
            };
            let known_hosts_path = dirs::home_dir()
                .context("Cannot determine home directory")?
                .join(".ssh")
                .join("known_hosts");

            if !known_hosts_path.exists() {
                bail!(
                    "Unknown host key for {}:{} — run `sshi init` to add the host to known_hosts",
                    self.hostname,
                    self.port
                );
            }

            match russh::keys::check_known_hosts_path(
                &self.hostname,
                self.port,
                server_public_key,
                &known_hosts_path,
            ) {
                Ok(true) => Ok(true),
                Ok(false) => bail!(
                    "Unknown host key for {}:{} — run `sshi init` to accept the key first",
                    self.hostname,
                    self.port
                ),
                Err(russh::keys::Error::KeyChanged { line }) => bail!(
                    "HOST KEY MISMATCH for {}:{} at line {} — possible man-in-the-middle attack",
                    self.hostname,
                    self.port,
                    line
                ),
                Err(e) => Err(e.into()),
            }
        }
    }
}

/// Result of a remote command execution via a russh channel.
#[derive(Debug, Clone)]
pub struct RemoteOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub success: bool,
    /// A stream passed [`OUTPUT_LIMIT`]; it ends with [`TRUNCATED_MARKER`].
    pub truncated: bool,
}

/// Per-host cache of an expensive-to-open resource (e.g. `SftpSession`).
///
/// `get_or_try_insert_with` performs double-checked locking: the mutex is
/// released across the opener's `await` so concurrent opens for different
/// hosts don't serialize. On a race (two opens for the same key), the
/// loser's value is dropped and the existing entry is returned.
struct LazyCache<V> {
    inner: tokio::sync::Mutex<HashMap<String, Arc<V>>>,
}

impl<V> LazyCache<V> {
    fn new() -> Self {
        Self {
            inner: tokio::sync::Mutex::new(HashMap::new()),
        }
    }

    async fn get_or_try_insert_with<F, Fut, E>(&self, key: &str, opener: F) -> Result<Arc<V>, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<V, E>>,
    {
        {
            let guard = self.inner.lock().await;
            if let Some(v) = guard.get(key) {
                return Ok(Arc::clone(v));
            }
        }
        let value = Arc::new(opener().await?);
        let mut guard = self.inner.lock().await;
        if let Some(existing) = guard.get(key) {
            return Ok(Arc::clone(existing));
        }
        guard.insert(key.to_string(), Arc::clone(&value));
        Ok(value)
    }

    /// Seed the cache with an already-open value (used after the SFTP probe
    /// successfully opens a session that subsequent uploads can re-use).
    async fn insert(&self, key: String, value: Arc<V>) {
        self.inner.lock().await.insert(key, value);
    }

    /// Drop `key`'s entry so the next lookup opens a fresh value (used when
    /// the SSH connection it was opened on is replaced, B30).
    async fn remove(&self, key: &str) {
        self.inner.lock().await.remove(key);
    }
}

/// What [`RusshSessionPool`] needs to reconnect a host whose connection
/// dropped mid-operation (B30).
struct Reconnect {
    ssh_config: Arc<crate::config::ssh_config::ParsedSshConfig>,
    /// `ssh_host` → its `[[host]].proxy_jump`.
    jumps: HashMap<String, Option<String>>,
    cache: SharedPassphraseCache,
    auth_sender: Option<SshAuthSender>,
    timeout: Duration,
    /// Held while reconnecting (serializes reconnects); holds the hosts whose
    /// reconnect already failed, which then fail fast instead of retrying.
    gave_up: tokio::sync::Mutex<std::collections::HashSet<String>>,
}

/// Pool of authenticated russh sessions, one per host alias.
pub struct RusshSessionPool {
    /// host alias → open authenticated session handle (replaced on reconnect)
    sessions: std::sync::RwLock<HashMap<String, Arc<Handle<SshHandler>>>>,
    /// hosts that failed to connect: (alias, error message)
    failed: Vec<(String, String)>,
    /// Keyed by `ssh_host`.
    code_pages: HashMap<String, &'static encoding_rs::Encoding>,
    /// hosts that failed the SFTP probe: (name, error message)
    sftp_failed: Vec<(String, String)>,
    /// cached remote home directories: host alias → home path
    home_dirs: tokio::sync::Mutex<HashMap<String, String>>,
    /// cached `SftpSession` per host alias, opened on first use and re-used
    /// for subsequent `upload`/`download` calls. The cache lives for the
    /// pool's lifetime; sessions are torn down together in `shutdown`.
    sftp_cache: LazyCache<SftpSession>,
    /// per host: a raw SFTP channel for atomic `posix-rename@openssh.com`
    /// replaces, or `None` when the server lacks it or the open failed (B65).
    rename_cache: LazyCache<Option<crate::host::sftp::RenameChannel>>,
    /// `(host, dir)` pairs already swept for abandoned upload temp files.
    swept_dirs: tokio::sync::Mutex<std::collections::HashSet<(String, String)>>,
    /// cancel senders for proxy keepalive tasks (one per proxied connection)
    proxy_cancels: std::sync::Mutex<Vec<tokio::sync::oneshot::Sender<()>>>,
    reconnect: Reconnect,
}

#[async_trait]
impl SessionPool for RusshSessionPool {
    async fn exec(&self, host_alias: &str, cmd: &str, timeout_secs: u64) -> Result<RemoteOutput> {
        RusshSessionPool::exec(self, host_alias, cmd, timeout_secs).await
    }

    async fn exec_cancellable(
        &self,
        host_alias: &str,
        cmd: &str,
        timeout_secs: u64,
        cancel: &CancelFlag,
    ) -> Result<RemoteOutput> {
        RusshSessionPool::exec_cancellable(self, host_alias, cmd, timeout_secs, cancel).await
    }

    async fn close(&self) {
        RusshSessionPool::close(self).await
    }

    async fn upload(
        &self,
        host: &HostEntry,
        local_path: &Path,
        remote_path: &str,
        attrs: UploadAttrs,
        timeout_secs: u64,
    ) -> Result<()> {
        RusshSessionPool::upload(self, host, local_path, remote_path, attrs, timeout_secs).await
    }

    async fn download(
        &self,
        host: &HostEntry,
        remote_path: &str,
        local_path: &Path,
        timeout_secs: u64,
    ) -> Result<SourceAttrs> {
        RusshSessionPool::download(self, host, remote_path, local_path, timeout_secs).await
    }

    fn reachable_hosts(&self) -> Vec<String> {
        RusshSessionPool::reachable_hosts(self)
    }

    fn failed_hosts(&self) -> Vec<(String, String)> {
        RusshSessionPool::failed_hosts(self)
    }

    fn sftp_failed_hosts(&self) -> Vec<(String, String)> {
        RusshSessionPool::sftp_failed_hosts(self)
    }

    fn sftp_capable_hosts(&self) -> Vec<String> {
        RusshSessionPool::sftp_capable_hosts(self)
    }
}

impl RusshSessionPool {
    /// Connect to all hosts concurrently; unreachable hosts are recorded in `failed`.
    ///
    /// `auth_sender`, when `Some`, routes SSH credential prompts (passphrase
    /// / password fallback) through the TUI auth bridge instead of blocking
    /// `rpassword`. The CLI passes `None`.
    pub async fn setup(
        hosts: &[Arc<HostEntry>],
        timeout_secs: u64,
        concurrency: usize,
        auth_sender: Option<SshAuthSender>,
    ) -> Result<Self> {
        let timeout = Duration::from_secs(timeout_secs);
        let sem = Arc::new(tokio::sync::Semaphore::new(concurrency));
        let ssh_config = Arc::new(crate::config::ssh_config::load_ssh_config()?);
        let mut set = tokio::task::JoinSet::new();

        let cache = SharedPassphraseCache::default();
        // B118: one connection per `ssh_host`. Hosts that share one but would
        // reach it through different jump hosts are refused (B92).
        let mut jumps: HashMap<String, Option<String>> = HashMap::new();
        let mut conflicting = std::collections::BTreeSet::new();
        for host in hosts {
            match jumps.entry(host.ssh_host.clone()) {
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(host.proxy_jump.clone());
                }
                std::collections::hash_map::Entry::Occupied(e) => {
                    let jump = |o: &Option<String>| effective_jump(&host.ssh_host, o, &ssh_config);
                    if jump(e.get()) != jump(&host.proxy_jump) {
                        conflicting.insert(host.ssh_host.clone());
                    }
                }
            }
        }
        let cmd_hosts: std::collections::HashSet<&str> = hosts
            .iter()
            .filter(|h| h.shell == ShellType::Cmd)
            .map(|h| h.ssh_host.as_str())
            .collect();
        for (alias, jump) in &jumps {
            if conflicting.contains(alias) {
                continue;
            }
            let is_cmd = cmd_hosts.contains(alias.as_str());
            let alias = alias.clone();
            let jump = jump.clone();
            let cache = cache.clone();
            let sem = sem.clone();
            let config = ssh_config.clone();
            let auth_sender = auth_sender.clone();

            set.spawn(async move {
                let _permit = sem.acquire_owned().await.unwrap();
                let result = connect_one(
                    &alias,
                    jump.as_deref(),
                    timeout,
                    &cache,
                    &config,
                    auth_sender.as_ref(),
                )
                .await;
                let encoding = match &result {
                    Ok((handle, _)) if is_cmd => query_code_page(handle, timeout).await,
                    _ => None,
                };
                (alias, result, encoding)
            });
        }

        let mut sessions: HashMap<String, Arc<Handle<SshHandler>>> = HashMap::new();
        let mut code_pages = HashMap::new();
        let mut failed: Vec<(String, String)> = conflicting
            .into_iter()
            .map(|alias| {
                let error =
                    format!("Hosts sharing ssh_host '{alias}' have different proxy_jump settings");
                (alias, error)
            })
            .collect();
        let mut proxy_cancels: Vec<tokio::sync::oneshot::Sender<()>> = Vec::new();

        while let Some(jh) = set.join_next().await {
            let (alias, result, encoding) = jh.context("task panic")?;
            if let Some(encoding) = encoding {
                code_pages.insert(alias.clone(), encoding);
            }
            match result {
                Ok((handle, cancel_tx)) => {
                    sessions.insert(alias, Arc::new(handle));
                    if let Some(tx) = cancel_tx {
                        proxy_cancels.push(tx);
                    }
                }
                Err(e) => {
                    // Use the alternate formatter to surface the full anyhow
                    // cause chain (e.g. host-key rejection behind "Failed to
                    // connect"), not just the outermost context.
                    failed.push((alias, format!("{:#}", e)));
                }
            }
        }

        Ok(Self {
            sessions: std::sync::RwLock::new(sessions),
            failed,
            code_pages,
            sftp_failed: Vec::new(),
            home_dirs: tokio::sync::Mutex::new(HashMap::new()),
            sftp_cache: LazyCache::new(),
            rename_cache: LazyCache::new(),
            swept_dirs: tokio::sync::Mutex::new(std::collections::HashSet::new()),
            proxy_cancels: std::sync::Mutex::new(proxy_cancels),
            reconnect: Reconnect {
                ssh_config,
                jumps,
                cache,
                auth_sender,
                timeout,
                gave_up: tokio::sync::Mutex::new(std::collections::HashSet::new()),
            },
        })
    }

    /// Names of hosts that failed to connect (with error messages).
    pub fn failed_hosts(&self) -> Vec<(String, String)> {
        self.failed.clone()
    }

    /// Names of all successfully connected hosts.
    pub fn reachable_hosts(&self) -> Vec<String> {
        self.sessions.read().unwrap().keys().cloned().collect()
    }

    /// The console code page of a cmd host; `None` elsewhere (B128).
    fn code_page(&self, host_alias: &str) -> CodePage {
        self.code_pages.get(host_alias).copied()
    }

    /// The host's session handle. If russh reports the connection closed
    /// (dropped mid-operation), reconnect once and drop the SFTP channels
    /// opened on the old connection; a host whose reconnect failed keeps
    /// failing fast (B30).
    async fn handle(&self, host_alias: &str) -> Result<Arc<Handle<SshHandler>>> {
        let current = || {
            self.sessions
                .read()
                .unwrap()
                .get(host_alias)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("Host '{}' is not connected", host_alias))
        };
        let handle = current()?;
        if !handle.is_closed() {
            return Ok(handle);
        }
        let r = &self.reconnect;
        let mut gave_up = r.gave_up.lock().await;
        // Another task may have reconnected while this one waited.
        let handle = current()?;
        if !handle.is_closed() {
            return Ok(handle);
        }
        if gave_up.contains(host_alias) {
            anyhow::bail!("Connection to '{}' was lost (reconnect failed)", host_alias);
        }
        tracing::warn!(host = host_alias, "SSH connection lost; reconnecting");
        let connected = connect_one(
            host_alias,
            r.jumps.get(host_alias).and_then(|j| j.as_deref()),
            r.timeout,
            &r.cache,
            &r.ssh_config,
            r.auth_sender.as_ref(),
        )
        .await;
        match connected {
            Ok((handle, cancel_tx)) => {
                if let Some(tx) = cancel_tx {
                    self.proxy_cancels.lock().unwrap().push(tx);
                }
                self.sftp_cache.remove(host_alias).await;
                self.rename_cache.remove(host_alias).await;
                let handle = Arc::new(handle);
                self.sessions
                    .write()
                    .unwrap()
                    .insert(host_alias.to_string(), Arc::clone(&handle));
                tracing::info!(host = host_alias, "reconnected");
                Ok(handle)
            }
            Err(e) => {
                gave_up.insert(host_alias.to_string());
                Err(e.context(format!(
                    "Connection to '{}' was lost; reconnect failed",
                    host_alias
                )))
            }
        }
    }

    /// Execute a command on a connected host.
    pub async fn exec(
        &self,
        host_alias: &str,
        cmd: &str,
        timeout_secs: u64,
    ) -> Result<RemoteOutput> {
        self.exec_cancellable(host_alias, cmd, timeout_secs, &CancelFlag::default())
            .await
    }

    /// [`RusshSessionPool::exec`] that stops the command when `cancel` is set,
    /// and does not start it when it already is.
    pub async fn exec_cancellable(
        &self,
        host_alias: &str,
        cmd: &str,
        timeout_secs: u64,
        cancel: &CancelFlag,
    ) -> Result<RemoteOutput> {
        if cancel.is_cancelled() {
            return Err(Interrupted {
                cancelled: true,
                stdout: String::new(),
                stderr: String::new(),
            }
            .into());
        }
        let handle = self.handle(host_alias).await?;

        let started = std::time::Instant::now();
        tracing::debug!(host = host_alias, cmd = %crate::util::truncate(cmd, 200), "exec");
        let out = exec_until(
            &handle,
            cmd,
            Duration::from_secs(timeout_secs),
            cancel,
            self.code_page(host_alias),
        )
        .await;
        let ms = started.elapsed().as_millis() as u64;
        match &out {
            Ok(o) => tracing::debug!(host = host_alias, exit = ?o.exit_code, ms, "exec done"),
            Err(e) => tracing::debug!(host = host_alias, error = %e, ms, "exec failed"),
        }
        out
    }

    /// Get the remote home directory for a host, caching the result.
    async fn home_dir(
        &self,
        host_alias: &str,
        shell: crate::config::schema::ShellType,
        timeout: Duration,
    ) -> Result<String> {
        {
            let cache = self.home_dirs.lock().await;
            if let Some(home) = cache.get(host_alias) {
                return Ok(home.clone());
            }
        }
        let handle = self.handle(host_alias).await?;
        let home =
            crate::host::sftp::remote_home_dir(&handle, shell, timeout, self.code_page(host_alias))
                .await?;
        self.home_dirs
            .lock()
            .await
            .insert(host_alias.to_string(), home.clone());
        Ok(home)
    }

    /// Get a cached `SftpSession` for `host_alias`, opening one on first use.
    /// Subsequent calls return the cached channel, avoiding a fresh SFTP
    /// subsystem negotiation per file transfer.
    async fn sftp_session(&self, host_alias: &str, timeout: Duration) -> Result<Arc<SftpSession>> {
        let handle = self.handle(host_alias).await?;
        let alias = host_alias.to_string();
        self.sftp_cache
            .get_or_try_insert_with(host_alias, move || {
                let alias = alias.clone();
                async move {
                    tracing::debug!("Opening SFTP channel for {}", alias);
                    open_sftp_bounded(&handle, timeout).await
                }
            })
            .await
    }

    /// The host's [`RenameChannel`](crate::host::sftp::RenameChannel), opened
    /// once; `None` when the server lacks `posix-rename@openssh.com` or the
    /// channel can't be opened (uploads then fall back to remove-then-rename).
    async fn rename_channel(
        &self,
        host_alias: &str,
        timeout: Duration,
    ) -> Result<Arc<Option<crate::host::sftp::RenameChannel>>> {
        let handle = self.handle(host_alias).await?;
        let alias = host_alias.to_string();
        self.rename_cache
            .get_or_try_insert_with(host_alias, move || async move {
                let opened =
                    tokio::time::timeout(timeout, crate::host::sftp::open_rename_channel(&handle, timeout))
                        .await;
                match opened {
                    Ok(Ok(channel)) => {
                        if channel.is_none() {
                            tracing::debug!(host = %alias, "no posix-rename@openssh.com; replaces are not atomic");
                        }
                        anyhow::Ok(channel)
                    }
                    Ok(Err(e)) => {
                        tracing::debug!(host = %alias, error = %e, "rename channel unavailable");
                        Ok(None)
                    }
                    Err(_) => {
                        tracing::debug!(host = %alias, "rename channel open timed out");
                        Ok(None)
                    }
                }
            })
            .await
    }

    /// Upload a local file to a remote host via SFTP. The first upload into
    /// a directory also sweeps abandoned `.sshi-tmp.<pid>[-<n>]` files there (B65).
    pub async fn upload(
        &self,
        host: &crate::config::schema::HostEntry,
        local_path: &std::path::Path,
        remote_path: &str,
        attrs: UploadAttrs,
        timeout_secs: u64,
    ) -> Result<()> {
        let timeout = Duration::from_secs(timeout_secs);
        let sftp = self.sftp_session(&host.ssh_host, timeout).await?;
        let home = self.home_dir(&host.ssh_host, host.shell, timeout).await?;
        let rename = self.rename_channel(&host.ssh_host, timeout).await?;
        let resolved = crate::host::sftp::resolve_remote_path(remote_path, &home);
        let (dest, old_mode) = crate::host::sftp::follow_links(&sftp, &resolved, timeout).await?;
        let mode = (host.shell == ShellType::Sh)
            .then(|| attrs.mode.or(old_mode).or(attrs.source_mode))
            .flatten();
        if let Some(dir) = std::path::Path::new(&dest).parent() {
            let dir = dir.to_string_lossy().into_owned();
            let first = !dir.is_empty()
                && self
                    .swept_dirs
                    .lock()
                    .await
                    .insert((host.ssh_host.clone(), dir.clone()));
            if first {
                crate::host::sftp::sweep_stale_temps(&sftp, &dir, timeout).await;
            }
        }
        // B130: Windows refuses to replace a read-only file, so lift the flag
        // for the upload and put it back, whether or not the upload worked.
        let locked = is_read_only_on_windows(host.shell, old_mode);
        if locked {
            self.set_read_only(host, &dest, false, timeout_secs)
                .await
                .context("cannot replace the read-only file")?;
        }
        let sent = crate::host::sftp::upload(
            &sftp,
            rename.as_ref().as_ref(),
            local_path,
            &dest,
            mode,
            attrs.mtime,
            timeout,
        )
        .await;
        if !locked {
            return sent;
        }
        let restored = self.set_read_only(host, &dest, true, timeout_secs).await;
        match (sent, restored) {
            (Ok(()), restored) => restored.context("uploaded, but could not set read-only again"),
            (Err(e), Ok(())) => Err(e),
            (Err(e), Err(r)) => Err(e.context(format!("{dest} is left writable ({r:#})"))),
        }
    }

    async fn set_read_only(
        &self,
        host: &crate::config::schema::HostEntry,
        path: &str,
        on: bool,
        timeout_secs: u64,
    ) -> Result<()> {
        let cmd = read_only_cmd(host.shell, path, on)?;
        let output = self.exec(&host.ssh_host, &cmd, timeout_secs).await?;
        anyhow::ensure!(output.success, "{}", output.stderr.trim());
        Ok(())
    }

    /// Download a remote file via SFTP.
    pub async fn download(
        &self,
        host: &crate::config::schema::HostEntry,
        remote_path: &str,
        local_path: &std::path::Path,
        timeout_secs: u64,
    ) -> Result<SourceAttrs> {
        let sftp = self
            .sftp_session(&host.ssh_host, Duration::from_secs(timeout_secs))
            .await?;
        let home = self
            .home_dir(
                &host.ssh_host,
                host.shell,
                Duration::from_secs(timeout_secs),
            )
            .await?;
        let mut source = crate::host::sftp::download(
            &sftp,
            remote_path,
            local_path,
            &home,
            Duration::from_secs(timeout_secs),
        )
        .await?;
        // A Windows server's permission bits say nothing about a Unix file.
        if host.shell != ShellType::Sh {
            source.mode = None;
        }
        Ok(source)
    }

    /// Run SFTP probe on all connected hosts. Records failures in `sftp_failed`.
    /// Successfully probed hosts have their open SFTP channel cached so the
    /// subsequent `upload`/`download` reuses it.
    pub async fn run_sftp_probe(&mut self, hosts: &[Arc<HostEntry>], timeout_secs: u64) {
        let timeout = Duration::from_secs(timeout_secs);

        let mut seen = std::collections::HashSet::new();
        let tasks: Vec<_> = hosts
            .iter()
            .filter(|host| seen.insert(host.ssh_host.as_str()))
            .filter_map(|host| {
                self.sessions
                    .read()
                    .unwrap()
                    .get(&host.ssh_host)
                    .map(|h| (host.ssh_host.clone(), host.shell, Arc::clone(h)))
            })
            .collect();

        let mut set = tokio::task::JoinSet::new();
        for (ssh_host, shell, handle) in tasks {
            let encoding = self.code_page(&ssh_host);
            set.spawn(async move {
                let home =
                    crate::host::sftp::remote_home_dir(&handle, shell, timeout, encoding).await;
                match home {
                    Err(e) => (ssh_host, None, None, Some(format!("home dir: {:#}", e))),
                    Ok(home_dir) => match open_sftp_bounded(&handle, timeout).await {
                        Err(e) => (ssh_host, Some(home_dir), None, Some(format!("{:#}", e))),
                        Ok(sftp) => {
                            match crate::host::sftp::sftp_probe(&sftp, &home_dir, timeout).await {
                                Ok(()) => (ssh_host, Some(home_dir), Some(Arc::new(sftp)), None),
                                Err(e) => {
                                    (ssh_host, Some(home_dir), None, Some(format!("{:#}", e)))
                                }
                            }
                        }
                    },
                }
            });
        }

        while let Some(result) = set.join_next().await {
            match result {
                Ok((ssh_host, home_dir, sftp, failure)) => {
                    if let Some(home) = home_dir {
                        self.home_dirs.lock().await.insert(ssh_host.clone(), home);
                    }
                    if let Some(s) = sftp {
                        self.sftp_cache.insert(ssh_host.clone(), s).await;
                    }
                    if let Some(err) = failure {
                        self.sftp_failed.push((ssh_host, err));
                    }
                }
                Err(e) => {
                    tracing::warn!("SFTP probe task panicked: {}", e);
                }
            }
        }
    }

    /// Names and errors of hosts that failed the SFTP probe.
    pub fn sftp_failed_hosts(&self) -> Vec<(String, String)> {
        self.sftp_failed.clone()
    }

    /// Hosts that passed the SFTP probe (by session key / alias).
    pub fn sftp_capable_hosts(&self) -> Vec<String> {
        let failed: std::collections::HashSet<&str> =
            self.sftp_failed.iter().map(|(n, _)| n.as_str()).collect();
        self.sessions
            .read()
            .unwrap()
            .keys()
            .filter(|n| !failed.contains(n.as_str()))
            .cloned()
            .collect()
    }

    /// Close all sessions gracefully.
    pub async fn shutdown(self) {
        self.close().await;
    }

    async fn close(&self) {
        let proxies = std::mem::take(&mut *self.proxy_cancels.lock().unwrap());
        for tx in proxies {
            let _ = tx.send(());
        }
        let sessions = std::mem::take(&mut *self.sessions.write().unwrap());
        for (_, handle) in sessions {
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "", "en")
                .await;
        }
    }
}

/// Open and authenticate a single session to `alias`.
/// Resolves the alias via the provided SshConfig and handles a single ProxyJump hop;
/// `jump_override` is the host's `proxy_jump` setting.
async fn connect_one(
    alias: &str,
    jump_override: Option<&str>,
    timeout: Duration,
    cache: &SharedPassphraseCache,
    ssh_config: &crate::config::ssh_config::ParsedSshConfig,
    auth_sender: Option<&SshAuthSender>,
) -> Result<(Handle<SshHandler>, Option<tokio::sync::oneshot::Sender<()>>)> {
    let mut resolved = crate::config::ssh_config::resolve_host_with_config(alias, ssh_config)?;
    resolved.proxy_jump = effective_jump(alias, &jump_override.map(String::from), ssh_config);
    tracing::debug!(
        host = alias,
        target = %format!("{}@{}:{}", resolved.user, resolved.hostname, resolved.port),
        proxy_jump = ?resolved.proxy_jump,
        identity_files = resolved.identity_files.len(),
        "connecting"
    );

    match &resolved.proxy_jump.clone() {
        Some(jump) => {
            let proxy_resolved = ssh_config.resolve_jump(jump);
            let (handle, cancel_tx) =
                connect_via_proxy(&proxy_resolved, &resolved, timeout, cache, auth_sender).await?;
            Ok((handle, Some(cancel_tx)))
        }
        None => {
            let handle = connect_direct(&resolved, timeout, cache, auth_sender).await?;
            Ok((handle, None))
        }
    }
}

/// The jump host used to reach `alias`: its `[[host]].proxy_jump` if set,
/// else ssh_config's `ProxyJump`. `none` means a direct connection.
pub(crate) fn effective_jump(
    alias: &str,
    setting: &Option<String>,
    ssh_config: &crate::config::ssh_config::ParsedSshConfig,
) -> Option<String> {
    match setting.as_deref().map(str::trim).filter(|j| !j.is_empty()) {
        Some(j) => j
            .split(',')
            .next()
            .filter(|j| !j.eq_ignore_ascii_case("none"))
            .map(str::to_string),
        None => ssh_config.query(alias).proxy_jump,
    }
}

/// Records the server's host key; used by `init`, which adds keys on the
/// user's say-so and so cannot verify them yet.
struct CaptureKey(Arc<std::sync::Mutex<Option<String>>>);

impl client::Handler for CaptureKey {
    type Error = anyhow::Error;

    async fn check_server_key(
        &mut self,
        server_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        if let PublicKeyOrCertificate::PublicKey { key, .. } = server_key {
            let line = key.to_openssh()?;
            let fields: Vec<&str> = line.split_whitespace().take(2).collect();
            *self.0.lock().unwrap() = Some(fields.join(" "));
        }
        Ok(true)
    }
}

/// The `known_hosts` line for `target`, read through a tunnel over `proxy`
/// (which is authenticated and host-key checked as usual). `ssh-keyscan`
/// cannot reach a host behind a jump host (B105).
pub(crate) async fn scan_key_via_jump(
    proxy: &ResolvedHostConfig,
    target: &ResolvedHostConfig,
    timeout: Duration,
    cache: &SharedPassphraseCache,
) -> Result<String> {
    let proxy_handle = connect_direct(proxy, timeout, cache, None)
        .await
        .with_context(|| format!("Failed to connect to proxy {}", proxy.alias))?;
    let channel = tokio::time::timeout(
        timeout,
        proxy_handle.channel_open_direct_tcpip(
            target.hostname.as_str(),
            target.port as u32,
            "127.0.0.1",
            0u32,
        ),
    )
    .await
    .context("Proxy channel open timeout")?
    .with_context(|| format!("Failed to reach {} via {}", target.alias, proxy.alias))?;

    let key = Arc::new(std::sync::Mutex::new(None));
    let _session = tokio::time::timeout(
        timeout,
        client::connect_stream(
            Arc::new(client::Config::default()),
            channel.into_stream(),
            CaptureKey(Arc::clone(&key)),
        ),
    )
    .await
    .context("SSH-through-proxy connect timeout")?
    .context("Failed to read the host key through the proxy")?;

    let key = key.lock().unwrap().take().context("No host key received")?;
    let name = match target.port {
        22 => target.hostname.clone(),
        port => format!("[{}]:{port}", target.hostname),
    };
    Ok(format!("{name} {key}"))
}

/// Open a TCP connection to `host:port`, trying every address DNS returns.
/// DNS (off the runtime workers) and each attempt are bounded by `timeout`.
async fn tcp_connect(host: &str, port: u16, timeout: Duration) -> Result<tokio::net::TcpStream> {
    let target = format!("{host}:{port}");
    let addrs = tokio::time::timeout(timeout, tokio::net::lookup_host(target.clone()))
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "Cannot resolve {target}: DNS timed out after {}s",
                timeout.as_secs()
            )
        })?
        .with_context(|| format!("Cannot resolve {target}"))?;

    let mut last = None;
    for addr in addrs {
        match tokio::time::timeout(timeout, tokio::net::TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(e)) => last = Some(anyhow::Error::from(e)),
            Err(_) => last = Some(anyhow::anyhow!("SSH connect timeout")),
        }
    }
    Err(last
        .unwrap_or_else(|| anyhow::anyhow!("No address resolved"))
        .context(format!("Failed to connect to {target}")))
}

/// Bound SFTP subsystem negotiation by `timeout`.
async fn open_sftp_bounded(handle: &Handle<SshHandler>, timeout: Duration) -> Result<SftpSession> {
    tokio::time::timeout(timeout, crate::host::sftp::open_sftp(handle, timeout))
        .await
        .map_err(|_| anyhow::anyhow!("SFTP channel open timed out after {}s", timeout.as_secs()))?
}

/// Open a direct TCP connection to `config.hostname:config.port` and authenticate.
async fn connect_direct(
    config: &ResolvedHostConfig,
    timeout: Duration,
    cache: &SharedPassphraseCache,
    auth_sender: Option<&SshAuthSender>,
) -> Result<Handle<SshHandler>> {
    let russh_config = Arc::new(client::Config {
        // Send keepalive packets every 30s of inactivity so aggressive
        // `ClientAliveInterval` / NAT idle timeouts don't silently drop the
        // session between setup and use. `inactivity_timeout` stays `None`
        // (we never want to proactively close an idle session); per-op
        // timeouts are still enforced by callers via `tokio::time::timeout`.
        inactivity_timeout: None,
        keepalive_interval: Some(Duration::from_secs(30)),
        ..<client::Config as Default>::default()
    });

    let handler = SshHandler {
        hostname: config.hostname.clone(),
        port: config.port,
    };

    let stream = tcp_connect(&config.hostname, config.port, timeout).await?;

    let mut handle = tokio::time::timeout(
        timeout,
        client::connect_stream(russh_config, stream, handler),
    )
    .await
    .context("SSH connect timeout")?
    .with_context(|| format!("Failed to connect to {}:{}", config.hostname, config.port))?;

    authenticate(
        &mut handle,
        &config.user,
        &config.alias,
        &config.identity_files,
        config.identities_only,
        cache,
        auth_sender,
        timeout,
    )
    .await
    .with_context(|| {
        format!(
            "Authentication failed for {}@{}:{}",
            config.user, config.hostname, config.port
        )
    })?;

    Ok(handle)
}

/// Open an SSH session through a jump host (ProxyJump, single hop).
async fn connect_via_proxy(
    proxy: &ResolvedHostConfig,
    target: &ResolvedHostConfig,
    timeout: Duration,
    cache: &SharedPassphraseCache,
    auth_sender: Option<&SshAuthSender>,
) -> Result<(Handle<SshHandler>, tokio::sync::oneshot::Sender<()>)> {
    // Step 1: connect and authenticate to the proxy
    let proxy_handle = connect_direct(proxy, timeout, cache, auth_sender)
        .await
        .with_context(|| format!("Failed to connect to proxy {}", proxy.alias))?;

    // Step 2: open a direct-tcpip tunnel through the proxy to the target
    let channel = tokio::time::timeout(
        timeout,
        proxy_handle.channel_open_direct_tcpip(
            target.hostname.as_str(),
            target.port as u32,
            "127.0.0.1",
            0u32,
        ),
    )
    .await
    .context("Proxy channel open timeout")?
    .with_context(|| {
        format!(
            "Failed to open direct-tcpip channel to {}:{} via {}",
            target.hostname, target.port, proxy.alias
        )
    })?;

    // Step 3: establish a second SSH session over the channel stream.
    // Keep proxy_handle alive in a background task until shutdown() cancels it.
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let _keep_alive = proxy_handle;
        let _ = cancel_rx.await;
    });

    let russh_config = Arc::new(client::Config {
        // Same keepalive policy as the direct connection — the tunneled
        // session is equally susceptible to idle-timeout disconnects.
        inactivity_timeout: None,
        keepalive_interval: Some(Duration::from_secs(30)),
        ..<client::Config as Default>::default()
    });

    let handler = SshHandler {
        hostname: target.hostname.clone(),
        port: target.port,
    };

    let mut target_handle = tokio::time::timeout(
        timeout,
        client::connect_stream(russh_config, channel.into_stream(), handler),
    )
    .await
    .context("SSH-through-proxy connect timeout")?
    .context("Failed to establish SSH session through proxy")?;

    authenticate(
        &mut target_handle,
        &target.user,
        &target.alias,
        &target.identity_files,
        target.identities_only,
        cache,
        auth_sender,
        timeout,
    )
    .await
    .with_context(|| {
        format!(
            "Authentication failed for {}@{} (via proxy {})",
            target.user, target.alias, proxy.alias
        )
    })?;

    Ok((target_handle, cancel_tx))
}

/// A command that hit its timeout or was cancelled, with the output it had
/// produced until then (B96).
#[derive(Debug)]
pub struct Interrupted {
    pub cancelled: bool,
    pub stdout: String,
    pub stderr: String,
}

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.cancelled {
            "Command cancelled"
        } else {
            "Command execution timeout"
        })
    }
}

impl std::error::Error for Interrupted {}

/// How long a signalled command gets to report its last output and exit.
const SIGNAL_GRACE: Duration = Duration::from_secs(2);

/// How much of each of a command's streams is kept (B111).
pub const OUTPUT_LIMIT: usize = 10 * 1024 * 1024;

/// Ends a stream that was cut at [`OUTPUT_LIMIT`].
pub const TRUNCATED_MARKER: &str = "\n[sshi: output truncated at 10 MiB]\n";

/// Why output that sshi itself has to parse is refused when cut.
pub const TRUNCATED_ERROR: &str = "output exceeded 10 MiB";

/// One output stream, kept up to [`OUTPUT_LIMIT`].
#[derive(Default)]
struct Stream {
    bytes: Vec<u8>,
    truncated: bool,
}

impl Stream {
    fn push(&mut self, data: &[u8]) {
        let kept = data.len().min(OUTPUT_LIMIT - self.bytes.len());
        self.bytes.extend_from_slice(&data[..kept]);
        self.truncated |= kept < data.len();
    }

    fn text(&self, encoding: CodePage) -> String {
        let mut text = codepage::decode(&self.bytes, encoding, self.truncated);
        if self.truncated {
            text.push_str(TRUNCATED_MARKER);
        }
        text
    }
}

/// How to read output that is not UTF-8.
type CodePage = Option<&'static encoding_rs::Encoding>;

/// Ask a cmd host for its console code page. A failure leaves output read as
/// UTF-8.
async fn query_code_page(handle: &Handle<SshHandler>, timeout: Duration) -> CodePage {
    let out = exec_on_handle(handle, "chcp", timeout, None).await.ok()?;
    codepage::from_chcp(&out.stdout)
}

/// Output collected from an exec channel.
#[derive(Default)]
struct Collected {
    stdout: Stream,
    stderr: Stream,
    exit_code: Option<u32>,
}

impl Collected {
    /// Read `channel` until it closes. Cancel-safe.
    async fn drain(&mut self, channel: &mut russh::Channel<client::Msg>) {
        while let Some(msg) = channel.wait().await {
            match msg {
                russh::ChannelMsg::Data { data } => self.stdout.push(&data),
                russh::ChannelMsg::ExtendedData { data, ext: 1 } => self.stderr.push(&data),
                russh::ChannelMsg::ExitStatus { exit_status } => self.exit_code = Some(exit_status),
                _ => {}
            }
        }
    }
}

/// Execute a command on an open session handle and collect stdout/stderr/exit code.
pub async fn exec_on_handle(
    handle: &Handle<SshHandler>,
    cmd: &str,
    timeout: Duration,
    encoding: CodePage,
) -> Result<RemoteOutput> {
    exec_until(handle, cmd, timeout, &CancelFlag::default(), encoding).await
}

/// [`exec_on_handle`] that also stops when `cancel` is set. A command stopped
/// either way is sent `TERM` and fails with [`Interrupted`]. Closing the
/// channel alone would leave it running on the host.
async fn exec_until(
    handle: &Handle<SshHandler>,
    cmd: &str,
    timeout: Duration,
    cancel: &CancelFlag,
    encoding: CodePage,
) -> Result<RemoteOutput> {
    let deadline = tokio::time::Instant::now() + timeout;
    let start = async {
        let channel = handle
            .channel_open_session()
            .await
            .context("Failed to open SSH channel")?;
        channel
            .exec(true, cmd)
            .await
            .context("Failed to exec command")?;
        // Nothing is ever written to stdin: close it so readers finish.
        channel.eof().await.context("Failed to close stdin")?;
        anyhow::Ok(channel)
    };
    let mut channel = tokio::time::timeout_at(deadline, start)
        .await
        .context("Command execution timeout")??;

    let mut out = Collected::default();
    let stopped = tokio::select! {
        _ = out.drain(&mut channel) => None,
        _ = tokio::time::sleep_until(deadline) => Some(false),
        _ = cancel.cancelled() => Some(true),
    };
    if stopped.is_some() {
        let stop = async {
            let _ = channel.signal(russh::Sig::TERM).await;
            out.drain(&mut channel).await;
        };
        let _ = tokio::time::timeout(SIGNAL_GRACE, stop).await;
        let _ = tokio::time::timeout(SIGNAL_GRACE, channel.close()).await;
    }

    let stdout = out.stdout.text(encoding);
    let stderr = out.stderr.text(encoding);
    if let Some(cancelled) = stopped {
        return Err(Interrupted {
            cancelled,
            stdout,
            stderr,
        }
        .into());
    }
    let exit_code = out.exit_code.map(|c| c as i32);
    Ok(RemoteOutput {
        success: exit_code == Some(0),
        stdout,
        stderr,
        exit_code,
        truncated: out.stdout.truncated || out.stderr.truncated,
    })
}

/// Win32-OpenSSH reports a read-only file as one without the owner write bit.
fn is_read_only_on_windows(shell: ShellType, mode: Option<u32>) -> bool {
    shell != ShellType::Sh && mode.is_some_and(|m| m & 0o200 == 0)
}

fn read_only_cmd(shell: ShellType, path: &str, on: bool) -> Result<String> {
    let script = format!(
        "$i=Get-Item -Force -LiteralPath {} -ErrorAction Stop; $i.IsReadOnly = ${on}",
        crate::host::quote::quote_path(ShellType::PowerShell, path)?
    );
    Ok(crate::host::shell::powershell_script(shell, &script))
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_windows_files_without_the_write_bit_are_read_only() {
        use super::{is_read_only_on_windows, read_only_cmd};
        use crate::config::schema::ShellType;
        assert!(is_read_only_on_windows(ShellType::PowerShell, Some(0o444)));
        assert!(!is_read_only_on_windows(ShellType::PowerShell, Some(0o644)));
        assert!(!is_read_only_on_windows(ShellType::PowerShell, None));
        assert!(!is_read_only_on_windows(ShellType::Sh, Some(0o444)));
        let cmd = read_only_cmd(ShellType::PowerShell, "C:\\a b.txt", false).unwrap();
        assert!(cmd.ends_with("$i.IsReadOnly = $false"), "{cmd}");
    }

    /// B111: a stream keeps its first bytes and says it was cut.
    #[test]
    fn stream_stops_at_the_limit_and_marks_it() {
        let mut full = super::Stream::default();
        full.push(&vec![b'a'; super::OUTPUT_LIMIT]);
        assert!(!full.truncated);
        assert_eq!(full.text(None).len(), super::OUTPUT_LIMIT);
        full.push(b"b");
        full.push(b"c");
        assert!(full.truncated);
        assert_eq!(full.bytes.len(), super::OUTPUT_LIMIT);
        assert!(full
            .text(None)
            .ends_with(&format!("a{}", super::TRUNCATED_MARKER)));
    }

    use super::*;

    /// B92: the host's `proxy_jump` wins over ssh_config; `none` is direct.
    #[test]
    fn proxy_jump_setting_overrides_ssh_config() {
        let config =
            crate::config::ssh_config::parse_ssh_config_content("Host a\n ProxyJump from-file\n")
                .unwrap();
        let jump = |s: Option<&str>| effective_jump("a", &s.map(String::from), &config);
        assert_eq!(jump(None).as_deref(), Some("from-file"));
        assert_eq!(jump(Some("")).as_deref(), Some("from-file"));
        assert_eq!(jump(Some("mine,next")).as_deref(), Some("mine"));
        assert_eq!(jump(Some("none")), None);
    }

    /// B92, B118: one `ssh_host` through two jump hosts is refused.
    #[tokio::test]
    async fn shared_ssh_host_with_different_jumps_is_refused() {
        let host = |name: &str, jump: &str| {
            let mut h = HostEntry::placeholder(name, "shared.invalid");
            h.proxy_jump = Some(jump.to_string());
            Arc::new(h)
        };
        let pool = RusshSessionPool::setup(&[host("a", "x"), host("b", "y")], 1, 2, None)
            .await
            .unwrap();
        let failed = pool.failed_hosts();
        assert_eq!(failed.len(), 1);
        assert!(failed[0].1.contains("different proxy_jump"), "{failed:?}");
    }

    /// B97: every address is tried (`localhost` is often `::1` first).
    #[tokio::test]
    async fn tcp_connect_tries_each_address() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        tcp_connect("localhost", port, Duration::from_secs(5))
            .await
            .unwrap();
    }
    use tokio::sync::Mutex;

    #[test]
    fn test_remote_output_success_flag() {
        let out = RemoteOutput {
            stdout: "hello\n".to_string(),
            stderr: String::new(),
            exit_code: Some(0),
            success: true,
            truncated: false,
        };
        assert!(out.success);
        assert_eq!(out.stdout.trim(), "hello");
    }

    #[test]
    fn test_remote_output_failure_flag() {
        let out = RemoteOutput {
            stdout: String::new(),
            stderr: "not found\n".to_string(),
            exit_code: Some(127),
            success: false,
            truncated: false,
        };
        assert!(!out.success);
        assert_eq!(out.exit_code, Some(127));
    }

    #[test]
    fn test_remote_output_no_exit_code() {
        let out = RemoteOutput {
            stdout: String::new(),
            stderr: String::new(),
            exit_code: None,
            success: false,
            truncated: false,
        };
        assert!(!out.success);
        assert!(out.exit_code.is_none());
    }

    #[test]
    fn test_remote_output_debug_clone() {
        let out = RemoteOutput {
            stdout: "data".to_string(),
            stderr: "err".to_string(),
            exit_code: Some(1),
            success: false,
            truncated: false,
        };
        let cloned = out.clone();
        assert_eq!(cloned.stdout, "data");
        assert_eq!(cloned.stderr, "err");
        let debug_str = format!("{:?}", out);
        assert!(debug_str.contains("data"));
    }

    #[test]
    fn test_ssh_handler_fields() {
        let handler = SshHandler {
            hostname: "example.com".to_string(),
            port: 2222,
        };
        assert_eq!(handler.hostname, "example.com");
        assert_eq!(handler.port, 2222);
    }

    #[test]
    fn test_ssh_handler_with_default_port() {
        let handler = SshHandler {
            hostname: "myhost".to_string(),
            port: 22,
        };
        assert_eq!(handler.port, 22);
    }

    #[test]
    fn test_sftp_capable_excludes_failed_from_all_sessions() {
        let session_keys: Vec<String> = vec!["alpha".into(), "beta".into(), "gamma".into()];
        let sftp_failed: Vec<(String, String)> =
            vec![("beta".into(), "sftp subsystem not found".into())];
        let failed_set: std::collections::HashSet<&str> =
            sftp_failed.iter().map(|(n, _)| n.as_str()).collect();
        let capable: Vec<String> = session_keys
            .iter()
            .filter(|n| !failed_set.contains(n.as_str()))
            .cloned()
            .collect();
        assert_eq!(capable.len(), 2);
        assert!(capable.contains(&String::from("alpha")));
        assert!(capable.contains(&String::from("gamma")));
        assert!(!capable.contains(&String::from("beta")));
    }

    #[test]
    fn test_sftp_capable_empty_failed_list() {
        let session_keys: Vec<String> = vec!["x".into(), "y".into()];
        let sftp_failed: Vec<(String, String)> = Vec::new();
        let failed_set: std::collections::HashSet<&str> =
            sftp_failed.iter().map(|(n, _)| n.as_str()).collect();
        let capable: Vec<String> = session_keys
            .iter()
            .filter(|n| !failed_set.contains(n.as_str()))
            .cloned()
            .collect();
        assert_eq!(capable.len(), 2);
    }

    #[test]
    fn test_sftp_capable_all_failed() {
        let session_keys: Vec<String> = vec!["only-one".into()];
        let sftp_failed: Vec<(String, String)> = vec![("only-one".into(), "error".into())];
        let failed_set: std::collections::HashSet<&str> =
            sftp_failed.iter().map(|(n, _)| n.as_str()).collect();
        let capable: Vec<String> = session_keys
            .iter()
            .filter(|n| !failed_set.contains(n.as_str()))
            .cloned()
            .collect();
        assert!(capable.is_empty());
    }

    #[test]
    fn test_proxy_alias_resolved_from_config() {
        let resolved = crate::config::ssh_config::resolve_host("nonexistent-xyz-direct");
        let r = resolved.unwrap();
        assert!(
            r.proxy_jump.is_none(),
            "Host not in config should have no ProxyJump"
        );
    }

    #[tokio::test]
    async fn test_lazy_cache_reuses_value_for_same_key() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache: LazyCache<u32> = LazyCache::new();
        let counter = Arc::new(AtomicUsize::new(0));

        let c = Arc::clone(&counter);
        let v1 = cache
            .get_or_try_insert_with("host-a", move || {
                let c = Arc::clone(&c);
                async move {
                    let n = c.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, std::convert::Infallible>(n as u32 + 100)
                }
            })
            .await
            .expect("first open");

        let c = Arc::clone(&counter);
        let v2 = cache
            .get_or_try_insert_with("host-a", move || {
                let c = Arc::clone(&c);
                async move {
                    let n = c.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, std::convert::Infallible>(n as u32 + 100)
                }
            })
            .await
            .expect("cache hit");

        // Same Arc contents returned both times; opener ran exactly once.
        assert_eq!(*v1, 100);
        assert_eq!(*v2, 100);
        assert!(Arc::ptr_eq(&v1, &v2));
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_lazy_cache_distinct_keys_get_distinct_values() {
        let cache: LazyCache<String> = LazyCache::new();

        let a = cache
            .get_or_try_insert_with("a", || async {
                Ok::<_, std::convert::Infallible>("A".to_string())
            })
            .await
            .unwrap();
        let b = cache
            .get_or_try_insert_with("b", || async {
                Ok::<_, std::convert::Infallible>("B".to_string())
            })
            .await
            .unwrap();

        assert_eq!(a.as_str(), "A");
        assert_eq!(b.as_str(), "B");
        assert_eq!(cache.inner.lock().await.len(), 2);
    }

    /// B30: after `remove`, the next lookup opens a fresh value (the SFTP
    /// channel of a replaced connection is never reused).
    #[tokio::test]
    async fn test_lazy_cache_remove_forces_reopen() {
        let cache: LazyCache<u32> = LazyCache::new();
        let first = cache
            .get_or_try_insert_with("h", || async { Ok::<_, std::convert::Infallible>(1) })
            .await
            .unwrap();
        cache.remove("h").await;
        let second = cache
            .get_or_try_insert_with("h", || async { Ok::<_, std::convert::Infallible>(2) })
            .await
            .unwrap();
        assert_eq!((*first, *second), (1, 2));
    }

    #[tokio::test]
    async fn test_lazy_cache_propagates_opener_error() {
        let cache: LazyCache<u32> = LazyCache::new();

        let err: Result<Arc<u32>, &'static str> = cache
            .get_or_try_insert_with("missing", || async { Err("boom") })
            .await;

        assert!(err.is_err());
        assert_eq!(err.unwrap_err(), "boom");
        assert!(cache.inner.lock().await.is_empty());
    }

    #[test]
    fn test_keepalive_config_sends_packets_every_30s() {
        let config = client::Config {
            inactivity_timeout: None,
            keepalive_interval: Some(Duration::from_secs(30)),
            ..<client::Config as Default>::default()
        };
        assert_eq!(
            config.keepalive_interval,
            Some(Duration::from_secs(30)),
            "keepalive_interval must be set so aggressive ClientAliveInterval hosts stay connected"
        );
        assert_eq!(
            config.inactivity_timeout, None,
            "inactivity_timeout must remain None — we never proactively close idle sessions"
        );
    }

    #[tokio::test]
    async fn joinset_drain_completes_all_tasks_before_returning() {
        // Regression for G3: confirms that switching from `Vec<JoinHandle>` +
        // sequential `await` to `JoinSet::join_next()` still drains every
        // spawned task before the function returns. The drain loop must not
        // short-circuit on the first result; partial drains would leave
        // unprocessed work behind.
        let counter = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = std::sync::Arc::new(Mutex::new(Vec::new()));

        let mut set = tokio::task::JoinSet::new();
        for i in 0..16usize {
            let counter = std::sync::Arc::clone(&counter);
            let observed = std::sync::Arc::clone(&observed);
            set.spawn(async move {
                // Stagger completion so join order != spawn order.
                tokio::time::sleep(std::time::Duration::from_millis(15 - (i as u64 % 8))).await;
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                observed.lock().await.push(i);
                i
            });
        }

        let mut collected = Vec::new();
        while let Some(joined) = set.join_next().await {
            collected.push(joined.unwrap());
        }

        // Every task ran (counter at 16) and every result was observed.
        assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 16);
        assert_eq!(collected.len(), 16);
        collected.sort_unstable();
        assert_eq!(collected, (0..16).collect::<Vec<_>>());
    }

    #[cfg(test)]
    mod b27_timeout_tests {
        use super::*;

        #[tokio::test]
        async fn silent_server_fails_within_timeout() {
            // Accepts TCP but never sends a banner.
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = l.local_addr().unwrap().port();
            tokio::spawn(async move {
                let _held = l.accept().await;
                std::future::pending::<()>().await
            });
            let cfg = ResolvedHostConfig {
                alias: "t".into(),
                hostname: "127.0.0.1".into(),
                port,
                user: "u".into(),
                identity_files: vec![],
                proxy_jump: None,
                identities_only: true,
            };
            let start = std::time::Instant::now();
            let r = connect_direct(
                &cfg,
                Duration::from_millis(300),
                &SharedPassphraseCache::default(),
                None,
            )
            .await;
            assert!(r.is_err());
            assert!(
                start.elapsed() < Duration::from_secs(3),
                "{:?}",
                start.elapsed()
            );
        }
    }
}
