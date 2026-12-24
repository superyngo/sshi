use anyhow::Result;
use clap::Parser;
use sshi::cli::{Cli, Commands};
use sshi::commands;

/// Enable ANSI escape code support on Windows terminals.
/// Modern Windows 10+ supports ANSI via Virtual Terminal Processing,
/// but it must be explicitly enabled.
#[cfg(target_os = "windows")]
fn enable_ansi_support() {
    use std::os::windows::io::AsRawHandle;
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;
    extern "system" {
        fn GetConsoleMode(handle: *mut std::ffi::c_void, mode: *mut u32) -> i32;
        fn SetConsoleMode(handle: *mut std::ffi::c_void, mode: u32) -> i32;
    }
    unsafe {
        let handle = std::io::stdout().as_raw_handle();
        let mut mode: u32 = 0;
        if GetConsoleMode(handle, &mut mode) != 0 {
            let _ = SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn enable_ansi_support() {}

/// Log filter without `-v` (and no `RUST_LOG`): info and above, SSH library
/// chatter reduced to errors.
const DEFAULT_FILTER: &str = "russh=error,ssh_key=error,zeroize=error,info";

/// Log filter for `-v`: sshi's own debug diagnostics (per-host connect,
/// authentication method, each remote command and its exit status/duration)
/// plus russh info events, which reach tracing through the `log` bridge that
/// `try_init` installs (B69).
const VERBOSE_FILTER: &str = "sshi=debug,russh=info,ssh_key=warn,info";

/// Color diagnostics only for a terminal that allows it.
fn color_stderr() -> bool {
    use std::io::IsTerminal;
    std::io::stderr().is_terminal() && sshi::output::printer::no_color_allows()
}

/// Initialize tracing subscriber with appropriate log level filtering.
///
/// When `silent` is true (TUI mode), the fmt writer goes to `std::io::sink()`
/// and an in-memory ring-buffer layer is installed alongside it (AD-15).
/// The returned `LogBufferHandle` provides the ring buffer the TUI reads
/// for the `L` key overlay (§17.2).
///
/// When `silent` is false (CLI mode), only the fmt layer is installed and
/// the returned handle is `None`.
#[cfg(feature = "tui")]
fn init_tracing(verbose: bool, silent: bool) -> Option<sshi::tui::log_layer::LogBufferHandle> {
    use tracing_subscriber::{fmt, prelude::*, EnvFilter, Layer, Registry};

    let filter = if std::env::var("RUST_LOG").is_ok() {
        EnvFilter::from_default_env()
    } else if verbose {
        EnvFilter::new(VERBOSE_FILTER)
    } else {
        EnvFilter::new(DEFAULT_FILTER)
    };

    if silent {
        let log_handle = sshi::tui::log_layer::LogBufferHandle::new();
        let ring_layer = sshi::tui::log_layer::RingBufferLayer::new(log_handle.clone())
            .with_filter(filter.clone());
        let fmt_layer = fmt::layer()
            .with_target(false)
            .with_writer(std::io::sink)
            .with_filter(filter);
        Registry::default()
            .with(ring_layer)
            .with(fmt_layer)
            .try_init()
            .expect("failed to set tracing subscriber");
        Some(log_handle)
    } else {
        let fmt_layer = fmt::layer()
            .with_target(false)
            .with_writer(std::io::stderr)
            .with_ansi(color_stderr())
            .with_filter(filter);
        Registry::default()
            .with(fmt_layer)
            .try_init()
            .expect("failed to set tracing subscriber");
        None
    }
}

#[cfg(not(feature = "tui"))]
fn init_tracing(verbose: bool, _silent: bool) {
    use tracing_subscriber::{fmt, EnvFilter};

    let filter = if std::env::var("RUST_LOG").is_ok() {
        EnvFilter::from_default_env()
    } else if verbose {
        EnvFilter::new(VERBOSE_FILTER)
    } else {
        EnvFilter::new(DEFAULT_FILTER)
    };

    fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .with_ansi(color_stderr())
        .init();
}

/// Exit `3` (some hosts failed) or `4` (all failed) per ADR 0004; `Ok` otherwise.
fn exit_on_host_failures(outcome: sshi::commands::report::HostOutcome) -> Result<()> {
    let code = outcome.exit_code();
    if code != 0 {
        use std::io::Write;
        let _ = std::io::stdout().flush();
        std::process::exit(code);
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    enable_ansi_support();
    let cli = Cli::parse();

    #[cfg(feature = "tui")]
    let tui_silent = cli.command.is_none();
    #[cfg(not(feature = "tui"))]
    let tui_silent = false;

    #[cfg(feature = "tui")]
    let log_buffer = init_tracing(cli.verbose, tui_silent);
    #[cfg(not(feature = "tui"))]
    init_tracing(cli.verbose, tui_silent);

    let cfg = cli.config.as_deref();

    let command = match cli.command {
        Some(c) => c,
        None => {
            #[cfg(feature = "tui")]
            {
                return sshi::tui::entry::run_or_fallback(cli.verbose, cfg, log_buffer).await;
            }
            #[cfg(not(feature = "tui"))]
            {
                eprintln!("TUI not compiled in. Rebuild with --features tui.");
                std::process::exit(1);
            }
        }
    };

    match command {
        Commands::Init {
            dry_run,
            skip,
            timeout,
            ..
        } => {
            let ctx = commands::Context::new_without_targets(cfg, timeout, true).await?;
            commands::init::run(&ctx, dry_run, skip).await
        }
        Commands::Config { .. } => commands::config::run(cfg).await,
        Commands::List { target, output } => {
            let ctx = commands::Context::new(&target, cfg).await?;
            commands::list::run(&ctx, &output).await
        }
        Commands::Check {
            target,
            name,
            dry_run,
            output,
        } => {
            let ctx = commands::Context::new(&target, cfg).await?;
            commands::check::run(&ctx, &name, dry_run, &output)
                .await
                .and_then(exit_on_host_failures)
        }
        Commands::Checkout {
            target,
            combined_view,
            output,
        } => {
            let ctx = commands::Context::new(&target, cfg).await?;
            commands::checkout::run(&ctx, combined_view, &output).await
        }
        Commands::Sync {
            target,
            paths,
            name,
            dry_run,
            source,
            output,
        } => {
            let ctx = commands::Context::new(&target, cfg).await?;
            commands::sync::run(&ctx, dry_run, &paths, &name, source.as_deref(), &output)
                .await
                .and_then(exit_on_host_failures)
        }
        Commands::Cp {
            target,
            local,
            remote,
            dry_run,
            output,
        } => {
            let ctx = commands::Context::new(&target, cfg).await?;
            commands::cp::run(&ctx, &local, remote.as_deref(), dry_run, &output)
                .await
                .and_then(exit_on_host_failures)
        }
        Commands::Run {
            target,
            command,
            sudo,
            dry_run,
            output,
        } => {
            let ctx = commands::Context::new(&target, cfg).await?;
            commands::run::run(&ctx, &command, sudo, dry_run, &output)
                .await
                .and_then(exit_on_host_failures)
        }
        Commands::Exec {
            target,
            script,
            sudo,
            keep,
            dry_run,
            output,
        } => {
            let ctx = commands::Context::new(&target, cfg).await?;
            commands::exec::run(&ctx, &script, sudo, keep, dry_run, &output)
                .await
                .and_then(exit_on_host_failures)
        }
        Commands::Log {
            last,
            since,
            host,
            action,
            errors,
            output,
            ..
        } => {
            let ctx = commands::Context::new_without_targets(cfg, None, false).await?;
            commands::log::run(&ctx, last, since, host, action, errors, &output).await
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_tracing_filter_builds() {
        use tracing_subscriber::EnvFilter;
        let _ = EnvFilter::new("russh=error,ssh_key=error,zeroize=error,info");
    }
}
