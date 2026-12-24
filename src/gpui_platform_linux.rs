// Modified by Longbridge for gpui-fast.
#![cfg(any(target_os = "linux", target_os = "freebsd"))]
mod fast;
mod linux;

#[cfg(feature = "wayland")]
pub use fast::guest;
pub use linux::{current_platform, linux_platform};
