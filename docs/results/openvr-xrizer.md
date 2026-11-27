# OpenVR apps through xrizer, 2026-11-27

OpenVR apps streamed through xrizer into `kestrel-session` on the RX 9070 XT, to the headless client on the same machine. xrizer was a6c27cc4 from nixpkgs, selected in `~/.config/openvr/openvrpaths.vrpath`. Each run used its own session on port 9790 and its own key store.

## hellovr_vulkan

Valve's `hellovr_vulkan` from the OpenVR SDK 2.15.6, with `XR_RUNTIME_JSON` pointing at the session's runtime manifest.

- With its default 4x MSAA, xrizer panicked on the first `Submit`: it creates a swapchain with the app's sample count, and Monado allows 1 (`XR_ERROR_VALIDATION_FAILURE`, `sampleCount == 4`).
- With `-msaa 1`, it streamed 1832x1920 per eye for 40 s at 85 to 90 fps with no missing frames and 3.4 ms decode at p50. The decoded eyes showed the cube field and both controller models, with parallax between the eyes.
- When the session ended under it, xrizer panicked on `ERROR_INSTANCE_LOST` from `xrAcquireSwapchainImage`, and the app aborted.
- In one run, `hellovr_vulkan` exited on its own after 16 s with status 0 while the stream was healthy. A 40 s run did not repeat it.

## VRChat through Steam

VRChat, started with `steam steam://rungameid/438100` and no launch options, runs inside Steam's pressure-vessel container. The container has a private `$XDG_RUNTIME_DIR` that holds only the sockets pressure-vessel shares, and among runtime sockets it shares `monado_comp_ipc` and `wivrn/comp_ipc`. With the session's socket named `kestrel_comp_ipc`, xrizer failed with `ERROR_RUNTIME_UNAVAILABLE`. With `monado_comp_ipc` ([session.md](../session.md#startup)), three apps connected in turn: Steam's own check (`steam`), Proton's `wineopenxr test instance` and `VRChat`.

Once VRChat had loaded, the stream ran at 86 to 90 fps per eye with no missing frames. Decode took 4.1 ms and commit to decoded 8.5 ms at p50. It dropped to 6.5 fps for a few seconds while VRChat loaded. VRChat was closed before the session.

The session existed before VRChat started. Whether a game started before a headset connects finds the session later was not tested.

## Not tested

- An OpenVR game on the Steam Frame, and for longer than a minute.
- The OpenVR runtime switching: `openvrpaths.vrpath` pointed at xrizer before these runs.
