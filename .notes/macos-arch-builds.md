# Separate macOS builds for Apple Silicon and Intel

## What

- **Two native apps:** `macapp/build.sh` builds separate Apple Silicon (`arm64`) and Intel
  (`x86_64`) bundles instead of one universal binary:
  - Apple Silicon: `build/arm64/SmartConnect.app`
  - Intel: `build/x86_64/SmartConnect.app`
- **Build options:** with no architecture flag the script builds both; `--arch arm64` or
  `--arch x86_64` builds one; `--run` / `--install` default to this Mac's architecture; `--dmg`
  packages each built architecture as `dist/SmartConnect-<version>-<arch>.dmg` with the usual
  `Applications` symlink.
- **Per-architecture contents:** the menu-bar app, Swift helper, Share extension and
  `smartconnectd` are compiled for the selected architecture only. The optional
  `smartconnect-webcam` is included when GStreamer development libraries are available for that
  architecture.
- **Architecture-aware updater:** `UpdateChecker.updateArchitecture` is decided at compile time
  (`#if arch(arm64)` / `x86_64`). Release downloads prefer
  `SmartConnect-<tag>-<architecture>.dmg`, then a `-universal` image, then a generic non-arch
  `.dmg`; an image for the other architecture is never chosen.
- **Rust target bootstrap:** `build.sh` checks `rustup target list --installed` and runs
  `rustup target add` for missing targets for the selected architectures when `rustup` is present.
- **Docs:** README install/build/requirements and `docs/development.md` describe the separate
  builds and release workflow.

## How

- `build_arch` in `macapp/build.sh` maps `arm64` to `aarch64-apple-darwin` +
  `arm64-apple-macosx13.0` and `x86_64` to `x86_64-apple-darwin` + `x86_64-apple-macosx13.0`.
  It builds `smartconnectd`, compiles the three Swift targets with `swiftc -target ...`, assembles
  the app, copies the matching resources and `Info.plist`, and ad-hoc signs the nested binaries,
  Share extension and outer bundle.
- Cross-architecture Swift link steps add `-Xlinker -w` to silence ld's harmless warning when the
  Command Line Tools' optional `libswiftCompatibilityPacks.a` lacks a slice for the foreign
  architecture; compiler diagnostics and linker errors stay visible.
- `--dmg` stages a temporary folder containing `SmartConnect.app` and an `Applications` symlink,
  then builds a compressed UDZO image with `hdiutil` and prints its SHA-256.
- Release uploads put the `arm64` DMG first so older 2.0.0 Apple Silicon clients (which picked the
  first `.dmg`) still choose the right image; 2.1.0+ clients choose by architecture.

## Why

- Separate builds give each Mac a native binary and a smaller, clear download
  (`-arm64.dmg` or `-x86_64.dmg`) instead of one fat bundle.
- The updater must not hand an Intel Mac an Apple Silicon image (or vice versa), so the asset
  picker matches the compiled architecture and ignores foreign-architecture images.
- Cross-compiling GStreamer-dependent webcam code can fail when Homebrew only has libraries for
  the host architecture. Building per architecture lets a missing webcam helper stay isolated to
  that build instead of breaking the whole app; a webcam-enabled Intel build needs Intel GStreamer
  development libraries.
- Keeping a generic/universal fallback lets the updater still handle older release assets without
  breaking future packaging.

## Verified

- `./macapp/build.sh --arch all --dmg` completes warning-free on Apple Silicon and produces two
  bundles and two disk images.
- `lipo -info` confirms each bundle's executables are thin for their intended architecture
  (`arm64` in `build/arm64`, `x86_64` in `build/x86_64`); `codesign --verify --deep --strict`
  passes on both; the x86_64 daemon and helper were smoke-tested through Rosetta.
- DMG mounts contain `SmartConnect.app` and the `Applications` symlink.
- Not tested on physical Intel hardware in this environment; the x86_64 build is validated by
  compilation, binary inspection, DMG checks and Rosetta smoke tests.
