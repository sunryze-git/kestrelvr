# Headset lobby spike

Spike for the headset UI in [architecture.md](../architecture.md) section 14, phase 3. [dashboard-toolkit.md](dashboard-toolkit.md) proposed egui with its `epaint` meshes and a small Vulkan renderer on the client's own `ash` device. The spike answers three questions:

- Does egui render into a Vulkan image on that device on the Steam Frame (Turnip, ARM64, inside SLR4)?
- What does a frame cost on the CPU and the GPU?
- How do controller aim rays become egui pointer input?

egui renders into a Vulkan image on the client's device on the Frame. A lobby-sized panel (1280x800 pixels, about 2,200 vertices) costs 0.28 ms of CPU and 0.21 ms of GPU time per frame at the median. Rays map onto the quad with a plane intersection, and an aim ray built in the session's reference space clicked an egui button on the Frame. The client grows by 3.4 MB stripped. The Slint fallback is not needed.

![The mock lobby read back from the quad's swapchain on the Frame](../images/headset-lobby-spike.png)

## Spike code

The code is not in the tree. It is in commit `f6f2052` (`git switch --detach f6f2052` to build or run it), at these paths:

| Piece | Where |
|---|---|
| egui painter: texture uploads, vertex and index buffers, one pipeline with dynamic rendering, scissor per clip rectangle | `crates/kestrel-client/src/xr/lobby/painter.rs`, `src/xr/shaders/egui.{vert,frag}` |
| Ray to quad intersection, quad placement in front of the head, trigger hysteresis to egui events | `crates/kestrel-client/src/xr/lobby/pointer.rs` |
| Quad swapchain, egui context, frame timing, read back | `crates/kestrel-client/src/xr/lobby/mod.rs`, `Headset::lobby` |
| Quad layer submission | `XrSink::end_with_quad` in `src/xr/sink.rs` |
| Mock lobby, scripted pointer, PNG output, timing summary | `crates/kestrel-client-linux/src/bin/lobby_spike.rs` |

There, everything is behind the `lobby` feature of `kestrel-client` and `kestrel-client-linux`, except two changes to `renderer.rs` in every build: its SPIR-V source check became a helper the egui shaders share, and `shader_module` became `pub(crate)`.

The spike uses egui 0.37.0 without default features. The existing ash renderer that was checked, egui-ash-renderer 0.13.0 (MIT), was not used: it depends on egui 0.36 and on ash 0.38 from crates.io, while the workspace pins ash to a git revision (architecture.md section 11), so it would link a second ash. The painter written instead is about 790 lines of code without comments and tests.

Text uses a font loaded at run time, by default `/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf`, which SLR4 ships. egui's `default_fonts` feature was left off because `epaint_default_fonts` is licensed `(MIT OR Apache-2.0) AND OFL-1.1 AND Ubuntu-font-1.0`, and `deny.toml` allows neither OFL-1.1 nor Ubuntu-font-1.0.

Colour follows the eye renderer. The quad swapchain takes the client's preferred format, and SteamVR gave `R8G8B8A8_SRGB`. The fragment shader multiplies egui's gamma-encoded, premultiplied vertex colour and texture in gamma-encoded values, as egui expects, then writes linear colour. Blending therefore happens on linear values, as in `egui-wgpu` for sRGB targets. The panel's fill, set to sRGB (28, 30, 34), read back as exactly that, and the rounded corners read back with alpha 0. The quad is submitted with `XR_COMPOSITION_LAYER_BLEND_TEXTURE_SOURCE_ALPHA_BIT` and premultiplied alpha.

## Running it

At commit `f6f2052`:

```sh
nix develop --command cargo xtask frame-lobby-spike
scp target/aarch64-unknown-linux-gnu/release/lobby-spike steamos@frame:<dir>/kestrel-client
# on the Frame, in <dir>:
~/.local/share/Steam/steamapps/common/SteamLinuxRuntime_4-arm64/run -- \
  ./kestrel-client --frames 900 --png lobby.png
```

The binary is copied as `kestrel-client` so SteamVR uses the client's per-binary settings ([frame.md](../frame.md#steamvr-settings-per-binary-name)). `--pointer controller` drives the pointer with the right controller instead of the script. `--width-px`, `--pixels-per-point`, `--width-m` and `--distance-m` change the panel. On the desktop it runs against `monado-service` like `tests/openxr.rs`, with `--font` naming a font file.

The script moves a ray from the panel's top left to the Pair button, presses the trigger for 6 frames, moves to the second PC's row and captures the image at frame 120, then sweeps a figure of eight over the panel. Its rays start 0.5 m in front of the quad, below and to the right like a right hand, and go through `QuadPlacement::hit` like controller rays.

## Results

Steam Frame: SteamOS 0.5.10 (build 20261118.6185655), SteamVR/OpenXR 2.19.4, Turnip Adreno 750, Mesa 27.0.0-devel (git-4e819fcaa2), inside SLR4, headset not worn. Release build, 900 frames per run. Times in ms, frame 1 left out of the statistics:

| Stage | Frame 1 | Median | p95 | Max |
|---|---|---|---|---|
| `run_ui` (input, layout, shapes) | 4.36 | 0.20 | 0.52 | 2.67 |
| `tessellate` | 0.07 | 0.07 | 0.26 | 0.49 |
| CPU total (`run_ui`, `tessellate`, buffer and texture copies) | 6.64 | 0.28 | 0.78 | 5.76 |
| GPU, timestamps around texture copies and draw | 0.13 | 0.21 | 0.22 | 0.30 |
| `vkQueueSubmit2` with recording | 0.16 | 0.06 | 0.15 | 0.42 |
| `vkWaitForFences` | 0.31 | 1.27 | 8.40 | 9.00 |

The table is the last of five runs at this size. In the other four the medians were within 0.03 ms for `run_ui`, `tessellate` and GPU time. Frame 1 builds the font atlas and uploads 2 MB of it. The later maxima of 2 to 5 ms were not traced; frames that add glyphs to the atlas, such as the pairing code at 40 points, are the likely cause. The last frame had 2,186 vertices, 6,246 indices and 2 draw calls.

A 1920x1200 panel at 3 pixels per point took 0.43 ms of GPU time at the median, against 0.21 ms at 1280x800. CPU medians rose by at most 0.04 ms.

Most of the fence wait comes from the gap before each submission, not from the draw. While the session is `SYNCHRONIZED`, SteamVR returned from `xrWaitFrame` about 16 times a second (900 frames in 53 to 60 s, with a predicted display period of 11.11 ms), so the lobby submitted work about every 60 ms. A build that drew each frame twice and timed the second wait measured 0.33 ms median and 0.70 ms p95. That build was not committed. The wait inside a streaming session at 90 Hz, with a busy GPU, was not measured.

On the PC (Radeon RX 9070 XT, RADV, Mesa 26.3.1) against Monado's null compositor: `run_ui` 0.05 ms, `tessellate` 0.02 ms, GPU 0.014 ms at the median over 400 frames. Its read-back image has the same alpha as the Frame's in every pixel. 4,046 of 1,024,000 pixels differ in colour, by at most 9 of 255. Two Frame runs gave identical images.

OpenXR: every one of the 900 `xrEndFrame` calls per run with the quad layer succeeded. The runtime set `shouldRender` in 1 of them. Nobody wore the headset, so whether SteamVR shows the quad, and how readable DejaVu Sans is at 2 pixels per point on a 1 m panel 1.2 m away, were not checked.

Pointer: on the Frame the scripted ray clicked the Pair button once, and the image shows the pairing state, the hovered row and the pointer dot. The right controller was not tracked in any frame of any run, so real controller rays were not tried on the Frame. Unit tests in `pointer.rs` cover the mapping: centre and offset hits, rays from behind or pointing away, a quad turned 90 degrees, placement in front of a turned and tilted head, scripted rays hitting their target, one click per trigger pull, and release with `PointerGone` when the ray leaves the quad. Run them at `f6f2052` with `cargo nextest run -p kestrel-client --features lobby lobby`.

## Binary size

Built with `cargo xtask frame-lobby-spike` and stripped with `llvm-strip`, with the spike linked into `kestrel-client` for this measurement only:

| | Stripped |
|---|---|
| `kestrel-client` | 5.71 MB |
| `kestrel-client` with the spike linked in | 9.13 MB (+3.42 MB) |

Of 2.75 MB of added symbols, egui, epaint and emath are 0.63 MB. egui 0.37's text stack (harfrust, read-fonts, skrifa, vello_cpu, vello_common, kurbo, fearless_simd, color) is 1.28 MB and cannot be turned off. Generic code instantiated in `core`, `alloc` and `hashbrown` is 0.54 MB. The PNG encoder, which only the spike needs, is about 0.1 MB, and the lobby module of `kestrel-client` 42 KB. The remaining 0.16 MB of symbols was not broken down. The stripped file grew 0.67 MB more than the symbols did; `.rodata` is 0.36 MB of that.

## Recommendation

Build the lobby with egui and the spike's painter.

To keep from the spike:

- `painter.rs` and its shaders. Its buffer and memory helpers, and the read back in `mod.rs`, duplicate code in `renderer.rs` (`mapped_buffer`, `ReadBack`, `srgb_rgb`). Share them when the painter becomes permanent.
- `pointer.rs` and its tests.
- `XrSink::end_with_quad`, extended so a frame can carry the quad alone or on top of the projection layer, for a menu during a stream.
- Swapchain creation in `Headset::lobby`.

Leave out the `lobby-spike` binary, the mock lobby, the PNG output, `cargo xtask frame-lobby-spike` and the per-frame timing fields. Keep the read back only for tests.

For the real lobby:

- Do not draw when nothing changed. egui reports when it needs a repaint, and the quad can keep its last released image in later frames; this was not tried. Waiting for the fence every frame, as the spike does, cost 8.4 ms at p95 when the GPU had been idle.
- Draw the aim ray in the scene. The spike only draws a dot on the panel. Let the last hand that pulled its trigger own the pointer, and map the thumbstick to scrolling.
- Choose the font with the license in mind: ship a font file next to the binary, use the one SLR4 has, or allow OFL-1.1 and Ubuntu-font-1.0 in `deny.toml` for egui's fonts. Whether an embedded font is compatible with the GPL binary was not reviewed.
- Check text size and panel distance in a worn headset. Then run the design review that architecture.md asks for.
- Measure the fence wait and frame cost again in a `FOCUSED` session at 90 Hz, and with the right controller in hand.
