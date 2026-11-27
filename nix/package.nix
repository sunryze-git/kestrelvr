{
  lib,
  stdenv,
  src,
  version,
  rustToolchain,
  makeRustPlatform,
  fetchgit,
  fetchCrate,
  cmake,
  ninja,
  pkg-config,
  python3,
  glslang,
  eigen,
  vulkan-headers,
  vulkan-loader,
  systemdLibs,
  pipewire,
  gtk4,
  libadwaita,
  wrapGAppsHook4,
  makeWrapper,
}:
let
  rustPlatform = makeRustPlatform {
    cargo = rustToolchain;
    rustc = rustToolchain;
  };
  monado = fetchgit {
    url = "https://gitlab.freedesktop.org/monado/monado.git";
    rev = lib.fileContents ../server/monado/monado-rev;
    hash = "sha256-yGkuD2jAG/ACSGkH1Cz8o23wHLtEqtNCUe2kS5OyC68=";
  };
  # The commit server/monado/CMakeLists.txt pins.
  corrosion = fetchgit {
    url = "https://github.com/corrosion-rs/corrosion.git";
    rev = "1499b14e4906a2890f5cee1547c8848db261753d";
    hash = "sha256-ppuDNObfKhneD9AlnPAvyCRHKW3BidXKglD1j/LE9CM=";
  };
  # Corrosion only uses a cxxbridge on PATH whose version equals the cxx crate's in Cargo.lock;
  # otherwise it runs cargo install, which needs the network.
  cxxVersion =
    (lib.findFirst (package: package.name == "cxx") null
      (builtins.fromTOML (builtins.readFile ../Cargo.lock)).package
    ).version;
  cxxbridge = rustPlatform.buildRustPackage {
    pname = "cxxbridge-cmd";
    version = cxxVersion;
    src = fetchCrate {
      pname = "cxxbridge-cmd";
      version = cxxVersion;
      hash = "sha256-FoJLgJM+rBwOZasK5XdwTERE94Amm6wXQgCaa4+kTZ0=";
    };
    cargoHash = "sha256-EivjOBEm3C46dv5uxRul6QbHKKfH9zNvlNN+wOIVFRo=";
  };
  binaries = [
    "kestrel-server"
    "kestrel-cli"
    "kestrel-dashboard"
  ];
in
stdenv.mkDerivation {
  pname = "kestrelvr";
  inherit version src;

  cargoDeps = rustPlatform.importCargoLock {
    lockFile = ../Cargo.lock;
    outputHashes."ash-0.38.0+1.4.352" = "sha256-8EV88ytSnIpaci2rHoHlVccoQCltw+yaEVTcrMzWGiM=";
  };

  nativeBuildInputs = [
    rustToolchain
    rustPlatform.cargoSetupHook
    rustPlatform.bindgenHook
    cxxbridge
    cmake
    ninja
    pkg-config
    python3
    glslang
    wrapGAppsHook4
    makeWrapper
  ];

  buildInputs = [
    eigen
    vulkan-headers
    vulkan-loader
    systemdLibs
    pipewire
    gtk4
    libadwaita
  ];

  cmakeDir = "../server/monado";
  cmakeFlags = [
    (lib.cmakeFeature "FETCHCONTENT_SOURCE_DIR_MONADO" "${monado}")
    (lib.cmakeFeature "FETCHCONTENT_SOURCE_DIR_CORROSION" "${corrosion}")
    (lib.cmakeBool "FETCHCONTENT_FULLY_DISCONNECTED" true)
  ];

  postBuild = ''
    (cd .. && cargo build --release --offline ${lib.concatMapStringsSep " " (p: "-p ${p}") binaries})
  '';

  installPhase = ''
    runHook preInstall

    install -Dm755 kestrel-session -t $out/bin
    install -Dm755 ../target/release/{kestrel-server,kestrel,kestrel-dashboard} -t $out/bin

    install -Dm755 _deps/monado-build/src/xrt/targets/openxr/libopenxr_kestrel.so -t $out/lib
    libmonado=$(readlink -f _deps/monado-build/src/xrt/targets/libmonado/libmonado.so)
    install -Dm755 $libmonado -t $out/lib
    mkdir -p $out/share/openxr/1
    cat > $out/share/openxr/1/openxr_kestrel.json <<EOF
    {
        "file_format_version": "1.0.0",
        "runtime": {
            "name": "Monado",
            "library_path": "$out/lib/libopenxr_kestrel.so",
            "MND_libmonado_path": "$out/lib/$(basename $libmonado)"
        }
    }
    EOF

    install -Dm644 ../crates/kestrel-server/kestrel-server.service -t $out/lib/systemd/user
    substituteInPlace $out/lib/systemd/user/kestrel-server.service \
      --replace-fail /usr/bin/kestrel-server $out/bin/kestrel-server
    install -Dm644 ../crates/kestrel-dashboard/data/io.github.sunryze_git.KestrelVR.Dashboard.desktop \
      -t $out/share/applications
    install -Dm644 ../crates/kestrel-dashboard/data/io.github.sunryze_git.KestrelVR.Dashboard.svg \
      -t $out/share/icons/hicolor/scalable/apps

    runHook postInstall
  '';

  # Only the dashboard needs the GTK environment.
  dontWrapGApps = true;
  postFixup = ''
    wrapGApp $out/bin/kestrel-dashboard
    wrapProgram $out/bin/kestrel-server \
      --set-default KESTREL_RUNTIME_MANIFEST $out/share/openxr/1/openxr_kestrel.json
  '';

  meta = {
    description = "Streams OpenXR and OpenVR games from a Linux PC to a standalone VR headset";
    homepage = "https://github.com/sunryze-git/kestrelvr";
    license = lib.licenses.gpl3Plus;
    platforms = [ "x86_64-linux" ];
    mainProgram = "kestrel";
  };
}
