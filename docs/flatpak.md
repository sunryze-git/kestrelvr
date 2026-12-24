# Experimental Flatpaks

Install the Dashboard bundle on the x86-64 PC and the Client bundle on the ARM64 Steam Frame. Open each file in a graphical Flatpak installer or use the matching command on each device.

```sh
flatpak install --user ./io.github.sunryze_git.KestrelVR.Dashboard.flatpak
flatpak install --user ./io.github.sunryze_git.KestrelVR.Client.flatpak
```

Open **KestrelVR Dashboard** on the PC. It starts the bundled server unless a server already owns the session bus name. Choose **Make Default** to let OpenXR games use KestrelVR. To pair, open **KestrelVR Client** on the Frame with SteamVR running and choose the PC. Enter the code it shows in the dashboard.

The CLI is in the PC bundle. For example, run `flatpak run --command=kestrel io.github.sunryze_git.KestrelVR.Dashboard status`. Restore the previous runtime before uninstalling with `flatpak run --command=kestrel io.github.sunryze_git.KestrelVR.Dashboard runtime restore`.

## Building

On an x86-64 Linux PC with Flatpak and Nix, run these commands from the repository root. The bundles go in `build/flatpak/`. The scripts use the system Flatpak CLI and the repository's development shell.

```sh
nix develop --command scripts/flatpak/build.sh server
nix develop --command scripts/flatpak/build.sh client
```

Run `scripts/flatpak/smoke.sh` with OSTree and GNOME Platform 51 installed to check desktop startup, server reuse, runtime switching, finding a desktop entry and the command that starts an app on the host, on a private bus. The test substitutes a stand-in session program and a stand-in `flatpak-spawn` so it needs no GPU or headset.

## Sandbox access and limits

Both apps use the network and PipeWire. Each keeps its pairing information in its own Flatpak configuration directory. Native installations keep separate settings and keys.

The PC app uses GNOME 51, GPU access and the KestrelVR session bus name. It copies the runtime libraries and manifest to its own data directory so host games can load them. **Make Default** writes to the host's OpenXR configuration. The app does not change the firewall or grant access to uinput.

The runtime and session communicate through `$XDG_RUNTIME_DIR/wivrn/comp_ipc`. Steam's pressure-vessel shares only `monado_comp_ipc` and `wivrn/comp_ipc` with games, and a Flatpak can create a socket for the host only inside a directory, so this is the path that needs no launch options. WiVRn's server uses the same path and cannot run at the same time. A game inside another sandbox needs access to that socket and to the runtime files.

The PC app finds and starts VR apps on the host ([server.md](server.md#apps)). It can talk to `org.freedesktop.Flatpak`, whose `flatpak-spawn --host` runs a program outside the sandbox as the user, so the sandbox does not confine the PC app. It reads the host's `/usr`, `~/.local/share/applications` and the Steam directories in `~/.local/share/Steam`, `~/.steam` and the Steam Flatpak. WiVRn's Flatpak has the same access.

The app can reach SlimeVR's sockets in `$XDG_RUNTIME_DIR` and in the SlimeVR Flatpak's runtime directory. Flatpak shares the socket files that exist when an app starts. Start a SlimeVR server from outside Flatpak before KestrelVR, and restart KestrelVR after restarting that server.

The Frame app uses Freedesktop 25.08 and includes the OpenXR loader from the pinned Steam Linux Runtime SDK. It requests device access for V4L2 decoding, `/dev/shm` for SteamVR's shared memory, and read-only access to `/opt/steamvr` and the SteamVR and OpenXR configuration. With those permissions the client opened its lobby on a Frame. It streamed 8-bit only, because the Vulkan driver in Freedesktop 25.08 cannot sample 10-bit pictures there. The [native Frame archive](frame.md) remains available.
