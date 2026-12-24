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
      # The Khronos OpenXR loader for Android, which the Quest APK ships.
      openxrLoaderAndroid =
        pkgs:
        pkgs.runCommand "openxr-loader-android-1.1.65"
          {
            nativeBuildInputs = [ pkgs.unzip ];
            src = pkgs.fetchurl {
              url = "https://repo1.maven.org/maven2/org/khronos/openxr/openxr_loader_for_android/1.1.65/openxr_loader_for_android-1.1.65.aar";
              hash = "sha256-opjDJghbCRgchSNfsE03UQk5vTCTjtQyLAk8CXgOhkM=";
            };
          }
          ''
            mkdir -p $out/lib/arm64-v8a
            unzip -j $src jni/arm64-v8a/libopenxr_loader.so -d $out/lib/arm64-v8a
          '';
    in
    {
      packages = forAllSystems (pkgs: {
        default = pkgs.callPackage ./nix/package.nix {
          src = self;
          version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
          rustToolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
        };
        openxr-loader-android = openxrLoaderAndroid pkgs;
      });

      nixosModules.default = import ./nix/module.nix self;

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            (rust-bin.fromRustupToolchainFile ./rust-toolchain.toml)
            cargo-deny
            cargo-nextest
            ccache
            sccache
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
            # Compiler caches shared by every worktree. CI caches the target directory instead.
            if [ -z "''${CI:-}" ] && [ "''${KESTREL_NO_CACHE:-0}" != 1 ]; then
              export RUSTC_WRAPPER="''${RUSTC_WRAPPER-sccache}"
              # Worktrees share objects only when neither absolute paths nor the working directory
              # are hashed. Nix gives every compiler the same mtime, so its content is hashed.
              export CCACHE_BASEDIR="''${CCACHE_BASEDIR:-$(git rev-parse --show-toplevel 2>/dev/null)}"
              export CCACHE_NOHASHDIR="''${CCACHE_NOHASHDIR:-1}"
              export CCACHE_COMPILERCHECK="''${CCACHE_COMPILERCHECK:-content}"
              export CCACHE_MAXSIZE="''${CCACHE_MAXSIZE:-20G}"
              export CMAKE_C_COMPILER_LAUNCHER="''${CMAKE_C_COMPILER_LAUNCHER-ccache}"
              export CMAKE_CXX_COMPILER_LAUNCHER="''${CMAKE_CXX_COMPILER_LAUNCHER-ccache}"
            fi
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

        android =
          let
            # The Android SDK is unfree, and androidenv builds it only after its license is accepted.
            androidPkgs = import nixpkgs {
              inherit (pkgs.stdenv.hostPlatform) system;
              overlays = [ rust-overlay.overlays.default ];
              config = {
                allowUnfree = true;
                android_sdk.accept_license = true;
              };
            };
            ndkVersion = "27.3.13750724";
            androidComposition = androidPkgs.androidenv.composeAndroidPackages {
              platformVersions = [ "34" ];
              buildToolsVersions = [ "35.0.0" ];
              includeNDK = true;
              ndkVersions = [ ndkVersion ];
              includeEmulator = false;
              includeSystemImages = false;
              includeCmake = false;
            };
            androidSdk = "${androidComposition.androidsdk}/libexec/android-sdk";
          in
          androidPkgs.mkShell {
            packages = with androidPkgs; [
              (rust-bin.fromRustupToolchainFile ./rust-toolchain.toml)
              androidComposition.androidsdk
              cargo-ndk
              # opusic-sys in kestrel-audio builds libopus with CMake
              cmake
              # apksigner and keytool
              jdk17
              # `cargo xtask android-build` adds the native libraries to the APK
              zip
            ];
            env = {
              ANDROID_HOME = androidSdk;
              ANDROID_NDK_ROOT = "${androidSdk}/ndk/${ndkVersion}";
              ANDROID_NDK_HOME = "${androidSdk}/ndk/${ndkVersion}";
              JAVA_HOME = androidPkgs.jdk17.home;
              # What `cargo xtask android-build` packages besides the client
              KESTREL_OPENXR_LOADER_ANDROID = "${openxrLoaderAndroid pkgs}/lib/arm64-v8a/libopenxr_loader.so";
              KESTREL_FONT_DIR = "${pkgs.dejavu_fonts}/share/fonts/truetype";
            };
          };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
