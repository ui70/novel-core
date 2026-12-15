# novel-core

什锦铺（`ch6vip/novel-sound`）的内部 Rust 核心源码与预编译产物仓库。仓库默认私有，发布窗口可由维护者显式临时公开；Flutter 壳仍留在公开仓，本仓负责核心的独立编译和 Release。M2 只建立这条产物链路，不切换 App 的正式发布流程，也不删除公开仓源码。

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

## 自动编译与 Release

GitHub Actions 的 **Build core** 工作流负责构建。PR 和推送 `main` 只在 `rust/`、`native/`、`release.json`、`scripts/` 及其他核心构建输入变化时运行 `Rust checks`；同一 PR 的新提交会取消旧运行。默认手动运行也只执行检查。九平台编译、iOS 静态验证和 Release 组装只在 `core-v*` tag 或显式手动预检时运行；PR 不构建平台产物、不发布。发布使用当前 App 完整版本对应的 tag，例如：

Codemagic 提供仅手动触发的免费 M2 备选路径，同样覆盖九平台构建、iOS 静态校验、Release
和 `novel-sound` 同步 PR；它不会自动监听 PR/push/tag，也不会替代或删除本节的 GitHub
Actions 工作流。连接仓库、配置 secret 变量组、成本约束和精确 tag 的 REST 启动步骤见
[`docs/codemagic.md`](docs/codemagic.md)。

```sh
git tag core-v1.0.207+212
git push origin core-v1.0.207+212
```

tag 中的版本必须与 `release.json` 的 `app_version` 完全一致。不为迁移改变公开仓版本，不复用旧 tag 覆盖另一份核心。工作流只有在 Rust 检查及全部平台编译成功后才向本仓 Release 上传产物；不会向公开仓发包，也不修改公开仓 Release 或正式构建流程。

需要在不创建 tag 的情况下跑完整发版级校验时，可显式选择分支预检：

```sh
gh workflow run build-core.yml --ref <branch> -f validate_release=true
```

该预检会构建九库、执行三个 iOS 产物的静态 SDK／链接校验并检查组装，但 `release` job 仍只接受精确的版本 tag，因此不会发布。`build` 依赖 `Rust checks`，检查失败时不会启动九个 macOS/Linux/Windows 构建任务。桥接层或 FRB 绑定变化需要额外跑一次模拟器真加载握手时，显式启用手动选项：

```sh
gh workflow run build-core.yml --ref <branch> \
  -f validate_release=true -f verify_ios_runtime=true
```

`verify_ios_runtime` 默认为 `false`，只在 `workflow_dispatch` 生效；tag 发版始终走静态路径。启用后两个模拟器 job 会额外安装固定的 Flutter 宿主并执行 `process()`、`RustLib.init()` 和 `version()`，组装阶段也会强制要求两份模拟器运行记录，缺记录同样失败。

### 自动同步到 novel-sound

核心仓规范 slug 为 `ch6vip/novel-core`（ID `1476369233`），迁移前的 `ui70/novel-core` 作为同一仓库别名接受。发布和同步前均核对 workflow 的 `GITHUB_REPOSITORY`、允许的 slug 和 GitHub API 返回的固定仓库 ID。仓库为公开或私有状态时都可以发布和同步；可见性不是发布门槛，版本、绑定树、九库清单、大小、SHA-256、iOS 静态证据（手动真加载时还包括握手记录）及目标公开仓版本检查均保持不变。任何尚未合入修复的已推送 tag 不得覆盖已发布 Release；当前 `core-v1.0.207+216` 是修复前失败预演且没有对应 Release，应仅在维护者将仓库转为公开后按修复后的 `main` 重建。

同一 **Build core** 工作流在核心 Release 成功后运行 tag-only 的 `sync-novel-sound` job。它直接依赖 `release`，不使用 `release` 事件触发，因为用默认 `GITHUB_TOKEN` 创建的 Release 不会递归触发另一条工作流。

同步凭据只从 novel-core repository secret `NOVEL_SOUND_SYNC_TOKEN` 读取，并且只放进最终同步步骤的 `GH_TOKEN`。该 fine-grained PAT 仅授权 `ch6vip/novel-sound` 的 `Contents: Read and write`、`Pull requests: Read and write` 与 `Metadata: Read`。下载核心 Release 使用当前工作流的只读默认令牌；仓库公开期间源码与工作流可见，但任何 token 都不写入仓库，novel-sound 也不会收到 novel-core 的默认令牌或同步 PAT。首次启用前由维护者在 novel-core 配置此 secret。重跑失败 job 可以安全续跑，不会因上次已创建分支或 PR 而重复开 PR。

同步 job 的行为：

