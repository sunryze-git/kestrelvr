<img src="assets/icon.svg" width="64" height="64" alt="">

# KestrelVR

Wireless PC VR streaming for Linux. KestrelVR runs OpenXR games, and OpenVR games through xrizer, on a Linux PC and streams them to a standalone headset over Wi-Fi.

KestrelVR is early in development. It streams OpenXR apps, including Beat Saber through Proton, from a PC to a Steam Frame over Wi-Fi ([results](docs/results/phase1-beatsaber.md)). OpenVR games run through xrizer ([results](docs/results/openvr-xrizer.md)). The target is the Steam Frame with an AMD GPU.

- [Architecture](docs/architecture.md): design, roadmap and open questions
- [Research](docs/research.md): WiVRn, ALVR, the Linux VR stack and headset platforms, with sources
- [Protocol](docs/protocol.md): wire protocol 1.12
- [Server](docs/server.md) and [dashboard](docs/dashboard.md): the daemon, the `kestrel` CLI and the desktop GUI
- [Steam Frame builds](docs/frame.md): cross-building and running on the headset
- [Quest client](docs/quest.md): plan for the Android client on the Quest 3 and 3S
- [SlimeVR trackers](docs/slimevr.md): full-body trackers from SlimeVR Server v21 or the server rewrite through SolarXR
- [Contributing](CONTRIBUTING.md)

## Install

Releases are on the [releases page](https://github.com/sunryze-git/kestrelvr/releases), with their changes in [CHANGELOG.md](CHANGELOG.md).

The [experimental Flatpaks](docs/flatpak.md) package **KestrelVR Dashboard** with the server on the PC and **KestrelVR Client** on Steam Frame. Open the dashboard to start the server, then start the client to pair.

For a native PC installation, install the Nix flake of a release, for example `nix profile install github:sunryze-git/kestrelvr/v26.12`, and start `kestrel-server` or its user unit, `kestrel-server.service`. Then run `kestrel runtime make-default` and `kestrel doctor`. On NixOS, the flake's NixOS module sets up the unit, the firewall and the default runtime ([server.md](docs/server.md#nixos)). On other distributions, build from source as below.

On the Steam Frame, unpack `kestrelvr-frame-<version>-arm64.tar.gz`, add `kestrel-client` as a non-Steam game with the Steam Linux Runtime 4 compatibility tool and `%command% --openxr` as launch options, and start it to reach the lobby ([frame.md](docs/frame.md#run-the-client-on-the-frame)).

## Development

Everything runs inside the Nix dev shell:

```sh
nix develop --command cargo test --workspace         # Rust crates
nix develop --command cargo xtask frame-build        # Steam Frame binaries
nix develop .#android --command cargo xtask android-build   # Quest APK
nix develop --command cmake -S server/monado -B build/session -G Ninja
nix develop --command cmake --build build/session    # kestrel-session with Monado
nix develop .#android --command cargo ndk -t arm64-v8a -P 32 check -p kestrel-client-core -p kestrel-client-lobby -p kestrel-client-xr --features kestrel-decode/mediacodec,kestrel-audio/aaudio -p kestrel-proto -p kestrel-transport -p kestrel-fec -p kestrel-decode -p kestrel-audio -p kestrel-client-android
```

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
