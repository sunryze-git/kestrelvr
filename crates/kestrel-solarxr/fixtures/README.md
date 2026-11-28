# Fixtures

Each `.bin` is a SolarXR `MessageBundle` built by `flatc` from the `.json` next to it, so the decoder's tests check its field ids against SolarXR's own schema rather than against this crate's writer.

`v21/` uses SolarXR-Protocol `00c38a6`, the commit SlimeVR-Server v21.1.0 builds with. To rebuild it, from a checkout of that commit:

```sh
nix shell nixpkgs#flatbuffers -c flatc -b --root-type solarxr_protocol.MessageBundle \
  -o <this crate>/fixtures/v21 schema/all.fbs <this crate>/fixtures/v21/*.json
```

The fixtures were built with flatc 25.12.19.
