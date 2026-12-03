use std::fmt::Arguments;

/// Log to stderr with a local timestamp. In stdio mode stdout carries the
/// protocol, so logs must never touch it.
pub fn log(args: Arguments<'_>) {
    eprintln!(
        "{} {}",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
        args
    );
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => {
        $crate::logging::log(format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => {
        $crate::logging::log(format_args!("WARN: {}", format_args!($($arg)*)))
    };
}
