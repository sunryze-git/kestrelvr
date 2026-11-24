# Controllers and headset identity on the Steam Frame, 2026-11-23

Runs on a Steam Frame with SteamOS 0.5.10 and SteamVR/OpenXR 2.19.4, with `kestrel-client --openxr` inside SLR4 and the PC on the same LAN. The headset was not worn. In every run the client's OpenXR session went from `IDLE` to `READY` to `SYNCHRONIZED` and stayed there, so it was never focused and the controllers reported no interaction profile.

## Haptics

`kestrel-test-server --vibrate` streamed 1728x1728 at 90 Hz to the client, started with `RUST_LOG=info,kestrel_client::xr::input=debug --frames 1800`. The server sent 26 haptics records in 20 s, and the client logged one OpenXR call for each:

| Record | Call | Result | Count |
|---|---|---|---|
| 200 ms at 160 Hz, 200 ms at frequency 0, shortest (-1), 1 s | `xrApplyHapticFeedback` | `XR_SESSION_NOT_FOCUSED` | 21 |
| duration 0 | `xrStopHapticFeedback` | `XR_SUCCESS` | 5 |

`XR_SESSION_NOT_FOCUSED` is a success code: the runtime accepted the call and ignored the vibration because the session was not focused. Whether `xrApplyHapticFeedback` returns `XR_SUCCESS` and the controllers vibrate in a focused session has not been checked, since that needs the headset worn. The same run with the headset on, after pairing as in [client.md](../client.md#usage):

```sh
nix develop --command cargo run --release -p kestrel-test-server -- --listen <PC address>:9870 --vibrate
RUST_LOG=info,kestrel_client::xr::input=debug \
  ~/.local/share/Steam/steamapps/common/SteamLinuxRuntime_4-arm64/run -- \
  ./kestrel-client <PC address>:9870 --openxr --frames 1800
```

## Headset identity

`kestrel-session` on the PC streamed to the client, and `hello_xr` ran against the session. The session logged `SteamVR/OpenXR : cv connected`, and `hello_xr` logged `System Properties: Name=SteamVR/OpenXR : cv VendorId=10462` (`0x28de`), the values the Frame's runtime reports to the client.

## Frame controller profile

The client was built with a temporary change that enabled `XR_VALVE_frame_controller_interaction` and suggested bindings for it, mapped onto the input records as SteamVR's own Touch mapping does: X from `dpad_down`, Y from the other three directions, A from `a`, B from `b`, `x` and `y`, the left menu button from `view`. SteamVR listed the extension and answered:

| Suggested bindings | Result |
|---|---|
| `/interaction_profiles/valve/frame_controller_valve` and `/interaction_profiles/valve/frame_controller`, the inputs above, grip and aim poses, trigger, squeeze, thumbstick and haptic output | accepted |
| either, adding `thumbrest/touch` | `XR_ERROR_PATH_UNSUPPORTED` |
| either, adding `bumper/click`, `squeeze/touch`, `squeeze/click`, `system/click` or `trigger/click` | accepted |

`xrGetCurrentInteractionProfile` returned no profile for either hand throughout, so no input values were compared between the two profiles. The Touch mapping is read from SteamVR's `frame_controller_remapping.json` on the Frame, which also lets the bumper drive the Touch trigger; it was not checked with the controllers in hand.
