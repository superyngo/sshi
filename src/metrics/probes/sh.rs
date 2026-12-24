//! sh/bash probe commands for system metrics.

/// Return the sh/bash probe command for a given metric.
pub fn command_for(metric: &str) -> String {
    match metric {
        "online" => "echo ok".to_string(),
        "system_info" => "uname -a && hostname".to_string(),
        "cpu_arch" => "uname -m".to_string(),
        "memory" => "free -b 2>/dev/null || { sysctl -n hw.memsize 2>/dev/null && vm_stat 2>/dev/null; } || vm_stat 2>/dev/null".to_string(),
        "swap" => "free -b 2>/dev/null || sysctl -n vm.swapusage 2>/dev/null".to_string(),
        // `df -B1` can print its table and still exit 1 (B110).
        "disk" => {
            "out=$(df -B1 2>/dev/null); if [ -n \"$out\" ]; then printf '%s\\n' \"$out\"; else df -k; fi"
                .to_string()
        }
        "cpu_load" => {
            "cat /proc/loadavg 2>/dev/null || sysctl -n vm.loadavg 2>/dev/null".to_string()
        }
        "network" => "ip -j addr 2>/dev/null || ifconfig 2>/dev/null".to_string(),
        "battery" => "cat /sys/class/power_supply/BAT0/capacity 2>/dev/null || \
             pmset -g batt 2>/dev/null || echo"
            .to_string(),
        "ip_address" => {
            "hostname -I 2>/dev/null || \
             (ifconfig 2>/dev/null | grep 'inet ' | awk '{print $2}' | grep -v '127.0.0.1' | tr '\\n' ' ')"
                .to_string()
        }
        _ => String::new(),
    }
}

/// The parsers read the C locale's words and number formats (B110).
const C_LOCALE: &str = "LC_ALL=C; export LC_ALL; ";

/// Build a single sh command that collects all metrics with `---METRIC:` markers.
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
        parts.push(format!("echo '---METRIC:{}'; {{ {}; }} 2>&1", metric, cmd));
    }
    format!("{C_LOCALE}{}", parts.join("; "))
}

/// Build a single sh command that measures all path sizes with `---PATH:` markers.
pub fn batch_path_command(paths: &[(String, String)]) -> anyhow::Result<String> {
    use crate::host::quote::quote_path;
    let sh = crate::config::schema::ShellType::Sh;
    let mut parts = Vec::new();
    // Numbered, not labelled: two paths may share a label (B110).
    for (i, (path, _)) in paths.iter().enumerate() {
        let q_path = quote_path(sh, path)?;
        parts.push(format!(
            "echo '---PATH:{i}'; du -sb {q_path} 2>/dev/null || {{ sz=$(du -sk {q_path} 2>/dev/null | awk '{{print $1*1024}}'); [ -n \"$sz\" ] && echo \"$sz\" || echo MISSING; }}"
        ));
    }
    if parts.is_empty() {
        return Ok(String::new());
    }
    Ok(format!("{C_LOCALE}{}", parts.join("; ")))
}
