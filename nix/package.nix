{
  lib,
  rustPlatform,
  pkg-config,
  clang,
  makeWrapper,
  wayland,
  wayland-protocols,
  libxkbcommon,
  libinput,
  seatd,
  udev,
  mesa,
  libgbm,
  libdisplay-info_0_3,
  libGL,
  pixman,
  libdrm,
  dbus,
  xwayland-satellite ? null,
  withXwaylandSatellite ? true,
  gitRev ? null,
}: let
  cargoToml = builtins.fromTOML (builtins.readFile ../Cargo.toml);
in
  rustPlatform.buildRustPackage {
    pname = "kanso";
    version = cargoToml.workspace.package.version;

    src = lib.cleanSourceWith {
      src = ./..;
      filter = path: _type: let
        base = baseNameOf (toString path);
      in
        !(
          base
          == "target"
          || base == "result"
          || lib.hasPrefix "result-" base
          || base == ".git"
          || base == ".worktrees"
        );
    };

    cargoLock = {
      lockFile = ../Cargo.lock;
      # Both `smithay` and `smithay-drm-extras` share this pinned revision in Cargo.lock.
      outputHashes = {
        "smithay-0.7.0" = "sha256-Yn7oLcMYLdve2COfYBKyr9zYMvGZBdgPeED2oWM4Vpg=";
      };
    };

    cargoBuildFlags = [
      "-p"
      "kanso-compositor"
      "--bin"
      "kanso"
    ];

    # Linux compositor and integration tests run explicitly in CI via `kanso-tests`.
    doCheck = false;

    nativeBuildInputs = [
      pkg-config
      rustPlatform.bindgenHook
      clang
      makeWrapper
    ];

    buildInputs = [
      wayland
      wayland-protocols
      libxkbcommon
      libinput
      seatd
      udev
      mesa
      libgbm
      libdisplay-info_0_3
      libGL
      pixman
      libdrm
      dbus
    ];

    env =
      {
        # Ensure libEGL and libwayland-client remain linked for dlopen() discovery without wrapping LD_LIBRARY_PATH.
        RUSTFLAGS = toString (
          map (arg: "-C link-arg=" + arg) [
            "-Wl,--push-state,--no-as-needed"
            "-lEGL"
            "-lwayland-client"
            "-Wl,--pop-state"
          ]
        );
      }
      // lib.optionalAttrs (gitRev != null) {
        KANSO_GIT_REV = gitRev;
      };

    postInstall = let
      wrapperBins = [dbus] ++ lib.optional (withXwaylandSatellite && xwayland-satellite != null) xwayland-satellite;
    in ''
      wrapProgram "$out/bin/kanso" \
        --suffix PATH : "${lib.makeBinPath wrapperBins}"
      mkdir -p "$out/share/wayland-sessions" "$out/share/xdg-desktop-portal"

        cat <<'EOF' > "$out/share/wayland-sessions/kanso.desktop"
        [Desktop Entry]
        Name=Kanso
        Comment=Modern stacking Wayland compositor
        Exec=kanso
        TryExec=kanso
        Type=Application
        DesktopNames=kanso
        EOF

        cat <<'EOF' > "$out/share/xdg-desktop-portal/kanso-portals.conf"
        [preferred]
        default=gtk
        org.freedesktop.impl.portal.ScreenCast=wlr
        org.freedesktop.impl.portal.Screenshot=wlr
        EOF
    '';

    passthru.providedSessions = ["kanso"];

    meta = {
      description = cargoToml.workspace.package.description;
      homepage = cargoToml.workspace.package.homepage;
      license = lib.licenses.gpl3Plus;
      mainProgram = "kanso";
      platforms = lib.platforms.linux;
    };
  }
