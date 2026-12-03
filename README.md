# Cairn

A modern, cleanroom **stacking (floating) Wayland compositor** written in Rust on [Smithay](https://github.com/Smithay/smithay), paired with [`xwayland-satellite`](https://github.com/Supreeeme/xwayland-satellite).

> **Status:** Early active development (v0.1).

## Why Cairn?

- **Stacking-first without legacy baggage:** Instant 0 ms geometry by default (`gap = 0`, CSD-first), true MRU window ping-pong (`Alt`/`Super+Tab` actually toggles between your 2 most recent windows even with 3+ windows open), half/quarter snapping, and cross-monitor maximize geometry restoration.
- **Strictly validated TOML config + live reload:** Modular `include = [...]` files, zero-silent-fallback `cairn validate`, read-only config handling (safe behind Nix/symlink dotfiles), and atomic hot-reload.
- **Native Output & Power Policy Engine:** Multi-monitor modes (`extend`, `external`, `internal`), lid-switch awareness, lone-head safety, atomic DPI scaling before `wl_output` advertisement, sticky DPMS blanking, and optional spurious-wake hooks.
- **Versioned JSON IPC (`cairn msg`):** Query windows/outputs/workspaces, dispatch actions, and subscribe to live focus/output/lock events.
- **Built for daily-driver Linux setups:** First-class `fcitx5` (`text-input-v3` + `input-method-v2` + `virtual-keyboard-v1`), `wlr-layer-shell`, `ext-session-lock`, `zwlr_foreign_toplevel_manager_v1`, multi-GPU Optimus (`drm_devices`), ARM64 (`aarch64-linux`), and NixOS Flake support.

## Architecture

See [`ARCHITECTURE.md`](ARCHITECTURE.md) for the workspace layout (`cairn-core`, `cairn-config`, `cairn-ipc`, `cairn-compositor`, `cairn-tests`).

## Quick Check (macOS / Linux)

```sh
cargo test
```

## License

Licensed under [GPL-3.0-or-later](LICENSE).