1. 只接受已发布、非草稿的 `core-v*` Release，下载前核对资产白名单与元数据，下载后逐件核对 GitHub Release 大小与 SHA-256。
2. 核对本 tag 的 `release.json`、九库文件名、公开 `master` 当前版本与公开 `v*` tag 单调性；旧 Release 不会覆盖较新的公开版本。公开 `lib/src/rust` 目录树和 FRB 版本必须与 `release.json.app_commit` 一致，否则在开 PR 前停止，不携带绑定源码越过这个门。
3. 只更新九份 `prebuilt/core/` 成品及三个生成式版本载体：`pubspec.yaml`、`lib/services/app_build_info.dart` 和公开仓已有 `scripts/prepare_ios_core.sh` 里的版本/SHA-256 pin。公开仓没有校验清单或 sidecar；该 pin 区块是现有 iOS CI 的版本/哈希门，必须随新成品更新。`rust/`、`native/`、FRB Dart 绑定和工作流不在同步 allow-list 中。
4. 使用稳定分支 `automation/core-sync-<semver>-build-<build>`。若公开 `master` 已字节级一致，或同一版本已有任意状态 PR，则零改动退出；若另一版本的同步 PR 仍开着，则报错等待维护者处理，不叠加第二张 PR。目标同版本但成品字节不同会被拒绝，避免覆盖已发布版本。
5. PR 标题包含完整核心版本；正文包含 tag、核心提交、FRB 版本、公开绑定基线、九库大小/SHA-256 与变更说明。将可公开的说明写入 `docs/releases/<version>.md`；缺省只列版本和成品变更，不转发核心仓提交标题或 Release 正文。`release.json` 设置 `"prerelease": true` 时发布测试版并注明请勿合并；正式发布时移除该字段。
6. 只创建待审 PR，不覆盖已存在的分支，不启用自动合并。PR 会触发公开仓现有 Android、iOS、Linux、macOS、Windows 和 Dart CI；保留文件名版本、FRB content hash 与各平台加载/打包检查，正式版等待维护者确认全绿后合并。

本地定向验证：

```sh
python scripts/test_sync_core_release.py
python scripts/test_build_core.py
python scripts/test_codemagic.py
```

测试覆盖 Release 资产白名单与哈希、九库替换、旧版本清理、公开版本回退防护、同版本字节漂移、分支/既有 PR 去重、allow-list 变更范围、仓库身份/别名/可见性、token 隔离，以及 iOS Mach-O／SDK 链接静态校验、手动运行记录和 workflow 门控。

Release 仅发布带版本号的原始成品库。现有六个共享库保持不变；新增三个 iOS 静态库，默认发版通过精确产物的 Mach-O、符号、最低系统版本、FRB 绑定以及 SDK 静态链接校验，模拟器真加载只在手动触发时启用：

| 平台 | Rust target | 产物后缀 |
| --- | --- | --- |
| Android ARM64 | `aarch64-linux-android` | `android-arm64.so` |
| Android ARMv7 | `armv7-linux-androideabi` | `android-armv7.so` |
| Windows x64 | `x86_64-pc-windows-msvc` | `windows-x64.dll` |
| Linux x86_64 | `x86_64-unknown-linux-gnu` | `linux-x86_64.so` |
| macOS Apple Silicon | `aarch64-apple-darwin` | `macos-arm64.dylib` |
| macOS Intel | `x86_64-apple-darwin` | `macos-x86_64.dylib` |
| iOS ARM64 真机 | `aarch64-apple-ios` | `ios-arm64.a` |
| iOS Apple Silicon 模拟器 | `aarch64-apple-ios-sim` | `ios-sim-arm64.a` |
| iOS Intel 模拟器 | `x86_64-apple-ios` | `ios-sim-x86_64.a` |

文件名形如 `fqapi_core-1.0.207+212-android-arm64.so`。下载后，组装方按目标平台放置并恢复原加载名：Android/Linux 为 `libfqapi_core.so`，Windows 为 `fqapi_core.dll`，macOS 为 `libfqapi_core.dylib`。本阶段不实施公开仓的组装改造。

iOS 对应文件名如 `fqapi_core-1.0.207+212-ios-arm64.a`，链接输入名为 `libfqapi_core.a`，最低系统版本由 `release.json.ios_deployment_target` 统一设置为 iOS 15.0。三个 target 分开构建和发布，真机 ARM64 与模拟器 ARM64 不能混用；需要同时支持两种模拟器架构时，由组装方只合并两份模拟器库。静态库只参与 App 链接，不复制进 App 的运行时资源或 Embed Frameworks。

三个 iOS 构建 job 都先读取公开仓 `release.json.app_commit` 固定的三份 FRB Dart 绑定，再运行 `verify-ios-static`。静态校验核对 archive 的唯一架构、每个 Mach-O 成员的平台和最低系统版本不高于 iOS 15.0、18 个必需 FFI 符号、Rust 与壳侧 FRB codegen 版本／content hash 一致性，并实际把精确 `.a` 以 `-force_load` 与 `-export_dynamic` 链接进对应 `iphoneos`／`iphonesimulator` SDK 的最小可执行探针，确认目标平台、最低版本、SDK 版本、导出符号和动态依赖只来自 `/usr/lib/` 与 `/System/Library/Frameworks/`。证据写入 `metadata.json`，摘要写入 `ios-static-validation.log` 并绑定 SHA-256，随 `.a` 一起上传。默认静态路径中五个 macOS job 都使用 `macos-15`：`macos-x86_64` 与 `ios-sim-x86_64` 在 Apple Silicon 上按显式 Rust target 交叉编译和静态链接；只有手动 `verify_ios_runtime=true` 时，x86 模拟器 job 才切到 `macos-15-intel` 真加载。

