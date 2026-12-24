//! SSH authentication chain: public key + password fallback with passphrase caching.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use russh::client::{AuthResult, Handle, KeyboardInteractiveAuthResponse};
use russh::keys::{PrivateKey, PrivateKeyWithHashAlg};
use russh::{MethodKind, MethodSet};
use zeroize::Zeroize;

use super::session_pool::SshHandler;

/// A string that zeroizes its contents on drop.
#[derive(Clone)]
pub struct SecretString(String);

/// Redacted: never prints the secret.
impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretString(***)")
    }
}

impl SecretString {
    pub fn new(s: String) -> Self {
        Self(s)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// Per-process passphrase cache: key_path → passphrase.
/// Avoids re-prompting for the same key file within a single run.
pub type PassphraseCache = HashMap<PathBuf, SecretString>;

/// One cache shared by every host in a connect batch. Its lock is also held
/// across each credential prompt, so prompts are serialized and a host
/// waiting on the lock reuses a passphrase another host just entered.
pub type SharedPassphraseCache = Arc<tokio::sync::Mutex<PassphraseCache>>;

/// A request sent from the SSH auth layer to the TUI to prompt the user for a
/// credential (passphrase or password). The responder is a oneshot channel; the
/// TUI sends the entered value back through it.
#[derive(Debug)]
pub struct SshAuthRequest {
    pub prompt: String,
    /// Show what is typed: the server says the answer is not secret.
    pub echo: bool,
    pub responder: tokio::sync::oneshot::Sender<String>,
}

/// Channel sender used to forward `SshAuthRequest` values to the TUI.
pub type SshAuthSender = tokio::sync::mpsc::UnboundedSender<SshAuthRequest>;

/// Attempt to authenticate `handle` as `user` against `host_name`.
///
/// Auth chain (OpenSSH order, B20):
/// 1. ssh-agent keys via `SSH_AUTH_SOCK` (Unix). With `identities_only`, only
///    agent keys whose public half matches a listed identity's `.pub` file.
/// 2. Each identity file that loads without a passphrase.
/// 3. Each identity file that exists and is encrypted: prompt for its
///    passphrase (cached per path).
/// 4. `keyboard-interactive`, showing each prompt the server sends.
/// 5. Password prompt.
///
/// Steps 4 and 5 are skipped when `identities_only` is set, unless a key was
/// accepted and the server asks for another method (two-factor). After such a
/// partial success, keys are tried only while the server still lists
/// `publickey`.
///
/// `identity_files` already holds the OpenSSH default keys when no
/// `IdentityFile` is configured (`ParsedSshConfig::query`).
///
/// When `auth_sender` is `Some`, credential prompts are routed through the
/// TUI auth bridge (`SshAuthRequest` over the supplied mpsc, reply via the
/// embedded oneshot). When `None`, the CLI path uses `rpassword` directly.
#[allow(clippy::too_many_arguments)]
pub async fn authenticate(
    handle: &mut Handle<SshHandler>,
    user: &str,
    host_name: &str,
    identity_files: &[PathBuf],
    identities_only: bool,
    cache: &SharedPassphraseCache,
    auth_sender: Option<&SshAuthSender>,
    timeout: Duration,
) -> Result<()> {
    // RSA keys need the server's preferred SHA-2 signature hash (rsa-sha2-*).
    let rsa_hash = net(timeout, handle.best_supported_rsa_hash())
        .await?
        .context("Public key authentication error")?
        .flatten();

    // Ask what the server accepts, so a password is only requested if it
    // takes one (B97).
    let mut progress = Progress {
        methods: MethodSet::empty(),
        partial: false,
    };
    let none = net(timeout, handle.authenticate_none(user))
        .await?
        .context("Authentication failed")?;
    if progress.record(none) {
        return Ok(());
    }

    // Step 1: ssh-agent
    #[cfg(unix)]
    if try_agent(
        handle,
        user,
        identity_files,
        identities_only,
        rsa_hash,
        &mut progress,
        timeout,
    )
    .await?
    {
        tracing::debug!(host = host_name, user, "authenticated via ssh-agent");
        return Ok(());
    }

    // Step 2: identity files that need no passphrase
    for path in identity_files {
        if progress.keys_done() {
            break;
        }
        if let Ok(key) = russh::keys::load_secret_key(path, None) {
            if progress.record(try_pubkey(handle, user, key, rsa_hash, timeout).await?) {
                tracing::debug!(host = host_name, user, key = %path.display(), "authenticated via key");
                return Ok(());
            }
            tracing::debug!(host = host_name, key = %path.display(), "key not enough");
        }
    }

    // Step 3: encrypted identity files — prompt for the passphrase
    for path in identity_files.iter().filter(|p| is_encrypted_key(p)) {
        if progress.keys_done() {
            break;
        }
        if let Some(key) = unlock_key(cache, path, auth_sender).await? {
            if progress.record(try_pubkey(handle, user, key, rsa_hash, timeout).await?) {
                tracing::debug!(host = host_name, user, key = %path.display(), "authenticated via encrypted key");
                return Ok(());
            }
            tracing::debug!(host = host_name, key = %path.display(), "encrypted key not enough");
        }
    }

    // Steps 4 and 5: each once, and once more after a partial success. The
    // bound stops a server that reports partial success for ever.
    let (mut tried_interactive, mut tried_password) = (false, false);
    for _ in 0..6 {
        if identities_only && !progress.partial {
            break;
        }
        let was_partial = progress.partial;
        progress.partial = false;
        let success =
            if !tried_interactive && progress.methods.contains(&MethodKind::KeyboardInteractive) {
                tried_interactive = true;
                try_keyboard_interactive(
                    handle,
                    user,
                    host_name,
                    cache,
                    auth_sender,
                    &mut progress,
                    timeout,
                )
                .await?
            } else if !tried_password && progress.methods.contains(&MethodKind::Password) {
                tried_password = true;
                let prompt = password_prompt(user, host_name);
                let password = {
                    let _one_prompt_at_a_time = cache.lock().await;
                    prompt_credential(prompt, false, auth_sender).await?
                };
                let result = net(
                    timeout,
                    handle.authenticate_password(user, password.as_str()),
                )
                .await?
                .context("Password authentication failed")?;
                progress.record(result)
            } else {
                break;
            };
        if success {
            tracing::debug!(host = host_name, user, "authenticated interactively");
            return Ok(());
        }
        if progress.partial {
            (tried_interactive, tried_password) = (false, false);
        }
        progress.partial |= was_partial;
    }

    anyhow::bail!("All authentication methods exhausted for user '{}'", user)
}

/// What the server has said so far about how to get in.
struct Progress {
    /// Methods it listed in its last refusal.
    methods: MethodSet,
    /// A method was accepted and more are required.
    partial: bool,
}

impl Progress {
    /// Note one answer; `true` when authentication is complete.
    fn record(&mut self, result: AuthResult) -> bool {
        match result {
            AuthResult::Success => true,
            AuthResult::Failure {
                remaining_methods,
                partial_success,
            } => {
                self.methods = remaining_methods;
                self.partial |= partial_success;
                false
            }
        }
    }

    /// A key was accepted and the server now wants something else.
    fn keys_done(&self) -> bool {
        self.partial && !self.methods.contains(&MethodKind::PublicKey)
    }
}

/// Most `keyboard-interactive` rounds and prompts per round a server gets.
const MAX_INTERACTIVE_ROUNDS: usize = 8;
const MAX_INTERACTIVE_PROMPTS: usize = 8;

/// One `keyboard-interactive` exchange. The prompt lock is held from the first
/// question to the end, so another host's prompts do not interleave.
async fn try_keyboard_interactive(
    handle: &mut Handle<SshHandler>,
    user: &str,
    host_name: &str,
    cache: &SharedPassphraseCache,
    auth_sender: Option<&SshAuthSender>,
    progress: &mut Progress,
    timeout: Duration,
) -> Result<bool> {
    let failed = "Keyboard-interactive authentication failed";
    let mut reply = net(
        timeout,
        handle.authenticate_keyboard_interactive_start(user, None),
    )
    .await?
    .context(failed)?;
    let mut one_prompt_at_a_time = None;
    for _ in 0..MAX_INTERACTIVE_ROUNDS {
        let (name, instructions, prompts) = match reply {
            KeyboardInteractiveAuthResponse::Success => return Ok(true),
            KeyboardInteractiveAuthResponse::Failure {
                remaining_methods,
                partial_success,
            } => {
                return Ok(progress.record(AuthResult::Failure {
                    remaining_methods,
                    partial_success,
                }))
            }
            KeyboardInteractiveAuthResponse::InfoRequest {
                name,
                instructions,
                prompts,
            } => (name, instructions, prompts),
        };
        anyhow::ensure!(
            prompts.len() <= MAX_INTERACTIVE_PROMPTS,
            "server asked {} questions at once",
            prompts.len()
        );
        let mut answers = Vec::with_capacity(prompts.len());
        for (i, p) in prompts.iter().enumerate() {
            if one_prompt_at_a_time.is_none() {
                one_prompt_at_a_time = Some(cache.lock().await);
            }
            let heading = if i == 0 {
                [name.as_str(), instructions.as_str()]
            } else {
                ["", ""]
            };
            let prompt = interactive_prompt(user, host_name, heading, &p.prompt);
            let answer = prompt_credential(prompt, p.echo, auth_sender).await?;
            answers.push(answer.as_str().to_string());
        }
        reply = net(
            timeout,
            handle.authenticate_keyboard_interactive_respond(answers),
        )
        .await?
        .context(failed)?;
    }
    Ok(false)
}

/// Server text is untrusted: escape control characters, bound its length and
/// say which host is asking.
fn interactive_prompt(user: &str, host_name: &str, heading: [&str; 2], prompt: &str) -> String {
    let mut out = String::new();
    for line in heading.iter().filter(|s| !s.trim().is_empty()) {
        out.push_str(&crate::util::sanitize(&crate::util::truncate(
            line.trim_end(),
            200,
        )));
        out.push('\n');
    }
    out.push_str(&format!(
        "{user}@{host_name} {}",
        crate::util::sanitize(&crate::util::truncate(prompt, 200))
    ));
    out
}

/// Try every key held by the agent at `SSH_AUTH_SOCK`. Agent errors are
/// non-fatal: the chain continues with identity files.
#[cfg(unix)]
async fn try_agent(
    handle: &mut Handle<SshHandler>,
    user: &str,
    identity_files: &[PathBuf],
    identities_only: bool,
    rsa_hash: Option<russh::keys::HashAlg>,
    progress: &mut Progress,
    timeout: Duration,
) -> Result<bool> {
    use russh::keys::agent::{client::AgentClient, AgentIdentity};
    // A silent agent socket is skipped after `timeout` (B97).
    let listing = async {
        let mut agent = AgentClient::connect_env().await.ok()?;
        let identities = agent.request_identities().await.ok()?;
        Some((agent, identities))
    };
    let Ok(Some((mut agent, mut identities))) = tokio::time::timeout(timeout, listing).await else {
        return Ok(false);
    };
    let allowed: Vec<russh::keys::PublicKey> = identity_files
        .iter()
        .filter_map(|p| {
            let mut pub_path = p.clone().into_os_string();
            pub_path.push(".pub");
            russh::keys::PublicKey::read_openssh_file(Path::new(&pub_path)).ok()
        })
        .collect();
    // Keys named by `IdentityFile` go first: the server may stop after a few
    // attempts (`MaxAuthTries`, B97).
    identities.sort_by_key(|id| match id {
        AgentIdentity::PublicKey { key, .. } => allowed
            .iter()
            .position(|a| a.key_data() == key.key_data())
            .unwrap_or(allowed.len()),
        _ => allowed.len(),
    });
    for id in identities {
        if progress.keys_done() {
            break;
        }
        let AgentIdentity::PublicKey { key, .. } = id else {
            continue;
        };
        if identities_only && !allowed.iter().any(|a| a.key_data() == key.key_data()) {
            continue;
        }
        let hash = if key.algorithm().is_rsa() {
            rsa_hash
        } else {
            None
        };
        match net(
            timeout,
            handle.authenticate_publickey_with(user, key, hash, &mut agent),
        )
        .await?
        {
            Ok(r) => {
                if progress.record(r) {
                    return Ok(true);
                }
            }
            Err(e) => tracing::debug!("ssh-agent auth attempt failed: {e}"),
        }
    }
    Ok(false)
}

/// Decrypt encrypted key `path`, prompting at most once per batch. Holds the
/// shared cache lock across the prompt and the decrypt, so concurrent hosts
/// wait and reuse the answer. Only a passphrase that decrypts is cached; an
/// empty answer skips the key.
async fn unlock_key(
    cache: &SharedPassphraseCache,
    path: &Path,
    auth_sender: Option<&SshAuthSender>,
) -> Result<Option<PrivateKey>> {
    let mut cache = cache.lock().await;
    if let Some(pp) = cache.get(path) {
        return Ok(russh::keys::load_secret_key(path, Some(pp.as_str())).ok());
    }
    let prompt = format!("Enter passphrase for {}: ", path.display());
    let secret = prompt_credential(prompt, false, auth_sender).await?;
    if secret.as_str().is_empty() {
        return Ok(None);
    }
    match russh::keys::load_secret_key(path, Some(secret.as_str())) {
        Ok(key) => {
            cache.insert(path.to_path_buf(), secret);
            Ok(Some(key))
        }
        Err(e) => {
            tracing::debug!("passphrase did not decrypt {}: {e}", path.display());
            Ok(None)
        }
    }
}

/// Whether `path` is a private key that needs a passphrase. Missing,
/// unreadable, or unparsable files are not, so they never trigger a prompt.
fn is_encrypted_key(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    if text.contains("Proc-Type: 4,ENCRYPTED") || text.contains("BEGIN ENCRYPTED PRIVATE KEY") {
        return true; // legacy PEM / PKCS#8
    }
    russh::keys::PrivateKey::from_openssh(&text)
        .map(|k| k.is_encrypted())
        .unwrap_or(false)
}

/// Resolve a credential prompt to a `SecretString`, either via the TUI auth
/// bridge (when `sender` is `Some`) or via `rpassword` on the CLI path.
async fn prompt_credential(
    prompt: String,
    echo: bool,
    sender: Option<&SshAuthSender>,
) -> Result<SecretString> {
    match sender {
        Some(tx) => {
            let (responder, receiver) = tokio::sync::oneshot::channel::<String>();
            tx.send(SshAuthRequest {
                prompt,
                echo,
                responder,
            })
            .map_err(|_| anyhow::anyhow!("TUI auth bridge closed before prompt was sent"))?;
            await_credential(receiver, auth_popup_timeout()).await
        }
        None => {
            // Blocking TTY read: keep it off the async worker threads.
            let p = prompt.clone();
            let pw = tokio::task::spawn_blocking(move || {
                if echo {
                    prompt_visible(&p)
                } else {
                    rpassword::prompt_password(&p)
                }
            })
            .await
            .context("credential prompt task failed")?
            .with_context(|| format!("Failed to read credential: {prompt}"))?;
            Ok(SecretString::new(pw))
        }
    }
}

/// Ask on the terminal with the answer visible, like `rpassword` does for
/// hidden ones: through the controlling terminal, not a redirected stdin.
fn prompt_visible(prompt: &str) -> std::io::Result<String> {
    use std::io::{BufRead, Write};
    #[cfg(unix)]
    let (input, mut output) = {
        let tty = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")?;
        (tty.try_clone()?, tty)
    };
    #[cfg(not(unix))]
    let (input, mut output) = (std::io::stdin(), std::io::stderr());
    write!(output, "{prompt}")?;
    output.flush()?;
    let mut line = String::new();
    #[cfg(unix)]
    std::io::BufReader::new(input).read_line(&mut line)?;
    #[cfg(not(unix))]
    input.lock().read_line(&mut line)?;
    line.truncate(line.trim_end_matches(['\r', '\n']).len());
    Ok(line)
}

/// How long a TUI credential popup may stay unanswered (ADR 0001 §c).
pub const AUTH_POPUP_TIMEOUT: Duration = Duration::from_secs(120);

/// `AUTH_POPUP_TIMEOUT`, overridable in debug builds via
/// `SSHI_AUTH_PROMPT_TIMEOUT_SECS` for end-to-end tests.
fn auth_popup_timeout() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(s) = std::env::var("SSHI_AUTH_PROMPT_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return Duration::from_secs(s);
    }
    AUTH_POPUP_TIMEOUT
}

/// Wait for the TUI popup's answer, failing after `timeout`. Dropping the
/// receiver (timeout or operation cancel) lets the TUI discard the popup.
async fn await_credential(
    receiver: tokio::sync::oneshot::Receiver<String>,
    timeout: Duration,
) -> Result<SecretString> {
    match tokio::time::timeout(timeout, receiver).await {
        Ok(Ok(credential)) => Ok(SecretString::new(credential)),
        Ok(Err(_)) => anyhow::bail!("TUI auth bridge dropped responder without replying"),
        Err(_) => anyhow::bail!("credential prompt timed out after {}s", timeout.as_secs()),
    }
}

fn password_prompt(user: &str, host_name: &str) -> String {
    format!("{}@{} password: ", user, host_name)
}

/// Bound one server round-trip of the auth exchange by `timeout`. Only
/// network calls are wrapped, so time spent at a credential prompt never
/// counts against it.
async fn net<F: std::future::Future>(timeout: Duration, fut: F) -> Result<F::Output> {
    tokio::time::timeout(timeout, fut).await.map_err(|_| {
        anyhow::anyhow!(
            "Authentication timed out (server did not answer within {}s)",
            timeout.as_secs()
        )
    })
}

/// Try public-key auth with a loaded key.
async fn try_pubkey(
    handle: &mut Handle<SshHandler>,
    user: &str,
    key: PrivateKey,
    rsa_hash: Option<russh::keys::HashAlg>,
    timeout: Duration,
) -> Result<AuthResult> {
    let key = PrivateKeyWithHashAlg::new(Arc::new(key), rsa_hash);
    net(timeout, handle.authenticate_publickey(user, key))
        .await?
        .context("Public key authentication error")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[cfg(unix)]
    #[test]
    fn is_encrypted_key_only_for_real_encrypted_keys() {
        let t = tempfile::tempdir().unwrap();
        let keygen = |name: &str, pw: &str| {
            let p = t.path().join(name);
            let ok = std::process::Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", pw, "-f"])
                .arg(&p)
                .status()
                .unwrap()
                .success();
            assert!(ok);
            p
        };
        let plain = keygen("plain", "");
        let enc = keygen("enc", "pw");
        let pem = t.path().join("pem");
        std::fs::write(
            &pem,
            "-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\n",
        )
        .unwrap();

        assert!(!is_encrypted_key(&plain));
        assert!(is_encrypted_key(&enc));
        assert!(is_encrypted_key(&pem));
        assert!(!is_encrypted_key(&t.path().join("missing")));
    }

    #[test]
    fn test_secret_string_new_and_as_str() {
        let s = SecretString::new("hello".to_string());
        assert_eq!(s.as_str(), "hello");
    }

    #[test]
    fn test_secret_string_clone_shares_value() {
        let s = SecretString::new("secret".to_string());
        let c = s.clone();
        assert_eq!(c.as_str(), "secret");
    }

    #[test]
    fn test_secret_string_debug() {
        let s = SecretString::new("hidden".to_string());
        let debug_str = format!("{:?}", s);
        assert!(!debug_str.contains("hidden"), "{debug_str}");
        assert_eq!(debug_str, "SecretString(***)");
        // Containers holding secrets must not leak them either.
        let mut cache: PassphraseCache = HashMap::new();
        cache.insert(PathBuf::from("/k"), s);
        assert!(!format!("{cache:?}").contains("hidden"));
    }

    #[test]
    fn test_passphrase_cache_set_and_get() {
        let mut cache: PassphraseCache = HashMap::new();
        let key = PathBuf::from("/home/user/.ssh/id_rsa");
        let secret = SecretString::new("mypassphrase".to_string());
        cache.insert(key.clone(), secret);

        assert!(cache.contains_key(&key));
        let retrieved = cache.get(&key).unwrap();
        assert_eq!(retrieved.as_str(), "mypassphrase");
    }

    #[test]
    fn test_passphrase_cache_different_keys_independent() {
        let mut cache: PassphraseCache = HashMap::new();
        let key_a = PathBuf::from("/home/user/.ssh/id_rsa");
        let key_b = PathBuf::from("/home/user/.ssh/id_ed25519");
        cache.insert(key_a.clone(), SecretString::new("pass_a".to_string()));
        cache.insert(key_b.clone(), SecretString::new("pass_b".to_string()));

        assert_eq!(cache.get(&key_a).unwrap().as_str(), "pass_a");
        assert_eq!(cache.get(&key_b).unwrap().as_str(), "pass_b");
    }

    #[test]
    fn test_passphrase_cache_missing_key_returns_none() {
        let cache: PassphraseCache = HashMap::new();
        let key = PathBuf::from("/nonexistent/key");
        assert!(!cache.contains_key(&key));
    }

    #[test]
    fn test_passphrase_cache_empty_path_as_key() {
        let mut cache: PassphraseCache = HashMap::new();
        let empty_key = PathBuf::new();
        cache.insert(empty_key.clone(), SecretString::new("val".to_string()));
        assert_eq!(cache.get(&empty_key).unwrap().as_str(), "val");
    }

    #[test]
    fn interactive_prompt_names_host_and_escapes_server_text() {
        let p = interactive_prompt("u", "web", ["Duo\x1b[2J", ""], "Code: ");
        assert_eq!(p, "Duo\\u{1b}[2J\nu@web Code: ");
    }

    #[test]
    fn keys_stop_only_after_a_partial_success_without_publickey() {
        let mut p = Progress {
            methods: MethodSet::empty(),
            partial: false,
        };
        let refused = |partial_success| AuthResult::Failure {
            remaining_methods: MethodSet::from(&[MethodKind::KeyboardInteractive][..]),
            partial_success,
        };
        assert!(!p.record(refused(false)));
        assert!(!p.keys_done());
        assert!(!p.record(refused(true)));
        assert!(p.keys_done());
        assert!(p.record(AuthResult::Success));
    }

    #[test]
    fn test_password_prompt_contains_real_hostname() {
        let prompt = password_prompt("alice", "web-prod-1");
        assert!(
            prompt.contains("alice"),
            "prompt should contain user: {prompt}"
        );
        assert!(
            prompt.contains("web-prod-1"),
            "prompt should contain resolved hostname: {prompt}",
        );
        assert!(
            !prompt.contains("<host>"),
            "prompt should not contain the literal placeholder: {prompt}",
        );
    }

    #[tokio::test]
    async fn test_auth_sender_path_returns_tui_supplied_credential() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SshAuthRequest>();
        let expected = "tui-supplied-passphrase";

        let responder_task = tokio::spawn(async move {
            let req = rx.recv().await.expect("auth request was sent");
            assert!(
                req.prompt.contains("/fake/key"),
                "prompt should name the key path: {}",
                req.prompt
            );
            req.responder
                .send(expected.to_string())
                .expect("responder accepted");
        });

        let secret = prompt_credential(
            "Enter passphrase for /fake/key: ".to_string(),
            false,
            Some(&tx),
        )
        .await
        .expect("TUI bridge path returns a SecretString");

        responder_task.await.unwrap();
        assert_eq!(secret.as_str(), expected);
    }

