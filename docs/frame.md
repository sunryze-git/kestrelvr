# Steam Frame builds

The Frame runs native Linux arm64 programs inside Steam Linux Runtime 4 (SLR4). KestrelVR builds them on an x86_64 Linux host by cross-compiling against the SLR4 arm64 SDK sysroot.

## Build

```sh
nix develop --command cargo xtask frame-build
```

The first run downloads the pinned SDK sysroot (775 MB, 2.5 GB unpacked) from `repo.steampowered.com` into `target/steamrt4-sdk-arm64/`, checks its SHA-256 and unpacks it. Later runs reuse it. The command builds `kestrel-client-linux` with only its `v4l2` feature, so the client decodes with the Frame's V4L2 decoder and leaves out the default FFmpeg decoder, which the SLR4 lacks. It prints the path of each binary, currently `target/aarch64-unknown-linux-gnu/release/kestrel-probe` and `target/aarch64-unknown-linux-gnu/release/kestrel-client`.

The client's audio ([audio.md](audio.md)) adds two native parts. libopus is compiled from source with CMake and the host's `clang` against the sysroot and linked statically. The PipeWire bindings are generated with bindgen from the sysroot's headers, found with `pkg-config` in the sysroot, and the client links the sysroot's `libpipewire-0.3.so.0` dynamically; SLR4 ships it (1.4.2). `cargo xtask` sets the target's `CC`, `AR`, `CFLAGS`, bindgen and `pkg-config` variables for this.

Outside the Nix shell, the build needs `curl`, `sha256sum`, `tar`, `cmake`, `pkg-config`, `ar`, an unwrapped `clang` with libclang, `ld.lld` and the `aarch64-unknown-linux-gnu` Rust target. Set `CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER` if `clang` on `PATH` is a wrapper that adds host library paths, as the Nix one does; the build also uses it as the C compiler and as bindgen's `clang`.

### Sysroot instead of the SDK container

