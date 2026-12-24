//! Uploads and downloads against OpenSSH's `sftp-server`, run as a child
//! process and spoken to over its stdin and stdout (B113).

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use russh_sftp::client::SftpSession;
use tokio::process::{Child, Command};

use super::sftp::{download, follow_links, rename_channel_over, sftp_over, upload, RenameChannel};

const TIMEOUT: Duration = Duration::from_secs(10);
const MTIME: u32 = 1_600_000_000;

/// Where macOS, Debian, Fedora and Arch put it.
const SERVERS: [&str; 4] = [
    "/usr/libexec/sftp-server",
    "/usr/lib/openssh/sftp-server",
    "/usr/libexec/openssh/sftp-server",
    "/usr/lib/ssh/sftp-server",
];

/// The server binary; `None` skips the test, but never on CI.
fn server() -> Option<&'static str> {
    let found = SERVERS.into_iter().find(|p| Path::new(p).exists());
    if found.is_none() {
        assert!(std::env::var_os("CI").is_none(), "no sftp-server on CI");
        eprintln!("skipped: no sftp-server");
    }
    found
}

fn spawn(server: &str) -> (Child, impl tokio::io::AsyncRead + tokio::io::AsyncWrite) {
    let mut child = Command::new(server)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let stream = tokio::io::join(child.stdout.take().unwrap(), child.stdin.take().unwrap());
    (child, stream)
}

struct Server {
    _children: (Child, Child),
    sftp: SftpSession,
    rename: RenameChannel,
    dir: tempfile::TempDir,
}

impl Server {
    async fn start() -> Option<Self> {
        let server = server()?;
        let (a, stream) = spawn(server);
        let sftp = sftp_over(stream, TIMEOUT).await.unwrap();
        let (b, stream) = spawn(server);
        let rename = rename_channel_over(stream, TIMEOUT)
            .await
            .unwrap()
            .expect("OpenSSH has posix-rename");
        Some(Self {
            _children: (a, b),
            sftp,
            rename,
            dir: tempfile::tempdir().unwrap(),
        })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn file(&self, name: &str, content: &str, mode: u32) -> PathBuf {
        let path = self.path(name);
        std::fs::write(&path, content).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    async fn upload(
        &self,
        atomic: bool,
        local: &Path,
        dest: &Path,
        mode: Option<u32>,
    ) -> anyhow::Result<()> {
        upload(
            &self.sftp,
            atomic.then_some(&self.rename),
            local,
            dest.to_str().unwrap(),
            mode,
            Some(MTIME),
            TIMEOUT,
        )
        .await
    }

    fn leftovers(&self) -> Vec<String> {
        std::fs::read_dir(self.dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".sshi-tmp."))
            .collect()
    }
}

fn mode_of(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

#[tokio::test]
async fn upload_creates_and_replaces_with_and_without_atomic_rename() {
    let Some(s) = Server::start().await else {
        return;
    };
    let local = s.file("local", "new", 0o644);
    for atomic in [true, false] {
        // B111: missing parents are created, existing ones accepted.
        let fresh = s.path(&format!("sub-{atomic}/nested/fresh"));
        s.upload(atomic, &local, &fresh, Some(0o750)).await.unwrap();
        s.upload(atomic, &local, &fresh, Some(0o750)).await.unwrap();
        assert_eq!(std::fs::read_to_string(&fresh).unwrap(), "new");
        assert_eq!(mode_of(&fresh), 0o750);
        let mtime = std::fs::metadata(&fresh).unwrap().modified().unwrap();
        assert_eq!(
            mtime,
            std::time::UNIX_EPOCH + Duration::from_secs(MTIME.into())
        );

        let existing = s.file(&format!("existing-{atomic}"), "old", 0o600);
        s.upload(atomic, &local, &existing, Some(0o640))
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "new");
        assert_eq!(mode_of(&existing), 0o640);
    }
    assert!(s.leftovers().is_empty(), "{:?}", s.leftovers());
}

/// The pool passes the replaced file's mode and the link's target on.
#[tokio::test]
async fn follow_links_finds_the_target_and_its_mode() {
    let Some(s) = Server::start().await else {
        return;
    };
    let target = s.file("target", "old", 0o604);
    std::os::unix::fs::symlink("target", s.path("link")).unwrap();
    let link = s.path("link");
    let (dest, mode) = follow_links(&s.sftp, link.to_str().unwrap(), TIMEOUT)
        .await
        .unwrap();
    assert_eq!(Path::new(&dest), target);
    assert_eq!(mode, Some(0o604));
}

#[tokio::test]
async fn failed_upload_says_why_and_leaves_no_temp_file() {
    let Some(s) = Server::start().await else {
        return;
    };
    let local = s.file("local", "new", 0o644);
    for atomic in [true, false] {
        // A directory with something in it cannot be replaced by a file.
        let dest = s.path(&format!("dir-{atomic}"));
        std::fs::create_dir(&dest).unwrap();
        std::fs::write(dest.join("keep"), "x").unwrap();
        let err = s.upload(atomic, &local, &dest, None).await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.starts_with("SFTP upload failed for "), "{msg}");
        assert!(
            msg.len() > msg.find("dir-").unwrap() + 12,
            "no cause: {msg}"
        );
        assert_eq!(std::fs::read_to_string(dest.join("keep")).unwrap(), "x");
    }
    assert!(s.leftovers().is_empty(), "{:?}", s.leftovers());
}

#[tokio::test]
async fn download_copies_content_time_and_mode() {
    let Some(s) = Server::start().await else {
        return;
    };
    let remote = s.file("remote", "body", 0o751);
    let local = s.path("got");
    let attrs = download(
        &s.sftp,
        remote.to_str().unwrap(),
        &local,
        "/nowhere",
        TIMEOUT,
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(&local).unwrap(), "body");
    assert_eq!(attrs.mode, Some(0o751));
    assert!(attrs.mtime.is_some());
}
