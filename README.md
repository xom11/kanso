# Kanso

A modern, cleanroom **stacking (floating) Wayland compositor** written in Rust on [Smithay](https://github.com/Smithay/smithay), paired with lazy-spawned [`xwayland-satellite`](https://github.com/Supreeeme/xwayland-satellite) for rootless X11 applications.

> **Status:** Early active development (v0.1).

## Why Kanso?

- **Stacking-first without legacy baggage:** Instant 0 ms geometry transitions by default (`gap = 0`, CSD-first), true MRU window ping-pong (`Alt`/`Super+Tab` reliably toggles between your two most recent windows even with 3+ windows open), half/quarter snapping, and cross-monitor maximize geometry restoration.
- **Strictly validated TOML config + live reload:** Modular `include = [...]` files with cycle detection, `#[serde(deny_unknown_fields)]` schema enforcement, honest `kanso validate` exit codes, strictly read-only config handling (safe behind Nix store/dotfile symlinks), and atomic hot-reload.
- **Native Output & Power Policy Engine:** Multi-monitor modes (`extend`, `external`, `internal`), lid-switch awareness, lone-head safety, atomic DPI scaling before `wl_output` advertisement, sticky DPMS blanking separate from output disable, and optional spurious-wake hooks.
- **Versioned JSON IPC (`kanso msg`):** Unix domain socket protocol to query windows/outputs/workspaces, dispatch actions, and subscribe to live focus/output/lock events.
- **Built for daily-driver Linux setups:** First-class `fcitx5` (`text-input-v3` + `input-method-v2` + `virtual-keyboard-v1`), `zwlr_virtual_pointer_v1`, `wlr-layer-shell`, `ext-session-lock`, `zwlr_foreign_toplevel_manager_v1`, multi-GPU Optimus (`drm_devices`), ARM64 (`aarch64-linux`), and NixOS Flake support.

## Installation & NixOS Flake Usage

### Try or Build Directly with Nix

```sh
# Build the compositor binary (Linux x86_64 / aarch64)
nix build github:xom11/kanso#kanso

# Run Kanso from the flake
nix run github:xom11/kanso

# Enter the development shell (includes Rust toolchain, clang/bindgen, and native Wayland/DRM deps)
nix develop
```

### NixOS System Configuration

Add `kanso` to your `flake.nix` inputs and import `kanso.nixosModules.default` (and optionally `kanso.overlays.default` if you want `pkgs.kanso` available in your package set):

```nix
{
  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixpkgs-unstable";
    kanso.url = "github:xom11/kanso";
  };

  outputs = { self, nixpkgs, kanso, ... }: {
    nixosConfigurations.my-host = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux"; # or "aarch64-linux"
      modules = [
        kanso.nixosModules.default
        ({ ... }: {
          nixpkgs.overlays = [ kanso.overlays.default ];

          programs.kanso = {
            enable = true;
            # Optional (defaults shown):
            enableXwaylandSatellite = true;
            # Auto-enabled when "nvidia" is in services.xserver.videoDrivers:
            # enableNvidiaProfile = true;
          };
        })
      ];
    };
  };
}
```

#### What `nixosModules.default` Configures

- Adds `kanso` (and `xwayland-satellite` when `enableXwaylandSatellite = true`) to `environment.systemPackages`.
- Registers `kanso` in `services.displayManager.sessionPackages` with `share/wayland-sessions/kanso.desktop` (`passthru.providedSessions = [ "kanso" ]`).
  - **Session neutrality:** The module **never** sets `services.displayManager.defaultSession`, so your existing display manager / greeter default is never overwritten.
- Configures desktop plumbing cleanly (`services.libinput.enable`, `security.polkit.enable`, `services.graphical-desktop.enable`, `programs.dconf.enable`, `hardware.graphics.enable`) and sets up `systemd.user.targets.kanso-session` bound to `graphical-session.target`.
- Enables `xdg.portal` with `xdg-desktop-portal-gtk` + `xdg-desktop-portal-wlr` and explicit `xdg.portal.config.kanso` routing (`gtk` default; `wlr` for `ScreenCast` and `Screenshot`).
- Conditionally writes `/etc/nvidia/nvidia-application-profiles-rc.d/50-kanso.json` setting `"GLVidHeapReuseRatio": 0` (matching both `kanso` and `.kanso-wrapped`) when NVIDIA drivers are enabled to prevent proprietary driver VRAM heap bloat.

## Configuration & Validation (`kanso validate`)

Kanso uses declarative TOML configuration (see [`examples/config.toml`](examples/config.toml)):

```sh
kanso validate
```

Design guarantees for configuration handling:

- **Strict schema:** Every configuration struct uses `#[serde(deny_unknown_fields)]` — unknown keys, invalid keysyms/modifiers, bad regexes, and cyclic `include` graphs fail explicitly with a non-zero exit code instead of silently falling back to defaults.
- **Read-only files:** The compositor never writes to or modifies config files (safe for NixOS store symlinks and immutable dotfile setups).
- **Atomic hot-reload:** If a reloaded config fails validation, Kanso keeps the currently running configuration intact and emits an error.
- **Press & release bindings:** Keybinds support `on = "press"` and `on = "release"` independently on the same key combination without overwriting one another.

## JSON IPC (`kanso msg`)

`kanso-ipc` defines a versioned Unix domain socket protocol and CLI client (`kanso msg`) for external launchers, IME auto-switchers, audio mute-on-lock hooks, and status bars:

- Query live compositor state (windows, outputs, workspaces).
- Dispatch window management, workspace, output, and power actions.
- Subscribe to structured JSON events (focus changes, output hotplug/scale changes, session lock transitions).

## Hardware & Compatibility Notes

- **Multi-GPU & NVIDIA Optimus (`[hardware].drm_devices`):** Accepts stable udev symlinks (for example `"/dev/dri/intel-card:/dev/dri/nvidia-card"`) and respects priority order (primary render device first, secondary scanout/import via Smithay `MultiRenderer`).
- **Per-host ARM64 & GPU safety toggles:** `[hardware]` exposes `explicit_sync`, `hardware_cursors`, and `direct_scanout` so devices like Qualcomm `msm`/`freedreno` ARM64 laptops or hybrid NVIDIA setups can toggle specific kernel/driver paths cleanly.
- **Atomic HiDPI scaling:** Output scale is computed during DRM connector probe (`>= 3840` width `-> 2.0`, `< 3840 -> 1.25` by default) *before* advertising `wl_output` or `wp_fractional_scale_v1` to clients, preventing scale-mismatch glitches in Chromium/Electron apps.
- **DPMS vs Output Disable & Session Locking:** `dpms` off/on state is kept strictly separate from output disable so turning displays off preserves window positions and interoperates cleanly with `ext_session_lock_v1` (`hyprlock`).
- **Rootless X11 (`xwayland-satellite`):** Spawned lazily on demand rather than keeping an idle Xwayland server running at startup.
- **IME & Virtual Keyboard:** Uses pinned Smithay fixes for `KeymapFile` and `zwp_input_method_keyboard_grab_v2` grab-bypass so virtual keyboard events from `fcitx5` (`fcitx5-lotus`), `wtype`, and dictation tools do not enter input-method feedback loops.

## Architecture & Development

See [`ARCHITECTURE.md`](ARCHITECTURE.md) for crate boundaries (`kanso-core`, `kanso-config`, `kanso-ipc`, `kanso-compositor`, `kanso-tests`) and [`AGENTS.md`](AGENTS.md) for development invariants.

### Portable Checks (macOS & Linux)

The pure crates (`kanso-core`, `kanso-config`, `kanso-ipc`) have zero OS-specific dependencies and build/test natively on both macOS and Linux:

```sh
cargo fmt --check
cargo clippy -- -D warnings
cargo test
```

### Full Linux Workspace Checks

The compositor and headless E2E protocol tests require Linux native libraries provided by the flake `devShell`:

```sh
nix develop --command cargo clippy --workspace -- -D warnings
nix develop --command cargo test --workspace
```

> **Note for 7–8 GiB RAM builders:** Limit Cargo parallelism with `CARGO_BUILD_JOBS=2` when running full `--workspace` release builds locally.

## Roadmap

- [x] **Workspace & Packaging Foundation:** 5-crate workspace architecture, Nix flake (`packages`, `devShell`, `overlays.default`, `nixosModules.default`), and GitHub Actions CI (`portable-checks`, `nix-eval`, `x86_64-linux` + `aarch64-linux` builds).
- [ ] **Pure WM & Policy Core (`kanso-core`):** Stacking/MRU manager, half/quarter snapping, output policy engine, DPMS/power state machine, and property-based tests.
- [ ] **Config & IPC (`kanso-config`, `kanso-ipc`):** Strict TOML schema, include resolver, `kanso validate`, versioned Unix socket protocol, and `kanso msg` CLI.
- [ ] **Compositor & Protocols (`kanso-compositor`):** DRM/KMS `MultiRenderer`, nested Winit & headless backends, `text-input-v3` / `input-method-v2` / `virtual-keyboard-v1`, `wlr-layer-shell`, `ext-session-lock`, `zwlr_foreign_toplevel_manager_v1`, and lazy `xwayland-satellite`.
- [ ] **E2E Verification (`kanso-tests`):** Headless Wayland protocol and IPC integration test suite.

## License

Licensed under [GPL-3.0-or-later](LICENSE).
