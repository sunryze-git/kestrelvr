# Passthrough in a stream

An app or overlay on the PC that ends its frames with `XR_ENVIRONMENT_BLEND_MODE_ALPHA_BLEND` shows the room behind its transparent pixels on the headset. The headset lobby does the same for its own frames ([lobby.md](lobby.md#panel)).

Passthrough follows the lobby's Passthrough setting, which is on by default ([lobby.md](lobby.md#choices-kept)). An app asks for it by choosing `ALPHA_BLEND` from `xrEnumerateEnvironmentBlendModes` and ending its frames with it. The room then shows wherever the app's frame is transparent.

The Steam Frame on SteamVR 2.19.4 lists `[OPAQUE, ALPHA_BLEND]` for `PRIMARY_STEREO` and has no `XR_FB_passthrough`, so `ALPHA_BLEND` in `xrEndFrame` is the only way to show the room there.

## Flow

1. The headset sets the alpha-blend bit of `Hello`'s blend set (protocol 1.8) when its runtime lists `ALPHA_BLEND` and the lobby's Passthrough switch is on ([client.md](client.md#passthrough)).
2. The session offers apps `[OPAQUE, ALPHA_BLEND]`, and names the alpha band in `Settings` field 14 ([session.md](session.md#passthrough)).
3. A frame whose blend mode is `ALPHA_BLEND` is composited by the layer squasher, which writes colour premultiplied by alpha. The encoder writes the alpha into the band and the frame's metadata gets the alpha-blend flag.
4. The headset draws the frame with its alpha and ends it with `ALPHA_BLEND`. Other frames stay opaque.

## Alpha band

Neither H.265 nor AV1 has an alpha channel. Each eye's picture carries an alpha band: the picture's alpha at half resolution, stored in the luma of extra rows below the colour, with neutral chroma. Protocol.md section 5.3 gives the layout. It travels in the same stream, frame and FEC blocks as the colour, so it needs no new stream, decoder or synchronization, and recovery, pacing and foveation apply to it unchanged. Each alpha texel is the mean alpha of the picture block it covers, in the picture's coordinates, so the foveation warp maps colour and alpha alike.

The band adds a quarter of the picture's rows for the whole session once the headset asks for it, also while apps are opaque. An opaque frame's band is constant at alpha 1 and encodes as skipped blocks after the first frame. The protocol also allows quarter resolution, a sixteenth of the rows, which the session does not use: around text on a transparent background it would darken the room over about two eye pixels.

The encoder's rate control shares each eye's bitrate between colour and alpha within the picture. Colour is premultiplied, so pixels that show only the room are black. A frame that shows nothing but the room, such as an overlay with no visible panel, is a black picture with a zero band.

The sharp filter uses one linear texture sample for the mask when both rows lie in the same strip. At a strip boundary the shader blends the four neighbouring texels itself.

## Options compared

| Option | Cost | Problem |
|---|---|---|
| Alpha band in each eye's picture (used) | A quarter more rows at half resolution | The band is encoded for the whole session, also while apps are opaque |
| A third video stream for alpha, as WiVRn sends | A third encoder and decoder; encoded only on alpha-blended frames | A new stream id with its own reassembly, recovery and congestion share. The client pairs alpha frames with eye frames, and a lost alpha frame needs its own recovery. Whether the Frame's V4L2 decoder runs three sessions at once is untested. |
| A lossless low-resolution mask, compressed on the CPU | No codec; exact for rectangular panels | Needs a GPU readback in the session, blocky edges at 1/8 resolution, and the size grows without bound for soft alpha such as an MR app's hand cutouts |
| Chroma key on the colour | Nothing extra | Lossy coding moves the key colour, so edges fringe |

WiVRn, as forked in frame-shell at `bcd9325` (`server/compositor/compositor.cpp`, `foveation.comp`), puts both eyes' alpha at half resolution in the luma of a third stream, encodes it only for frames whose blend mode is `ALPHA_BLEND`, and weights that stream's pixel count by 0.05 when it splits the bitrate (`encoder_settings.cpp`, `passthrough_bitrate_factor`).

## Tests

- `kestrel-proto`: the blend set, the alpha format and the band layout.
- `kestrel-encode`: `writes_the_alpha_band_at_half_resolution`, `writes_the_alpha_band_at_quarter_resolution` and `writes_an_opaque_alpha_band_for_an_opaque_frame` encode a square of alpha 1 and a ramp over alpha 0 and compare the band ffmpeg decodes with each block's mean alpha. `writes_the_alpha_band_of_a_foveated_picture` and `writes_the_alpha_band_of_a_foveated_av1_picture` encode a warped checkerboard whose colour luma equals its alpha, in H.265 and AV1, and compare each band texel with the mean of the decoded colour block it covers.
- On loopback, `layers --alpha-blend` against the session with the headless client and `--passthrough` ([Measurements](#measurements)).

## Measurements

On 2026-11-26 on the RX 9070 XT, `kestrel-session` streamed to the headless client with `--passthrough` on loopback, at 1832x1920 per eye, 10-bit and 90 Hz. The session logged the alpha band, and each encoder's coded size was 1856x2416: the colour's 1920 rows, 16 rows of padding, then the band's 480 rows from row 1936. Every run showed no missing frames.

- `layers --alpha-blend`: the saved alpha was 0 outside the layers and 255 on the cross and on quad A. Inside quad B, which is yellow at half alpha, every alpha texel was 128, and its colour was (187, 188, 1): yellow premultiplied by 0.5 in linear light.
- `layers --overlay --alpha-blend`, the quads alone from an overlay session as WayVR would submit them: the same alpha on the quads, and 0 everywhere else.
- `layers` without `--alpha-blend`: the band held 254 to 255 everywhere.
- `layers --alpha-blend` with a client without `--passthrough`: the session logged no alpha band, and the app stopped with `the runtime offers the blend modes [OPAQUE], without ALPHA_BLEND`.

On a worn Steam Frame the same day, WayVR's panels showed over the room in H.265 and AV1 streams at 2704x2704 per eye, foveated and not ([results/frame-worn-2.md](results/frame-worn-2.md)).

## Not done

- On the Frame the lobby shows the room only while SteamVR's Room View is on ([results/frame-worn-2.md](results/frame-worn-2.md#passthrough-in-the-lobby)).
- The headless client does not report the alpha-blend flag. The session sets it from the same value that makes the encoder write the image's alpha into the band, so a band holding the app's alpha implies the flag.
- The encode and decode time the band adds has not been measured on the RX 9070 XT or the Frame.
