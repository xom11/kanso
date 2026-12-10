{
  description = "Modern stacking Wayland compositor in Rust (Smithay)";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixpkgs-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = {
    self,
    nixpkgs,
    flake-utils,
  }: let
    gitRev = self.shortRev or (self.dirtyShortRev or null);
  in
    flake-utils.lib.eachDefaultSystem (
      system: let
        pkgs = nixpkgs.legacyPackages.${system};
        inherit (pkgs) lib;
        isLinux = pkgs.stdenv.hostPlatform.isLinux;
        kanso = pkgs.callPackage ./nix/package.nix {inherit gitRev;};
      in
        {
          formatter = pkgs.alejandra;

          devShells.default = pkgs.mkShell (
            {
              nativeBuildInputs = with pkgs;
                [
                  rustc
                  cargo
                  clippy
                  rustfmt
                  rust-analyzer
                ]
                ++ lib.optionals isLinux [
                  pkg-config
                  clang
                  rustPlatform.bindgenHook
                  xwayland-satellite
                ];

              buildInputs = with pkgs;
                lib.optionals isLinux [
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
                  pango
                  cairo
                  pixman
                  libdrm
                  dbus
                ];
            }
            // lib.optionalAttrs isLinux {
              LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
              LD_LIBRARY_PATH = lib.makeLibraryPath (
                with pkgs; [
                  wayland
                  libxkbcommon
                  libGL
                  mesa
                  libgbm
                  libdrm
                  pixman
                  libinput
                  seatd
                  udev
                  libdisplay-info_0_3
                ]
              );
            }
          );
        }
        // lib.optionalAttrs isLinux {
          packages = rec {
            inherit kanso;
            default = kanso;
          };

          apps.default = {
            type = "app";
            program = lib.getExe kanso;
            meta = {inherit (kanso.meta) description;};
          };
        }
    )
    // {
      overlays.default = _final: prev: let
        system = prev.stdenv.hostPlatform.system;
      in
        nixpkgs.lib.optionalAttrs (self.packages ? ${system}) {
          kanso = self.packages.${system}.kanso;
        };

      nixosModules = rec {
        default = import ./nix/nixos-module.nix {inherit self;};
        kanso = default;
      };
    };
}
