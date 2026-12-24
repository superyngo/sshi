//! CMD probe commands for system metrics (minimal support).

/// Return the CMD probe command for a given metric.
/// CMD support is minimal / nice-to-have.
pub fn command_for(metric: &str) -> String {
    match metric {
        "online" => "echo ok".to_string(),
        "system_info" => "systeminfo".to_string(),
        "cpu_arch" => "wmic cpu get AddressWidth /value".to_string(),
        "memory" => "wmic OS get FreePhysicalMemory,TotalVisibleMemorySize /value".to_string(),
        "swap" => "wmic pagefile get AllocatedBaseSize,CurrentUsage /value".to_string(),
        "disk" => "wmic logicaldisk get size,freespace,caption /value".to_string(),
        "cpu_load" => "wmic cpu get LoadPercentage /value".to_string(),
        "network" => "ipconfig".to_string(),
        "battery" => "wmic path Win32_Battery get EstimatedChargeRemaining /value".to_string(),
        // In parentheses, or the next probe's `&` joins the loop body (B110).
        "ip_address" => {
            "(for /f \"tokens=2 delims=:\" %a in ('ipconfig ^| findstr /i \"IPv4\"') do @echo %a)"
                .to_string()
        }
        _ => String::new(),
    }
}

/// Build a single CMD command that collects all metrics with `---METRIC:` markers.
pub fn batch_command(metrics: &[String]) -> String {
    if metrics.is_empty() {
        return String::new();
    }
    let mut parts = Vec::new();
    for metric in metrics {
        let cmd = command_for(metric);
        if cmd.is_empty() {
            continue;
        }
        parts.push(format!("echo ---METRIC:{} & {}", metric, cmd));
    }
    parts.join(" & ")
}

/// Measure path sizes through PowerShell: `dir` prints its totals in the
/// host's language (B110). Same output as the PowerShell probe.
pub fn batch_path_command(paths: &[(String, String)]) -> anyhow::Result<String> {
    if paths.is_empty() {
        return Ok(String::new());
    }
    let windows: Vec<(String, String)> = paths
        .iter()
        .map(|(path, label)| (path.replace('/', "\\"), label.clone()))
        .collect();
    let script = super::powershell::batch_path_command(&windows)?;
    Ok(crate::host::quote::ps_in_cmd(&script))
}