**默认 tag 发版不启动模拟器，也不运行 Flutter 宿主。** 手动设置 `verify_ios_runtime=true` 时，两个模拟器 job 才安装固定 Flutter、通过 `simctl` 启动匹配架构的模拟器，并在临时宿主中实际执行 `process()`、FRB 初始化和 `version()`。成功记录与 `ios-validation.log` 写入元数据；组装阶段用 `--require-ios-runtime` 强制要求两份记录分别匹配精确 `.a` 的 SHA256、FRB hash、版本和架构。真机库仍不做真机运行验证。

`assemble` 和 `publish` 始终要求三个 iOS 库具有同一 `core_commit`、`rust_tree`、App 版本和部署下限，且各自的静态链接／绑定证据和日志哈希有效；缺证据、错哈希、依赖越界或源码不一致都会停止整批发布，不会只发原六库。每次手动预检和 tag 运行都下载本次运行的九个 artifact 实际组装，并上传 `assembly-verification`，其中记录静态证据与 `physical_device_runtime_verified: false`。tag 发布重新读取同批元数据并复核文件哈希；PR 与普通 `main` 运行不构建平台库，不触发组装或发布。

在有 Xcode、iOS SDK 的 Mac 上，先安装固定工具链，再构建和做静态验证；`--shell` 只读取公开仓已有的 FRB Dart 绑定。需要手动真加载时另备固定 Flutter，最小宿主位于临时目录，不修改公开仓：

```sh
python3 scripts/build_core.py setup --platform ios-arm64
python3 scripts/build_core.py build --platform ios-arm64
python3 scripts/build_core.py verify-ios-static --platform ios-arm64 \
  --shell /path/to/novel-sound
flutter devices --machine
python3 scripts/build_core.py verify-ios --platform ios-arm64 \
  --shell /path/to/novel-sound --device IPHONE_UDID --team APPLE_TEAM_ID

python3 scripts/build_core.py setup --platform ios-sim-arm64
python3 scripts/build_core.py build --platform ios-sim-arm64
python3 scripts/build_core.py verify-ios-static --platform ios-sim-arm64 \
  --shell /path/to/novel-sound
python3 scripts/build_core.py verify-ios --platform ios-sim-arm64 \
  --shell /path/to/novel-sound --device ARM64_SIMULATOR_UDID

python3 scripts/build_core.py setup --platform ios-sim-x86_64
python3 scripts/build_core.py build --platform ios-sim-x86_64
python3 scripts/build_core.py verify-ios-static --platform ios-sim-x86_64 \
  --shell /path/to/novel-sound
python3 scripts/build_core.py verify-ios --platform ios-sim-x86_64 \
  --shell /path/to/novel-sound --device X64_SIMULATOR_UDID
```

`verify-ios-static` 是默认门禁，不依赖 Flutter，可在 `macos-15` 上交叉验证 Intel 目标；`verify-ios` 是保留的手动真加载选项，执行前必须已有通过静态校验的候选，适合桥接层或绑定变更时使用。模拟器可传 `--device auto`，自动启动该 Mac 上已有的可用 iPhone 模拟器；ARM64 和 Intel 模拟器分别使用对应架构的 Mac。Flutter 版本由 `release.json.ios_smoke_flutter_version` 固定，`--shell` 指向与核心兼容的现有绑定。手动真机验证另需已配对并开启开发者模式的 iPhone、可签名的 Apple 开发团队；使用 Release 模式运行宿主。静态与运行成功记录写入该候选目录的 `metadata.json`，日志分别保留为 `ios-static-validation.log` 与 `ios-validation.log`。进入重验流程前会清除旧的成功记录。

产物形态、加载符号契约、公开仓接入事项及本次验证边界见 [`docs/ios-core-report.md`](docs/ios-core-report.md)。iOS 不支持运行时「导入核心库」；更换静态核心必须重新构建并签名整个 App。

各平台构建时生成的 `metadata.json` 仅用于工作流内部核对源码提交、版本、target、字节数和 SHA256；iOS 还核对精确产物的静态 SDK／链接证据，手动真加载时再核对宿主握手记录。该元数据及验证日志不作为 Release 附件发布。

```sh
gh release download 'core-v1.0.207+213' --repo ch6vip/novel-core --dir downloaded-core
```

核心仓公开期间，其源码和已发布 Release 可匿名读取；恢复私有后，下载需要有权限的 GitHub 身份。不要把访问令牌提交到 App、本仓或公开壳仓库。公开仓的正式发布切换、分支保护策略和 M4 的真机验收仍需单独确认。
