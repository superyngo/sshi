//! Remote shell type detection (sh, PowerShell, cmd).

use super::session_pool::SessionPool;
use crate::config::schema::ShellType;

/// Detect shell type using an established session pool.
///
/// Takes a `&dyn SessionPool` so that test code can supply a `MockSessionPool`
/// with canned `exec` responses (audit §2.8 HIGH ×2 — see `host::session_pool`).
pub async fn detect_russh(
    host: &crate::config::schema::HostEntry,
    sessions: &dyn SessionPool,
    timeout: u64,
) -> anyhow::Result<crate::config::schema::ShellType> {
    let mut any_exec_ok = false;

    // Try PowerShell
    if let Ok(o) = sessions
        .exec(&host.ssh_host, "$PSVersionTable.PSVersion.Major", timeout)
        .await
    {
        any_exec_ok = true;
        if o.success && !o.stdout.trim().is_empty() {
            return Ok(ShellType::PowerShell);
        }
    }

    // Try CMD (Windows)
    if let Ok(o) = sessions.exec(&host.ssh_host, "ver", timeout).await {
        any_exec_ok = true;
        if o.success && o.stdout.contains("Windows") {
            return Ok(ShellType::Cmd);
        }
    }

    // Confirm POSIX shell is reachable before defaulting
    if let Ok(o) = sessions.exec(&host.ssh_host, "echo ok", timeout).await {
        any_exec_ok = true;
        if o.success {
            return Ok(ShellType::Sh);
        }
    }

    if !any_exec_ok {
        anyhow::bail!(
            "shell detection failed for {}: all exec attempts returned errors (session may be dropped)",
            host.ssh_host
        );
    }

    // exec succeeded but none of the markers matched — default to Sh
    Ok(ShellType::Sh)
}

/// Get the temporary directory path for a given shell type.
pub fn temp_dir(shell: ShellType) -> &'static str {
    match shell {
        ShellType::Sh => "/tmp",
        ShellType::PowerShell => "$env:TEMP",
        ShellType::Cmd => "%TEMP%",
    }
}

/// Make a command's output arrive as UTF-8, which is how it is decoded (B126).
/// Windows PowerShell otherwise writes in the console code page. Apply it to the
/// command sent, not to the one shown or logged. Cmd hosts are left as they are:
/// `chcp 65001` does not reliably cover cmd's own built-ins.
pub fn utf8_output(shell: ShellType, command: &str) -> String {
    match shell {
        ShellType::PowerShell => {
            format!("[Console]::OutputEncoding=[Text.Encoding]::UTF8; {command}")
        }
        ShellType::Sh | ShellType::Cmd => command.to_string(),
    }
}

/// The command that runs a PowerShell script on a Windows host.
pub fn powershell_script(shell: ShellType, script: &str) -> String {
    match shell {
        ShellType::Cmd => crate::host::quote::ps_in_cmd(script),
        shell => utf8_output(shell, script),
    }
}

/// Wrap a command for sudo execution based on shell type.
///
/// Refuses Windows hosts (PowerShell and Cmd) because `Start-Process -Verb RunAs`
/// and `runas` cannot observe the elevated process exit status or capture stdout/stderr (B31).
pub fn sudo_wrap(shell: ShellType, command: &str) -> anyhow::Result<String> {
    match shell {
        // B105: `sudo` applies to one command only, so a compound line runs in
        // an elevated shell. A single command stays as is, which keeps
        // command-specific sudoers rules working.
        ShellType::Sh if is_compound(command) => Ok(format!(
            "sudo sh -c {}",
            crate::host::quote::quote_arg(shell, command)?
        )),
        ShellType::Sh => Ok(format!("sudo {}", command)),
        ShellType::PowerShell | ShellType::Cmd => {
            anyhow::bail!(
                "--sudo is not supported on {} hosts (cannot observe elevated exit status)",
                shell
            )
        }
    }
}

/// Whether an sh line holds several commands: an unquoted `;`, `|`, `&` or
/// newline that is not part of a redirection such as `2>&1`.
fn is_compound(command: &str) -> bool {
    let mut chars = command.trim().chars().peekable();
    let (mut quote, mut previous) = (None, ' ');
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('\''), _) => {}
            (_, '\\') => {
                chars.next();
            }
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, ';' | '|' | '\n') => return true,
            (None, '&') if !matches!(previous, '>' | '<') && chars.peek() != Some(&'>') => {
                return true
            }
            _ => {}
        }
        previous = c;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::schema::ShellType;

    /// B126: PowerShell hosts are told to answer in UTF-8; others are untouched.
    #[test]
    fn utf8_output_prefixes_powershell_only() {
        assert_eq!(
            utf8_output(ShellType::PowerShell, "dir"),
            "[Console]::OutputEncoding=[Text.Encoding]::UTF8; dir"
        );
        assert_eq!(utf8_output(ShellType::Sh, "ls"), "ls");
        assert_eq!(utf8_output(ShellType::Cmd, "dir"), "dir");
    }

    #[test]
    fn test_temp_dir_sh() {
        assert_eq!(temp_dir(ShellType::Sh), "/tmp");
    }

    #[test]
    fn test_temp_dir_powershell() {
        assert_eq!(temp_dir(ShellType::PowerShell), "$env:TEMP");
    }

    #[test]
    fn test_temp_dir_cmd() {
        assert_eq!(temp_dir(ShellType::Cmd), "%TEMP%");
    }

    #[test]
    fn test_sudo_wrap_sh() {
        let wrapped = sudo_wrap(ShellType::Sh, "apt update").unwrap();
        assert_eq!(wrapped, "sudo apt update");
    }

    /// B105: every command of a compound line is elevated.
    #[test]
    fn sudo_wraps_compound_lines_only() {
        for plain in [
            "ls -l",
            "grep 'a|b;c' f",
            "cmd 2>&1",
            "cmd &>log",
            r"find . -exec x {} \;",
        ] {
            assert_eq!(
                sudo_wrap(ShellType::Sh, plain).unwrap(),
                format!("sudo {plain}")
            );
        }
        for compound in ["a; b", "a && b", "a | b", "a &", "a\nb"] {
            assert_eq!(
                sudo_wrap(ShellType::Sh, compound).unwrap(),
                format!("sudo sh -c '{compound}'")
            );
        }
    }

    #[test]
    fn test_sudo_wrap_powershell_refused() {
        let res = sudo_wrap(ShellType::PowerShell, "Install-Module Foo");
        assert!(res.is_err());
        assert!(res
            .unwrap_err()
            .to_string()
            .contains("not supported on powershell"));
    }

    #[test]
    fn test_sudo_wrap_cmd_refused() {
        let res = sudo_wrap(ShellType::Cmd, "net stop thing");
        assert!(res.is_err());
        assert!(res
            .unwrap_err()
            .to_string()
            .contains("not supported on cmd"));
    }

    #[test]
    fn test_sudo_wrap_sh_empty_command() {
        let wrapped = sudo_wrap(ShellType::Sh, "").unwrap();
        assert_eq!(wrapped, "sudo ");
    }
}
