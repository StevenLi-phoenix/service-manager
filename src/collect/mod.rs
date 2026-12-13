//! Node and process metrics. macOS uses Mach/libproc/sysctl/IOKit FFI, Linux reads procfs/sysfs.
//! A value that cannot be read is NaN, never 0; `capabilities` says what is missing and why.

#[cfg(target_os = "macos")]
pub mod macos;
