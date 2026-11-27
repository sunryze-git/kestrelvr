{
  description = "KestrelVR development environment";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
    }:
    let
      systems = [ "x86_64-linux" ];
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          f (
            import nixpkgs {
              inherit system;
              overlays = [ rust-overlay.overlays.default ];
            }
          )
        );
    in
    {
      packages = forAllSystems (pkgs: {
        default = pkgs.callPackage ./nix/package.nix {
          src = self;
          version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
          rustToolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
        };
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            (rust-bin.fromRustupToolchainFile ./rust-toolchain.toml)
            cargo-deny
            cargo-nextest
            cmake
            ninja
            pkg-config
            clang
            lld
            clang-tools
            # Monado build dependencies for server/monado
            eigen
            glslang
            python3
            systemdLibs
            vulkan-headers
            vulkan-loader
            # kestrel-decode's ffmpeg backend; the CLI makes and scores test streams
            ffmpeg
            # kestrel-audio's PipeWire sink and playback
            pipewire
            # hello_xr, for running an OpenXR app against kestrel-session
            openxr-loader
            # monado-service with its null compositor, a runtime for `kestrel-client --openxr`
            monado
            # dbus-daemon, for the private buses of the kestrel-server tests
            dbus
            # the headset lobby's fonts, which SteamOS ships
            adwaita-fonts
            # kestrel-dashboard, and the icons it uses when run from the shell
            gtk4
            libadwaita
            adwaita-icon-theme
          ];
          env = {
            LIBCLANG_PATH = "${pkgs.libclang.lib}/lib";
            KESTREL_FONT_DIR = "${pkgs.adwaita-fonts}/share/fonts/Adwaita";
            # The Nix clang wrapper adds host glibc paths, which breaks linking against the
            # Steam Runtime sysroot in `cargo xtask frame-build`.
            CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER = "${pkgs.llvmPackages.clang-unwrapped}/bin/clang";
          };
          # The probe and the desktop client load these with dlopen.
          shellHook = ''
            export LD_LIBRARY_PATH=${
              pkgs.lib.makeLibraryPath [
                pkgs.openxr-loader
                pkgs.vulkan-loader
                # winit and softbuffer, for the desktop client window
                pkgs.wayland
                pkgs.libxkbcommon
                pkgs.libx11
                pkgs.libxcursor
                pkgs.libxi
                pkgs.libxrandr
              ]
            }''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}
          '';
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
