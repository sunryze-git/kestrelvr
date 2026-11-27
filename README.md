<img src="assets/icon.svg" width="64" height="64" alt="">

# KestrelVR

Wireless PC VR streaming for Linux. KestrelVR runs OpenXR games, and OpenVR games through xrizer, on a Linux PC and streams them to a standalone headset over Wi-Fi.

KestrelVR is early in development. It streams OpenXR apps, including Beat Saber through Proton, from a PC to a Steam Frame over Wi-Fi ([results](docs/results/phase1-beatsaber.md)). OpenVR games run through xrizer ([results](docs/results/openvr-xrizer.md)). The target is the Steam Frame with an AMD GPU.

- [Architecture](docs/architecture.md): design, roadmap and open questions
- [Research](docs/research.md): WiVRn, ALVR, the Linux VR stack and headset platforms, with sources
- [Protocol](docs/protocol.md): wire protocol 1.8
- [Server](docs/server.md) and [dashboard](docs/dashboard.md): the daemon, the `kestrel` CLI and the desktop GUI
- [Steam Frame builds](docs/frame.md): cross-building and running on the headset
- [Contributing](CONTRIBUTING.md)

## Development

Everything runs inside the Nix dev shell:

```sh
nix develop --command cargo test --workspace         # Rust crates
nix develop --command cargo xtask frame-build        # Steam Frame binaries
nix develop --command cmake -S server/monado -B build/session -G Ninja
nix develop --command cmake --build build/session    # kestrel-session with Monado
```

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
