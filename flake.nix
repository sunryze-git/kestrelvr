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
    { nixpkgs, rust-overlay, ... }:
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
            # kestrel-decode ffmpeg backend, and the ffmpeg CLI its tests use to make streams
            ffmpeg
            # hello_xr, for running an OpenXR app against kestrel-session
            openxr-loader
          ];
          env = {
            LIBCLANG_PATH = "${pkgs.libclang.lib}/lib";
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
              ]
            }''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}
          '';
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
