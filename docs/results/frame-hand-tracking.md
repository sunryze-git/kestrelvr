# Controller hand tracking on the Steam Frame, 2026-12-09

One run on a Steam Frame with SteamVR/OpenXR 2.19.5, worn, with the `finger-tracking-spike` build of `kestrel-client --openxr` streaming from the PC. The build enabled `XR_EXT_hand_tracking` and `XR_EXT_hand_tracking_data_source`, created a tracker per hand asking for both data sources, and located the 26 joints in each controller's grip space every frame. Once a second it logged per hand the averaged wrist pose and, per finger, the flexion summed over the knuckles and the spread at the base knuckle. The session was focused from 2 s after start for the 2.5 minutes of the run. The steps asked of the tester were: hold the controllers normally, open the hands, make fists, spread the fingers and press them together, curl one finger at a time, move the thumbs over the buttons and set the controllers down. The log does not record when each step happened.

## Support

SteamVR lists both extensions and reports `supportsHandTracking` true. Both trackers were created with the data source info chained. Every locate for both hands returned `isActive` true with data source `CONTROLLER`, and every joint had all four location flags (`0xf`). No sample came from `UNOBSTRUCTED`.

The hands never became inactive, including while the controllers were set down. For 12 s near the end of the run every value of both hands stayed fixed to 0.1°, which is probably when the controllers lay on a surface. The runtime keeps reporting a hand at a controller that is not held.

Before the session was focused, in the first 2 s, the wrist position in grip space came back as about 3.8e26 mm on two axes while the flags still claimed a valid, tracked pose. Joint data before focus cannot be trusted.

## Wrist offset

The wrist sits at a fixed position in grip space. Over the whole run it never moved from:

| Hand | Position (mm) | Orientation (x, y, z, w) |
|---|---|---|
| Left | -30.9, 43.9, 63.1 | -0.1918, 0.0898, 0.6448, 0.7344 |
| Right | 30.9, 43.9, 63.1 | -0.1919, -0.0898, -0.6448, 0.7344 |

The two hands mirror each other across the grip's X axis. The orientation shifted by about 1.2° about the grip's Y axis in some intervals, which line up with changes of the thumb, so the skeleton's wrist also turns slightly with the thumb.

## Finger flexion

Flexion is the bend summed over the finger's knuckles (two for the thumb, three for the others). The extremes over the run, both hands:

| Finger | Smallest | Largest |
|---|---|---|
| Thumb | -1° | 118° |
| Index | 7° | 277° |
| Middle | 22° | 284° |
| Ring | 42° | 278° |
| Little | 30° | 251° |

With the hand relaxed on the controller, the values settled at about thumb 9°, index 25°, middle 43°, ring 52° and little 50° (right hand). The index went down to 8° when lifted off the trigger. Fists reached the largest values above.

The fingers move continuously, with many intermediate values between relaxed and closed, and each finger moved on its own. Several values held at the same number for many seconds at a time: index 164° to 166°, middle 174° to 175°, and the thumb at 74.6° and 98.3°. The thumb mostly jumped between a few such values, which suggests SteamVR poses it from touch states (thumbstick, face buttons) more than from a continuous sensor.

## Finger spread

Spread at the base knuckle stayed within a few degrees for each finger. Larger changes appeared only together with large flexion: the right middle finger went from about -2° to -11° and the thumb from about 1° to 12° in fists. With the same flexion, the spread came back to the same value. Spread therefore looks like a consequence of SteamVR's curl-driven skeleton rather than a measured value, and five curls per hand carry all the information the runtime gives.

## In VRChat

On 2026-12-10, the `finger-tracking` branch streamed VRChat to a worn Frame with finger tracking on. VRChat ran through xrizer `a6c27cc` with a patch that reports controller joints as `Partial`. The client sent the 26 joints in grip space as SteamVR located them. With finger tracking off, VRChat's hand lined up with the controller and the real hand. With it on and the joints passed through unchanged, the palm tilted up and to the side of that hand.

The session then applied two fixed corrections, chosen while worn by switching between them and toggling finger tracking:

| Correction | Hand with finger tracking on |
|---|---|
| None | Tilted |
| Wrist joint turned 24.8 degrees about its own y | Shifted from the hand without finger tracking |
| The wrist turn, and every joint moved from the Frame's grip to the Touch's | Matched the hand without finger tracking |

The grips are the `openxr_grip` components of SteamVR's `frame_controller` and `oculus_quest2_controller` render models: 2.8091 degrees about x at (±3.117, -4.277, 99.501) mm for the Frame, 20.6 degrees at (∓7.0, -1.829, 101.948) mm for the Touch. Moving from one to the other turns a joint 17.8 degrees about x and moves it about 10 mm. The wrist turn of 24.8 degrees came from comparing the joints with xrizer's own hand. SteamVR's palm heads about 24 degrees from its wrist about the wrist's y in the logged samples, both hands.