WiVRn builds its Frame client inside the `registry.gitlab.steamos.cloud/steamrt/steamrt4/sdk/arm64` image on an arm64 CI runner. That image is the same sysroot tarball plus a sudoers file (see the image's `.Dockerfile` next to the tarball). On an x86_64 host that container needs qemu-user registered with binfmt_misc, which needs root, and runs the whole compiler under emulation. Linking against the unpacked sysroot gives the same glibc (2.41) and libraries without either.

### OpenXR loader

The SLR4 arm64 SDK and Platform runtime ship only the shared Khronos loader, `libopenxr_loader.so.1` (Debian package `libopenxr-loader1` 1.1.47), and no static `libopenxr_loader.a`. SteamOS outside the container has no loader on the library path ([WiVRn #1130](https://github.com/WiVRn/WiVRn/pull/1130)). Binaries therefore load `libopenxr_loader.so.1` at run time (the `openxr` crate's `loaded` feature) and get OpenXR only when started inside SLR4. Vulkan is loaded the same way from `libvulkan.so.1`.

## Run the client on the Frame

`kestrel-client` is the client of [client.md](client.md). Start it inside SLR4 like the probe, with `%command% --openxr` as launch options to pick a PC in the lobby ([lobby.md](lobby.md)), or with the server's address to connect at once, for example `%command% --openxr 192.168.1.20:9870`. It decodes both eyes with the Iris decoder and samples the decoded dmabufs in place ([client.md](client.md#openxr)).

From a terminal, pair once and then run a frame check against `kestrel-session` ([session.md](session.md#running)):

```sh
~/.local/share/Steam/steamapps/common/SteamLinuxRuntime_4-arm64/run -- \
  ./kestrel-client 192.168.1.20:9770 --openxr --pair
~/.local/share/Steam/steamapps/common/SteamLinuxRuntime_4-arm64/run -- \
  ./kestrel-client 192.168.1.20:9770 --openxr --frames 900 --snapshot snap --stats-json stats.jsonl
```

The client plays the server's audio on the Frame's default output through PipeWire, which SLR4 makes reachable inside the container ([client.md](client.md#audio)); `--no-audio` turns it off.

On SteamOS 0.5.10 with SteamVR running and the headset not worn, the client decoded every frame of both eyes on the hardware at 1.2 ms median, but the OpenXR session stayed `SYNCHRONIZED` and SteamVR asked for no frame to be rendered, so nothing was shown and no snapshot was saved ([results/frame-client.md](results/frame-client.md)). In later runs the session reached `VISIBLE` and `FOCUSED` and frames ended with a projection layer ([results/phase1-frame.md](results/phase1-frame.md)). SteamVR ignores controller vibrations while the session is not focused ([results/frame-controllers.md](results/frame-controllers.md)).

### SteamVR settings per binary name

SteamVR keeps per-application settings in `~/.config/openvr/config/steamvr.vrsettings`. An OpenXR application's entry is named after the application name it gives OpenXR and its executable's file name: `system.generated.openxr.kestrelvr.kestrel-client` for the client. On the test Frame that entry held `"preferredRefreshRate" : 90` and `"resolutionOverride" : 2160`, and a binary named `kestrel-client` got a recommended size of 2160x2160 and 90 Hz from any directory. The same 1.1 build copied as `kestrel-client-1.1` got 1728x1728, and the session paced it at 72 fps ([results/phase2-frame.md](results/phase2-frame.md)). Other names used for test builds (`kestrel-client-p1`, `kestrel-client-diag`) have controller binding files in `~/.config/openvr/config/openxr/` but no entry in `steamvr.vrsettings`. To compare builds at the same resolution and refresh rate, name each `kestrel-client` and keep them in separate directories.

SteamVR switches the display to the entry's refresh rate when the client starts, and again when the rate is changed in SteamVR's settings while the client runs. On 2026-11-24 its `vrcompositor.txt` log showed the display switching to 144, 108 and 120 Hz within 6 s during one client session, each about 0.1 s after the log named the new preferred rate. The panel's DSI connector lists modes of 120, 144, 108, 96, 90, 80 and 72 Hz. On 2026-11-25, with 120 Hz set for `kestrel-client`, the client's OpenXR session listed only 90 Hz right after `xrCreateSession`. SteamVR switched the display to 120 Hz 0.1 s later, and at frames 100, 400 and 700 the session listed only 120 Hz. `xrRequestDisplayRefreshRateFB` returned `XR_ERROR_DISPLAY_REFRESH_RATE_UNSUPPORTED_FB` for 90 Hz, and SteamVR's log showed no request to change the rate. In these runs only SteamVR's settings changed the rate.

## Test the renderer on the Frame

The renderer's dmabuf path is checked on the Frame by `samples_v4l2_pictures_like_uploaded_copies` ([client.md](client.md#openxr)), a unit test of `kestrel-client-xr` that needs the Iris decoder. Build the core, lobby and renderer test binaries for the Frame:

```sh
nix develop --command cargo xtask frame-tests
```

Cargo prints the three paths under `target/aarch64-unknown-linux-gnu/release/`. Copy the renderer test binary to the Frame and run the ignored renderer tests inside SLR4:

```sh
~/.local/share/Steam/steamapps/common/SteamLinuxRuntime_4-arm64/run -- \
  ./kestrel_client_xr-<hash> --ignored --test-threads 1 --nocapture renderer
```

The Main 10 renderer tests are `samples_v4l2_main_10_pictures_like_uploaded_copies`, which needs Iris to decode Main 10 into P010, `samples_p010_dmabufs_in_place` and `draws_p010_pictures_as_bt709_colour`; the first prints the decoder's answer to the Main 10 check and the decode time. The three 8-bit renderer tests pass on Turnip ([results/frame-client.md](results/frame-client.md)). `kestrel_client_lobby-<hash>` holds the lobby's headset test, which draws every lobby screen into a quad layer and reads it back ([lobby.md](lobby.md#tests)). Copy it as `kestrel-client`, so SteamVR applies the client's settings, and run it with `--ignored --exact headset::lobby_screens_on_the_headset --nocapture`. SLR4 and SteamOS 0.5.10 ship no Khronos validation layer, so they ran without one.

## Run the probe on the Frame

Copy `kestrel-probe` to the Frame, for example with `scp` from desktop mode if SSH is enabled, and make it executable.

As a non-Steam game:

1. In Steam, add `kestrel-probe` as a non-Steam game.
2. In its properties, under Compatibility, force the Steam Linux Runtime 4 compatibility tool.
3. Set the launch options to `%command% --output kestrel-probe.txt`. The report is written to the shortcut's start-in directory, which defaults to the directory holding the binary. Add `--json` for JSON.
4. Start it from the library and read the report back.

From a terminal, with the SLR4 arm64 runtime unpacked (`SteamLinuxRuntime_4-arm64.tar.xz` from `https://repo.steampowered.com/steamrt4/images/`, or the copy Steam installs):

```sh
~/.local/share/Steam/steamapps/common/SteamLinuxRuntime_4-arm64/run -- \
  ./kestrel-probe --json --output kestrel-probe.json
```

On SteamOS 0.5.10 with SteamVR running, this finds the OpenXR runtime without any `PRESSURE_VESSEL_*` variable, over SSH as well. Steam installs the runtime at the path above.

Run outside SLR4, the probe still reports Vulkan and V4L2, and reports OpenXR as unavailable because the loader is missing.

## Test the hardware decoder

`--decode` adds a decode test to the report. The probe decodes two bundled clips with the `v4l2` backend of `kestrel-decode` ([decode.md](decode.md)), H.265 Main and then AV1 Main 10-bit, each 60 frames at 2160x2160 with a keyframe every 30. It reads each picture back through a CPU mapping of its dmabuf and compares it with a hash of a software decode of the same clip (libavcodec for H.265, libdav1d for AV1). Use it as a launch option (`%command% --decode --output kestrel-probe.txt`) or from a terminal:

```sh
./kestrel-probe --decode --output kestrel-probe.txt
```

The decode test does not need SLR4. The report has a section for each clip, which holds:

| Line | Expected on a working decoder |
|---|---|
| device | the Iris decoder node, driver `iris_driver` |
| pictures | 60 of 60 access units |
| decode time | time from receiving an access unit to its picture; well under the 11.1 ms frame time at 90 Hz |
| layout | `NV12 2160x2160` for H.265 and `P010 2160x2160` for AV1, modifier `0x0`, chroma offset at least stride times 2160 |
| pictures match | 60, none differ |
| resume after flush | 0 drained (1 or more if the decoder holds pictures back), first picture frame 30, 30 pictures |
| corrupt frame 1 | a keyframe request at frame 1, 0 pictures before the keyframe, recovered at frame 30. No request means the decoder does not report damaged input. |

On the Frame all of these held ([results/frame-probe.md](results/frame-probe.md), [results/frame-av1.md](results/frame-av1.md)).

A different first picture after the flush, pictures that differ, or a missing keyframe request each point at a part of [decode.md](decode.md) that the Frame does not behave as assumed.

Not yet tested on a Frame: the compatibility tool's name in the Steam UI, whether a relative `--output` path lands in the shortcut's start-in directory (from a shell it lands in the working directory), and the probe without SteamVR running. The probe's OpenXR session runs no frames, and in its run it listed 72 Hz as the only refresh rate. SteamVR sets the rate per application ([above](#steamvr-settings-per-binary-name)).
