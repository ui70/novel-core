# novel-core

什锦铺（`ch6vip/novel-sound`）的私有 Rust 核心源码与预编译产物仓库。Flutter 壳仍留在公开仓；本仓负责核心的独立编译和私有 Release。M2 只建立这条产物链路，不切换 App 的正式发布流程，也不删除公开仓源码。

## 源码与历史

- `rust/`：原 Rust 工程、FRB 绑定、测试和测试数据，路径与内容保持不变。
- `native/crypto_core/`、`native/third_party/tiny_aes/`：桌面核心需要的 C 实现及原有许可文件。
- `assets/config/config.json`：既有 Rust 配置回归测试使用的 App 配置。
- `.cargo/config.toml`：Android 16 KiB ELF 对齐参数；请从仓库根目录调用 Cargo。
- `release.json`：产物对应的 App 版本、公开源码基线及固定工具链，是本仓发布元数据的唯一来源。

初次导入来自公开仓 `11f463a99b486b339192e5cdc8b9ff55d6ab5850`，对应 App **`1.0.207+212`**。使用 `git filter-repo` 迁入历史，不是复制最终快照。保留原作者、提交者、时间、提交说明和父提交拓扑；路径过滤改变了提交 SHA，映射见 [`docs/migration-commit-map.txt`](docs/migration-commit-map.txt)。过滤后不含核心输入的祖先提交保留为空提交，避免丢失历史拓扑。

按 `rust/` 路径统计，导入前后均为 **155 次提交、16 个作者身份**；全部祖先均为 **1675 次提交**。详细核对和验证边界见 [`docs/m2-migration-report.md`](docs/m2-migration-report.md)。原始 `LICENSE` 与第三方许可文件一并保留，搬仓不改变既有贡献的许可或署名。

## 本地构建

安装 `release.json` 固定的 Rust 工具链；Android 另需指定版本的 NDK。桌面构建从根目录执行：

```sh
cargo build --manifest-path rust/Cargo.toml --locked --release
cargo test --manifest-path rust/Cargo.toml --locked
```

本仓沿用已提交的 FRB `2.13.0` 绑定，不在发布时重新生成绑定，不需要拉取 Flutter 壳仓库。Cargo 包版本仍是原来的 `0.1.0`，不是 App 版本，也没有因为搬仓而升版。

Rust 检查沿用公开仓的边界：全部已跟踪手写 `.rs` 参与 rustfmt 检查，生成的 `frb_generated*.rs` 不重新格式化；随后运行 Clippy（警告视为错误）和完整既有测试。`.gitattributes` 保持 Rust 文件以 LF 检出，避免 Windows 的自动换行转换产生格式误报。

## 自动编译与私有 Release

GitHub Actions 的 **Build core** 工作流负责构建。推送 `main` 自动编译和验证；也可手动运行工作流。发布使用当前 App 完整版本对应的 tag，例如：

```sh
git tag core-v1.0.207+212
git push origin core-v1.0.207+212
```

tag 中的版本必须与 `release.json` 的 `app_version` 完全一致。不为迁移改变公开仓版本，不复用旧 tag 覆盖另一份核心。工作流只有在 Rust 检查及全部平台编译成功后才向本私仓 Release 上传产物；不会向公开仓发包，也不修改公开仓 Release 或正式构建流程。

每次 Release 含六个带版本号的原始共享库：

| 平台 | Rust target | 产物后缀 |
| --- | --- | --- |
| Android ARM64 | `aarch64-linux-android` | `android-arm64.so` |
| Android ARMv7 | `armv7-linux-androideabi` | `android-armv7.so` |
| Windows x64 | `x86_64-pc-windows-msvc` | `windows-x64.dll` |
| Linux x86_64 | `x86_64-unknown-linux-gnu` | `linux-x86_64.so` |
| macOS Apple Silicon | `aarch64-apple-darwin` | `macos-arm64.dylib` |
| macOS Intel | `x86_64-apple-darwin` | `macos-x86_64.dylib` |

文件名形如 `fqapi_core-1.0.207+212-android-arm64.so`。下载后，组装方按目标平台放置并恢复原加载名：Android/Linux 为 `libfqapi_core.so`，Windows 为 `fqapi_core.dll`，macOS 为 `libfqapi_core.dylib`。本阶段不实施公开仓的组装改造。

Release 同时包含 `SHA256SUMS` 和 `manifest.json`。manifest 记录 App 版本/源码提交、私仓构建提交、工具链、target 和产物 SHA256；它们共同确定一份产物对应哪一版 App，不能只凭 Cargo 的包版本判断。

```sh
gh release download 'core-v1.0.207+212' --repo ch6vip/novel-core --dir downloaded-core
cd downloaded-core
sha256sum --check SHA256SUMS
```

此仓和 Release 均为 private，下载需要有权限的 GitHub 身份。不要把访问令牌提交到 App 或公开仓。M3 的公开仓取包方案、正式发布切换和 M4 的真机验收均需后续单独确认。
