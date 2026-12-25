//! Shell-specific probe command registry (sh, PowerShell, cmd).

pub mod cmd;
pub mod powershell;
pub mod sh;

use crate::config::schema::ShellType;

/// Build a single batched command that collects all metrics with `---METRIC:` markers.
pub fn batch_command(shell: ShellType, metrics: &[String]) -> String {
    match shell {
        ShellType::Sh => sh::batch_command(metrics),
        ShellType::PowerShell => powershell::batch_command(metrics),
        ShellType::Cmd => cmd::batch_command(metrics),
    }
}

/// Build a single batched command that measures all path sizes with `---PATH:` markers.
/// Paths and labels are quoted via `host::quote`; errors if a value cannot be
/// passed safely to the shell (cmd.exe only). Empty `paths` → empty string.
pub fn batch_path_command(shell: ShellType, paths: &[(String, String)]) -> anyhow::Result<String> {
    match shell {
        ShellType::Sh => sh::batch_path_command(paths),
        ShellType::PowerShell => powershell::batch_path_command(paths),
        ShellType::Cmd => cmd::batch_path_command(paths),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_batch_command_sh_markers() {
        let metrics = vec!["online".into(), "memory".into()];
        let cmd = batch_command(ShellType::Sh, &metrics);
        assert!(cmd.contains("---METRIC:online"));
        assert!(cmd.contains("---METRIC:memory"));
    }

    #[test]
    fn test_batch_command_ps_markers() {
        let metrics = vec!["online".into()];
        let cmd = batch_command(ShellType::PowerShell, &metrics);
        assert!(cmd.contains("---METRIC:online"));
    }

    #[test]
    fn test_batch_command_cmd_markers() {
        let metrics = vec!["online".into(), "cpu_arch".into()];
        let cmd = batch_command(ShellType::Cmd, &metrics);
        assert!(cmd.contains("---METRIC:online"));
        assert!(cmd.contains("---METRIC:cpu_arch"));
    }

    /// B123: `wmic` is gone from newer Windows; cmd.exe takes 8191 characters.
    #[test]
    fn test_batch_command_cmd_works_without_wmic() {
        let metrics: Vec<String> = [
            "online",
            "system_info",
            "cpu_arch",
            "memory",
            "swap",
            "disk",
            "cpu_load",
            "network",
            "battery",
            "ip_address",
        ]
        .map(String::from)
        .to_vec();
        let cmd = batch_command(ShellType::Cmd, &metrics);
        assert!(
            cmd.contains("where /q wmic && (echo ---METRIC:cpu_arch"),
            "{cmd}"
        );
        assert!(cmd.contains("where /q wmic || powershell "), "{cmd}");
        assert!(cmd.len() < 8191, "{}", cmd.len());
    }

    #[test]
    fn test_batch_command_empty() {
        assert!(batch_command(ShellType::Sh, &[]).is_empty());
        assert!(batch_command(ShellType::PowerShell, &[]).is_empty());
        assert!(batch_command(ShellType::Cmd, &[]).is_empty());
    }

    #[test]
    fn test_batch_path_command_sh() {
        let paths = vec![
            ("~/docs".into(), "docs".into()),
            ("/var".into(), "var".into()),
        ];
        let cmd = batch_path_command(ShellType::Sh, &paths).unwrap();
        assert!(cmd.contains("---PATH:0"));
        assert!(cmd.contains("---PATH:1"));
    }

    #[test]
    fn test_batch_path_command_empty() {
        assert!(batch_path_command(ShellType::Sh, &[]).unwrap().is_empty());
    }
}
