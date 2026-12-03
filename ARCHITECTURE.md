# Kanso Architecture

Kanso is a modern, cleanroom **stacking (floating) Wayland compositor** written in Rust using **Smithay**, paired with lazy-spawned **`xwayland-satellite`** for X11 clients.

## Design Philosophy

1. **Stacking-first, zero-overhead UX:** Borderless / CSD-first by default (`gap = 0`, 0 ms instant geometry transitions), while leaving clean extension points for optional SSD titlebars, subtle animations, blur, and window tabbing.
2. **Pure WM State Machine decoupled from Display Backend:** Inspired by `niri`'s workspace crate separation and `canoe`'s pure `wm.rs` core, all stacking, MRU, snapping, workspace, fractional-pixel rounding, output policy, and power state logic live in `kanso-core` with `#![forbid(unsafe_code)]` and zero Wayland/DRM dependencies.
3. **Declarative, strictly-validated TOML config:** Read-only config files (`#[serde(deny_unknown_fields)]`), recursive `include` with cycle detection, honest `kanso validate` exit codes (no silent fallback to defaults), and atomic hot-reload.
4. **Native Output & Power State Machine:** Scale is computed atomically on DRM connector probe *before* publishing `wl_output` / `wp_fractional_scale_v1` (preventing Chromium 4x/1x scale races), with built-in lid-switch rules, lone-head safety, sticky DPMS blank state, and an optional spurious-wake hook.
5. **Versioned JSON IPC + Event Stream:** Stable Unix socket protocol (`kanso msg`) so external launchers, IME auto-switchers, audio mute-on-lock helpers, and status overlays can integrate cleanly without fragile scraping.

## Workspace Crate Boundaries

```text
crates/
├── kanso-core        # Pure Rust (#![forbid(unsafe_code)]): StackingManager, OutputPolicyEngine,
│                     # PowerStateMachine, fractional pixel rounding, window rules.
├── kanso-config      # Pure Rust (#![forbid(unsafe_code)]): TOML schema, include loader,
│                     # keybind parser (press + release), launcher TOML loader, validator.
├── kanso-ipc         # Pure Rust (#![forbid(unsafe_code)]): Versioned JSON IPC DTOs,
│                     # Unix domain socket client, clap subcommands for `kanso msg`.
├── kanso-compositor  # Linux-only Smithay compositor glue: DRM/KMS (MultiRenderer),
│                     # Winit nested backend, Headless backend, Wayland protocols,
│                     # xwayland-satellite launcher, IPC server inside calloop.
└── kanso-tests       # Linux-only headless E2E & protocol integration tests.
```

### Dependency Rules
- `kanso-core`, `kanso-config`, and `kanso-ipc` MUST remain **100% platform-agnostic** (compile and pass `cargo test` on both `aarch64-darwin` and `Linux`) and MUST NOT depend on each other in Wave 1.
- `kanso-compositor` bridges `kanso-core`, `kanso-config`, and `kanso-ipc` to Smithay.
- `unsafe` is forbidden in `kanso-core`, `kanso-config`, and `kanso-ipc`, and strictly minimized/documented in `kanso-compositor`.
