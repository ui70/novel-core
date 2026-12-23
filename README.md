# novel-core

The native Rust library for [novel-sound](https://github.com/ch6vip/novel-sound).
It powers search, chapter retrieval, and audio and video playback through Flutter Rust Bridge.

## Prebuilt libraries

Download the [release](https://github.com/ch6vip/novel-core/releases) matching
your app version and build number. Libraries are available for Android, iOS,
Windows, macOS, and Linux.

## Build locally

Use the Rust toolchain specified in [release.json](release.json).
From the repository root, run the following command to build for your desktop.

```sh
cargo build --manifest-path rust/Cargo.toml --locked --release
```

The library is written to `rust/target/release/`. This build requires no Flutter SDK.

## Resources

[iOS integration](docs/ios-core-report.md) · [Codemagic](docs/codemagic.md) · [VPS deployment](deploy/vps/README.md) · [GPL v3](LICENSE)
