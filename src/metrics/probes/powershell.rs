//! PowerShell probe commands for system metrics.

/// Return the PowerShell probe command for a given metric.
pub fn command_for(metric: &str) -> String {
    match metric {
        "online" => "echo ok".to_string(),
        "system_info" => "Get-ComputerInfo | Select-Object OsName, CsName, OsVersion | ConvertTo-Json".to_string(),
        "cpu_arch" => "$env:PROCESSOR_ARCHITECTURE".to_string(),
        "memory" => {
            "Get-CimInstance Win32_OperatingSystem | Select-Object TotalVisibleMemorySize, FreePhysicalMemory | ConvertTo-Json".to_string()
        }
        "swap" => {
            "Get-CimInstance Win32_PageFileUsage | Select-Object AllocatedBaseSize, CurrentUsage | ConvertTo-Json".to_string()
        }
        "disk" => "Get-PSDrive -PSProvider FileSystem | Select-Object Name, Used, Free | ConvertTo-Json".to_string(),
        "cpu_load" => {
            "(Get-Counter '\\Processor(_Total)\\% Processor Time').CounterSamples[0].CookedValue".to_string()
        }
        "network" => "Get-NetIPAddress | Select-Object InterfaceAlias, IPAddress | ConvertTo-Json".to_string(),
        "battery" => "Get-WmiObject Win32_Battery | Select-Object EstimatedChargeRemaining, BatteryStatus | ConvertTo-Json".to_string(),
        "ip_address" => {
            "(Get-NetIPAddress -AddressFamily IPv4 | Where-Object {$_.IPAddress -ne '127.0.0.1'} | Select-Object -ExpandProperty IPAddress) -join ' '".to_string()
        }
        _ => String::new(),
    }
}

/// Build a single PowerShell command that collects all metrics with `---METRIC:` markers.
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
        parts.push(format!("\"---METRIC:{}\"; {}", metric, cmd));
    }
    parts.join("; ")
}

/// Build a single PowerShell command that measures all path sizes with `---PATH:<index>` markers.
/// Numbered, not labelled: two paths may share a label (B110). One loop keeps
/// the script short enough to run through cmd.exe.
pub fn batch_path_command(paths: &[(String, String)]) -> anyhow::Result<String> {
    use crate::host::quote::quote_path;
    if paths.is_empty() {
        return Ok(String::new());
    }
    let quoted = paths
        .iter()
        .map(|(path, _)| quote_path(crate::config::schema::ShellType::PowerShell, path))
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(format!(
        "$i=0; foreach ($p in @({})) {{ \"---PATH:$i\"; $i++; \
         if (Test-Path -LiteralPath $p) {{ $t = Get-Item -Force -LiteralPath $p; \
         if ($t -is [System.IO.DirectoryInfo]) {{ \
         $s = (Get-ChildItem -Force -Recurse -File -LiteralPath $p -ErrorAction SilentlyContinue | Measure-Object -Property Length -Sum).Sum; \
         if ($null -eq $s) {{ \"---SIZE:0\" }} else {{ \"---SIZE:$s\" }} }} \
         else {{ \"---SIZE:\" + $t.Length }} }} else {{ \"MISSING\" }} }}",
        quoted.join(",")
    ))
}
