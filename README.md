<img src="assets/icon.svg" width="64" height="64" alt="">

# KestrelVR

Wireless PC VR streaming for Linux. KestrelVR runs OpenXR games, and OpenVR games through xrizer, on a Linux PC and streams them to a standalone headset over Wi-Fi.

KestrelVR is early in development. A session streams `hello_xr` to a desktop client on one machine and to a Steam Frame over Wi-Fi ([results](docs/results/phase1-frame.md)). The target is the Steam Frame with an AMD GPU.

- [Architecture](docs/architecture.md): design, roadmap and open questions
- [Research](docs/research.md): WiVRn, ALVR, the Linux VR stack and headset platforms, with sources
- [Protocol](docs/protocol.md): wire protocol 1.6
- [Server](docs/server.md) and [dashboard](docs/dashboard.md): the daemon, the `kestrel` CLI and the desktop GUI
- [Steam Frame builds](docs/frame.md): cross-building and running on the headset
- [Quest client](docs/quest.md): plan for the Android client on the Quest 3 and 3S
- [Contributing](CONTRIBUTING.md)

## Development

Everything runs inside the Nix dev shell:

```sh
nix develop --command cargo test --workspace         # Rust crates
nix develop --command cargo xtask frame-build        # Steam Frame binaries
nix develop .#android --command cargo xtask android-build   # Quest APK
nix develop --command cmake -S server/monado -B build/session -G Ninja
nix develop --command cmake --build build/session    # kestrel-session with Monado
nix develop .#android --command cargo ndk -t arm64-v8a -P 32 check -p kestrel-client --features openxr,lobby,kestrel-decode/mediacodec,kestrel-audio/aaudio -p kestrel-proto -p kestrel-transport -p kestrel-fec -p kestrel-decode -p kestrel-audio -p kestrel-client-android
```

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
