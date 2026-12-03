#![forbid(unsafe_code)]

//! Strictly-validated TOML configuration loader, include resolver, and validator for Cairn.

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
