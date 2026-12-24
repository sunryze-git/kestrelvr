#!/usr/bin/env bash
# Run from the checkout with nix develop --command scripts/flatpak/build.sh server|client
set -euo pipefail

mkdir -p build/flatpak
work=$(mktemp -d build/flatpak/stage.XXXXXXXX)
trap 'python3 -c "import shutil, sys; shutil.rmtree(sys.argv[1])" "$work"' EXIT
stage=$work/app
app=$stage/files
data=crates/kestrel-dashboard/data
base=io.github.sunryze_git.KestrelVR
target=${CARGO_TARGET_DIR:-target}
permissions=(--share=network --share=ipc --socket=wayland --socket=fallback-x11
    --filesystem=xdg-run/pipewire-0)
case ${1:-} in
server)
    id=$base.Dashboard
    arch=x86_64
    runtime=org.gnome.Platform
    version=51
    command=kestrel-dashboard
    permissions+=(--device=dri --own-name="$base" --filesystem=xdg-config/openxr:create
        --filesystem=xdg-run/wivrn:create
        --filesystem=xdg-run/SlimeVRRpc --filesystem=xdg-run/SlimeVRInput
        --filesystem=xdg-run/.flatpak/dev.slimevr.SlimeVR/xdg-run
        # Finding the host's VR apps, and starting them with flatpak-spawn --host.
        --talk-name=org.freedesktop.Flatpak --filesystem=host-os:ro
        --filesystem=xdg-data/applications:ro --filesystem=xdg-data/Steam:ro
        --filesystem=~/.steam:ro --filesystem=~/.var/app/com.valvesoftware.Steam:ro)
    session=build/flatpak/session
    # Flatpak shares a socket with the host only through a directory. This is the one path in a
    # directory that Steam's pressure-vessel shares with games.
    cmake -S server/monado -B "$session" -G Ninja -DCMAKE_BUILD_TYPE=Release \
        -DKESTREL_IPC_SOCKET=wivrn/comp_ipc
    cmake --build "$session"
    cargo build --locked --release -p kestrel-server -p kestrel-cli -p kestrel-dashboard
    install -Dm755 "$target"/release/{kestrel,kestrel-dashboard} -t "$app/bin"
    install -Dm755 scripts/flatpak/kestrel-server -t "$app/bin"
    install -Dm755 "$target/release/kestrel-server" "$session/kestrel-session" -t "$app/libexec"
    libs=$session/_deps/monado-build/src/xrt/targets
    install -Dm755 "$libs/openxr/libopenxr_kestrel.so" "$libs/libmonado/libmonado.so" -t "$app/share/kestrelvr"
    for program in "$app/bin/kestrel" "$app/bin/kestrel-dashboard" "$app/libexec/"*; do
        patchelf --remove-rpath --set-interpreter /lib64/ld-linux-x86-64.so.2 "$program"
    done
    patchelf --remove-rpath "$app/share/kestrelvr/"*.so
    install -Dm644 scripts/flatpak/openxr_kestrel.json -t "$app/share/kestrelvr"
    install -Dm644 "$data/$id.desktop" -t "$app/share/applications"
    ;;
client)
    id=$base.Client
    arch=aarch64
    runtime=org.freedesktop.Platform
    version=25.08
    command=kestrel-lobby
    # V4L2 decoding needs /dev/video* and the Frame's media devices. SteamVR is in /opt/steamvr
    # and talks to its clients through /dev/shm, which --device=all leaves out.
    permissions+=(--device=all --device=shm --filesystem=/opt/steamvr:ro
        --filesystem=xdg-config/openxr:ro --filesystem=xdg-config/openvr:ro
        --filesystem=xdg-data/Steam/steamapps/common/SteamVR:ro
        --filesystem=xdg-run/steamvr:ro)
    cargo xtask frame-build
    install -Dm755 "$target/aarch64-unknown-linux-gnu/release/kestrel-client" scripts/flatpak/kestrel-lobby -t "$app/bin"
    sdk="$target/steamrt4-sdk-arm64/$(awk -F'"' '/^const SDK_VERSION:/ {print $2}' crates/xtask/src/frame.rs)"
    install -Dm755 "$sdk/usr/lib/aarch64-linux-gnu/"{libopenxr_loader.so.1,libjsoncpp.so.26} -t "$app/lib"
    install -Dm644 "$sdk/usr/share/doc/libjsoncpp26/copyright" -t "$app/share/licenses/jsoncpp"
    install -Dm644 "$sdk/usr/share/doc/libopenxr-loader1/copyright" -t "$app/share/licenses/openxr-loader"
    install -Dm644 "scripts/flatpak/$id.desktop" -t "$app/share/applications"
    ;;
*)
    echo "Usage: $0 server|client" >&2
    exit 2
    ;;
esac
install -Dm644 "$data/$base.Dashboard.svg" "$app/share/icons/hicolor/scalable/apps/$id.svg"
install -Dm644 LICENSE -t "$app/share/licenses/$id"
cat > "$stage/metadata" <<META
[Application]
name=$id
runtime=$runtime/$arch/$version
sdk=${runtime%.Platform}.Sdk/$arch/$version
META
flatpak build-finish --command="$command" "${permissions[@]}" "$stage"
flatpak build-export --arch="$arch" "$work/repo" "$stage" stable
flatpak build-bundle --arch="$arch" --runtime-repo=https://flathub.org/repo/flathub.flatpakrepo \
    "$work/repo" "build/flatpak/$id.flatpak" "$id" stable