    #[tokio::test]
    async fn test_auth_sender_path_returns_error_when_bridge_drops_responder() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SshAuthRequest>();

        let consumer = tokio::spawn(async move {
            // Receive the request then drop the responder without replying,
            // simulating a TUI popup cancel (Esc).
            let req = rx.recv().await.unwrap();
            drop(req.responder);
        });

        let result = prompt_credential(
            "Enter passphrase for /fake/key: ".to_string(),
            false,
            Some(&tx),
        )
        .await;

        consumer.await.unwrap();
        assert!(
            result.is_err(),
            "dropping the responder must surface as an error"
        );
    }

    /// B28: hosts sharing an encrypted key prompt once; a wrong answer is not
    /// cached, so the next host asks again and the right answer then sticks.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shared_cache_prompts_once_for_concurrent_hosts() {
        let t = tempfile::tempdir().unwrap();
        let key = t.path().join("k");
        assert!(std::process::Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "pw", "-f"])
            .arg(&key)
            .status()
            .unwrap()
            .success());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SshAuthRequest>();
        let prompts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = prompts.clone();
        tokio::spawn(async move {
            while let Some(req) = rx.recv().await {
                let i = n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = req
                    .responder
                    .send(if i == 0 { "wrong" } else { "pw" }.into());
            }
        });
        let cache = SharedPassphraseCache::default();
        let tasks: Vec<_> = (0..4)
            .map(|_| {
                let (c, k, tx) = (cache.clone(), key.clone(), tx.clone());
                tokio::spawn(async move { unlock_key(&c, &k, Some(&tx)).await.unwrap().is_some() })
            })
            .collect();
        let mut unlocked = 0;
        for h in tasks {
            unlocked += h.await.unwrap() as usize;
        }
        assert_eq!(
            prompts.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "wrong, then right, then cached"
        );
        assert_eq!(
            unlocked, 3,
            "the host that typed the wrong passphrase skips the key"
        );
    }

    #[tokio::test]
    async fn unanswered_popup_times_out_and_releases_the_prompt_lock() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SshAuthRequest>();
        let cache = SharedPassphraseCache::default();
        let held = tokio::spawn(async move {
            let _lock = rx.recv().await; // keep the request (and its responder) alive, never answer
            std::future::pending::<()>().await
        });
        let c = cache.clone();
        let started = std::time::Instant::now();
        let err = tokio::spawn(async move {
            let _g = c.lock().await;
            let (responder, receiver) = tokio::sync::oneshot::channel::<String>();
            tx.send(SshAuthRequest {
                echo: false,
                prompt: "p".into(),
                responder,
            })
            .unwrap();
            await_credential(receiver, Duration::from_millis(200)).await
        })
        .await
        .unwrap()
        .unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(cache.try_lock().is_ok(), "lock released after timeout");
        held.abort();
    }
}
