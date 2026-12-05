//! Platform-specific functionality.

#[cfg(unix)]
pub mod unix;

#[cfg(target_os = "macos")]
pub mod kqueue;
