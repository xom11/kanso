{self}: {
  config,
  lib,
  pkgs,
  ...
}: let
  cfg = config.programs.cairn;
in {
  options.programs.cairn = {
    enable = lib.mkEnableOption "Cairn, a modern stacking Wayland compositor";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.cairn;
      defaultText = lib.literalExpression "inputs.cairn.packages.\${pkgs.stdenv.hostPlatform.system}.cairn";
      description = "The Cairn compositor package to install.";
    };

    enableXwaylandSatellite = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Whether to install xwayland-satellite for lazy-spawned rootless X11 application support.";
    };

    enableNvidiaProfile = lib.mkOption {
      type = lib.types.bool;
      default = lib.elem "nvidia" (config.services.xserver.videoDrivers or []);
      defaultText = lib.literalExpression ''lib.elem "nvidia" (config.services.xserver.videoDrivers or [ ])'';
      description = "Whether to install /etc/nvidia/nvidia-application-profiles-rc.d/50-cairn.json setting GLVidHeapReuseRatio = 0 to prevent VRAM bloat on NVIDIA GPUs.";
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages =
      [
        cfg.package
      ]
      ++ lib.optional cfg.enableXwaylandSatellite pkgs.xwayland-satellite;

    # Register Cairn with display managers (GDM/SDDM/ReGreet).
    # INVARIANT: NEVER set `services.displayManager.defaultSession` so host session choice is preserved.
    services.displayManager.sessionPackages = [cfg.package];

    services.libinput.enable = lib.mkDefault true;
    security.polkit.enable = true;
    services.graphical-desktop.enable = lib.mkDefault true;
    programs.dconf.enable = lib.mkDefault true;
    hardware.graphics.enable = lib.mkDefault true;
    services.xserver.desktopManager.runXdgAutostartIfNone = lib.mkDefault true;

    xdg.portal = {
      enable = lib.mkDefault true;
      extraPortals = with pkgs; [
        xdg-desktop-portal-gtk
        xdg-desktop-portal-wlr
      ];
      config.cairn = {
        default = ["gtk"];
        "org.freedesktop.impl.portal.ScreenCast" = ["wlr"];
        "org.freedesktop.impl.portal.Screenshot" = ["wlr"];
      };
    };

    environment.etc."nvidia/nvidia-application-profiles-rc.d/50-cairn.json" =
      lib.mkIf cfg.enableNvidiaProfile
      {
        text = builtins.toJSON {
          rules = [
            {
              pattern = {
                feature = "procname";
                matches = "cairn";
              };
              profile = "Limit Free Buffer Pool";
            }
            {
              pattern = {
                feature = "procname";
                matches = ".cairn-wrapped";
              };
              profile = "Limit Free Buffer Pool";
            }
          ];
          profiles = [
            {
              name = "Limit Free Buffer Pool";
              settings = [
                {
                  key = "GLVidHeapReuseRatio";
                  value = 0;
                }
              ];
            }
          ];
        };
      };

    systemd.user.targets.cairn-session = {
      description = "Cairn Wayland compositor session";
      documentation = ["man:systemd.special(7)"];
      bindsTo = ["graphical-session.target"];
      wants = ["graphical-session-pre.target"];
      after = ["graphical-session-pre.target"];
    };
  };
}
