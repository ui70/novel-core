# novel-core

The native Rust library for [novel-sound](https://github.com/ch6vip/novel-sound).
It powers search, chapter retrieval, and audio and video playback through Flutter Rust Bridge.

## Prebuilt libraries

Download the [release](https://github.com/ch6vip/novel-core/releases) matching
your app version and build number. Libraries are available for Android, iOS,
Windows, macOS, and Linux.

## Validate and release

In GitHub Actions, run [Build core](.github/workflows/build-core.yml) with
`validate_release=true` to build and check all nine libraries without publishing.
Regular pull request and `main` checks skip platform builds.

Two `ubuntu-24.04-arm` runners use [iDroid](.github/actions/build-idroid/action.yml)
in parallel. One builds the three unsigned iOS static libraries and checks them
against the SDK and bindings. The other builds the arm64 and x86_64 macOS
dynamic libraries. You can also run [Build iOS core](.github/workflows/build-ios.yml)
separately. GitHub Actions uses no macOS runners. Flutter simulator checks
remain available [locally](docs/ios-core-report.md).

Only a push of a matching `core-v*` tag lets Build core publish the validated
libraries and open a sync PR in novel-sound. [Codemagic](docs/codemagic.md)
remains a manual fallback.

## Build locally

Use the Rust toolchain specified in [release.json](release.json).
From the repository root, run the following command to build for your desktop.

```sh
cargo build --manifest-path rust/Cargo.toml --locked --release
```

The library is written to `rust/target/release/`. This build requires no Flutter SDK.

## Regenerate Flutter Rust Bridge bindings

When the Rust API changes, install Flutter, `cargo-expand`, and the
`flutter_rust_bridge_codegen` version pinned in [release.json](release.json).
Use a local novel-sound checkout with its matching `pubspec.yaml`,
`pubspec.lock`, and `analysis_options.yaml`.

```sh
python scripts/generate_frb.py --app ../novel-sound
```

The script stages the crate and Flutter project settings in a temporary
directory. It replaces only the known FRB 2.13.0 byte encoder with a reference
to the bulk writer in `rust/src/frb_bytes.rs`. An unexpected implementation
stops generation for review. Each successful run prints a fresh `dist/frb-*`
directory. Review `rust/src/frb_generated.rs` and `lib/src/rust/` there together,
then copy the Rust file into Core and the Dart bindings into novel-sound.
The release sync checks the pinned App binding tree and never regenerates it.

## Resources

[iOS integration](docs/ios-core-report.md) · [Codemagic](docs/codemagic.md) · [VPS deployment](deploy/vps/README.md) · [Admin panel](deploy/vps/README.md#内置管理面板) · [GPL v3](LICENSE)
