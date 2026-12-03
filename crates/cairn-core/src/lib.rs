#![forbid(unsafe_code)]

//! Pure stacking window manager, output policy, and power state machine for Cairn.

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
