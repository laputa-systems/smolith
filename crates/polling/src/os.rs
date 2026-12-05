//! Platform-specific functionality.

#[cfg(all(target_os = "macos", not(polling_test_poll_backend)))]
pub mod kqueue;

mod __private {
    #[doc(hidden)]
    #[allow(dead_code)]
    pub trait PollerSealed {}

    impl PollerSealed for crate::Poller {}
}
