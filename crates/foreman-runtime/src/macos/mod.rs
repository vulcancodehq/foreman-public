//! macOS `kqueue(2)` process supervision and native VM pressure sampling.

#[cfg(all(target_os = "macos", feature = "async-runtime"))]
pub mod kqueue;
#[cfg(target_os = "macos")]
pub mod pressure;
