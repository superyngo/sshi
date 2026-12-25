//! CMD probe commands for system metrics (minimal support).

/// The CIM class and properties behind a metric that cmd.exe cannot read by
/// itself.
fn cim_query(metric: &str) -> Option<(&'static str, &'static str)> {
    Some(match metric {
        "cpu_arch" => ("Win32_Processor", "'AddressWidth'"),
        "memory" => (
            "Win32_OperatingSystem",
            "'FreePhysicalMemory','TotalVisibleMemorySize'",
        ),
        "swap" => ("Win32_PageFileUsage", "'AllocatedBaseSize','CurrentUsage'"),
        "disk" => ("Win32_LogicalDisk", "'Caption','FreeSpace','Size'"),
        "cpu_load" => ("Win32_Processor", "'LoadPercentage'"),
        "battery" => ("Win32_Battery", "'EstimatedChargeRemaining'"),
        _ => return None,
    })
}

/// B123: for hosts without `wmic`, asks CIM through PowerShell and prints `Key=Value` lines as `wmic /value` did. A failed query
/// prints no marker, so it is not mistaken for "no page file" or "no battery".
fn cim_script(queries: &[String]) -> String {
    format!(
        "$ProgressPreference='SilentlyContinue'; \
         function q($m,$c,$p) {{ \
         try {{ $r=@(Get-CimInstance $c -ErrorAction Stop) }} \
         catch {{ [Console]::Error.WriteLine(\"${{m}}: $_\"); return }}; \
         \"---METRIC:$m\"; \
         foreach ($i in $r) {{ foreach ($n in $p) {{ \"$n=$($i.$n)\" }}; '' }} }}; {}",
        queries.join("; ")
    )
}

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
    let mut wmic = Vec::new();
    let mut queries = Vec::new();
    for metric in metrics {
        if let Some((class, properties)) = cim_query(metric) {
            queries.push(format!("q '{metric}' '{class}' @({properties})"));
            let query = command_for(metric);
            wmic.push(format!("echo ---METRIC:{metric} & {query}"));
            continue;
        }
        let cmd = command_for(metric);
        if cmd.is_empty() {
            continue;
        }
        parts.push(format!("echo ---METRIC:{} & {}", metric, cmd));
    }
    // B123: `wmic` where it exists, as PowerShell takes seconds to start;
    // newer Windows does not install it.
    if !queries.is_empty() {
        parts.push(format!("where /q wmic && ({})", wmic.join(" & ")));
        let script = crate::host::quote::ps_in_cmd(&cim_script(&queries));
        parts.push(format!("where /q wmic || {script}"));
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
