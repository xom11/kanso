# AGENTS.md

Guidance for coding agents (Claude Code, Codex, Antigravity) working in `xom11/kanso`.
Read [`ARCHITECTURE.md`](ARCHITECTURE.md) before modifying crate boundaries.

## Core Invariants (Non-Negotiable)

1. **Zero `unwrap()` / `expect()` in Wayland protocol handlers or IPC servers:**
   A malformed or misbehaving Wayland client (e.g., unusual `ContentHint` in `text-input-v3` or sudden surface destruction) must NEVER panic the compositor. Log a warning and ignore/close the offending resource cleanly.
2. **Never silently ignore invalid configuration:**
   - Every config struct uses `#[serde(deny_unknown_fields)]`.
   - `kanso validate` MUST return non-zero on unknown fields, invalid keysyms/modifiers, cyclic includes, or bad regexes.
   - Hot-reload MUST be atomic: if the new config fails validation, keep the running config intact and emit an error.
   - Compositor MUST treat config files as strictly read-only (never write/rewrite files behind symlinks).
3. **Smithay Pin & Virtual Keyboard / IME Rules:**
   - Smithay is pinned in root `Cargo.toml` (`rev = "54cf9c10fe214066f2e69f43784aafde0d921682"`), which includes the October 2026 `KeymapFile` and grab-bypass fixes (`6b37edc0`, `9786228e`, `553eaf9d`, `7454d68a`).
   - `VirtualKeyboardHandler` MUST activate each virtual keyboard device's client-provided keymap (`set_keymap`/`get_keymap`) rather than reusing the physical seat keymap, and MUST forward virtual keyboard events bypassing `zwp_input_method_keyboard_grab_v2` to prevent feedback loops with `fcitx5` (`fcitx5-lotus`), `wtype`, and voice dictation tools.
   - Support BOTH `on = "press"` and `on = "release"` independently on the same keybind without one overwriting the other.
4. **Hardware & Multi-GPU Safety:**
   - `[hardware].drm_devices` MUST accept udev symlinks (e.g. `/dev/dri/intel-card:/dev/dri/nvidia-card`) and respect priority order (primary render device first; secondary scanout/import via `MultiRenderer`).
   - Expose per-host safety toggles in `[hardware]`: `explicit_sync`, `hardware_cursors`, `direct_scanout` (critical for Qualcomm `msm`/`freedreno` ARM64 laptops and hybrid NVIDIA Optimus).
   - Compute output scale immediately during DRM connector probe (`>= 3840 -> 2.0`, `< 3840 -> 1.25` by default) BEFORE advertising `wl_output` / `wp_fractional_scale_v1` to clients, preventing scale-mismatch bugs in Chromium/Electron.
   - Never log raw monitor descriptions or EDID serial numbers in logs or diagnostics.
   - Keep `dpms` off/on strictly separate from output disable so turning screens off preserves window positions and works safely with `ext_session_lock_v1` (`hyprlock`).
5. **NixOS Module Guardrails (`nix/nixos-module.nix`):**
   - NEVER set `services.displayManager.defaultSession` (avoids hijacking display manager session selection).
   - Explicitly declare `xdg.portal.config.kanso` (`gtk` default + `wlr` for ScreenCast/Screenshot) so portals do not conflict silently.
   - Conditionally install NVIDIA application profile `/etc/nvidia/nvidia-application-profiles-rc.d/50-kanso.json` setting `"GLVidHeapReuseRatio": 0` when NVIDIA is enabled to prevent VRAM bloat.

## Development & Worktree Discipline

- Work in isolated git worktrees (`.worktrees/<branch>` or Orca-managed worktrees), never commit unfinished cross-cutting edits directly onto `main`.
- Pure crates (`kanso-core`, `kanso-config`, `kanso-ipc`) MUST pass on both macOS and Linux:
  ```sh
  cargo fmt --check
  cargo clippy -- -D warnings
  cargo test
  ```
- Linux crates (`kanso-compositor`, `kanso-tests`) require Linux + `nix develop`:
  ```sh
  cargo clippy --workspace -- -D warnings
  cargo test --workspace
  ```
- Do not run full `--workspace` release builds locally on 7–8 GiB RAM machines without `CARGO_BUILD_JOBS=2` (prefer 15 GiB+ hosts or CI/Cachix).
