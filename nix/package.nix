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
    pname = "cairn";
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
      "cairn-compositor"
      "--bin"
      "cairn"
    ];

    # Linux compositor and integration tests run explicitly in CI via `cairn-tests`.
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
        CAIRN_GIT_REV = gitRev;
      };

    postInstall =
      lib.optionalString (withXwaylandSatellite && xwayland-satellite != null) ''
        wrapProgram "$out/bin/cairn" \
          --suffix PATH : "${lib.makeBinPath [xwayland-satellite]}"
      ''
      + ''
        mkdir -p "$out/share/wayland-sessions" "$out/share/xdg-desktop-portal"

        cat <<'EOF' > "$out/share/wayland-sessions/cairn.desktop"
        [Desktop Entry]
        Name=Cairn
        Comment=Modern stacking Wayland compositor
        Exec=cairn
        TryExec=cairn
        Type=Application
        DesktopNames=cairn
        EOF

        cat <<'EOF' > "$out/share/xdg-desktop-portal/cairn-portals.conf"
        [preferred]
        default=gtk
        org.freedesktop.impl.portal.ScreenCast=wlr
        org.freedesktop.impl.portal.Screenshot=wlr
        EOF
      '';

    passthru.providedSessions = ["cairn"];

    meta = {
      description = cargoToml.workspace.package.description;
      homepage = cargoToml.workspace.package.homepage;
      license = lib.licenses.gpl3Plus;
      mainProgram = "cairn";
      platforms = lib.platforms.linux;
    };
  }
