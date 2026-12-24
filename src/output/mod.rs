//! Terminal output: host-prefixed printing, progress bars, summaries, and JSON/HTML reports.

pub mod html;
pub mod printer;
pub mod progress;
pub mod report;
pub mod summary;

/// `println!` that ignores a closed stdout (`sshi log | head`) instead of
/// panicking.
#[macro_export]
macro_rules! outln {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}
