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
            clang-tools
            # Monado build dependencies for server/monado
            eigen
            glslang
            python3
            systemdLibs
            vulkan-headers
            vulkan-loader
            # hello_xr, for running an OpenXR app against kestrel-session
            openxr-loader
          ];
          env.LIBCLANG_PATH = "${pkgs.libclang.lib}/lib";
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
