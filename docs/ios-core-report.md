# iOS 核心构建与 CI 验证报告

[Build core](../.github/workflows/build-core.yml) 的九平台预检和标签发版并行使用两台 `ubuntu-24.04-arm` 运行器。它们共用 [iDroid 构建环境](../.github/actions/build-idroid/action.yml) 和[编译脚本](../scripts/build_idroid.sh)。[Build iOS core](../.github/workflows/build-ios.yml) 编译并静态校验三份 iOS 库，另一台运行器编译 macOS arm64 和 x86_64 两份动态库。Android、Windows 和 Linux 的四份库仍由原有构建矩阵生成。[Codemagic](codemagic.md) 保留为手动备用。

| 操作 | 构建与验证 | 发布行为 |
| --- | --- | --- |
| PR 或推送至 `main` 触发 Build core | 仅 `Rust checks`，跳过 iOS | 不发布 |
| 手动运行 Build iOS core | 仅构建和验证三份 iOS 库 | 不发布 |
| 手动运行 Build core 并勾选 `validate_release` | 构建、验证和组装九份库 | 不发布 |
| 推送与 `release.json` 版本匹配的 `core-v*` 标签 | 构建、验证和组装九份库 | 检查通过后发布 Release 并创建 `novel-sound` 同步 PR |

GitHub Actions 不再申请 macOS 运行器。手动选择标签不会触发发布。九库组装要求 Rust 检查、四个矩阵目标和两组 iDroid 构建全部通过。

> 历史记录保留 2026-12-06 的基线 `aaebcc59eb10610c52ab309787263928891e16ee`。当时使用 GitHub macOS runner 编译和验证。2026-12-16 起，日常 PR 和 `main` 检查跳过九平台构建，模拟器验证改为手动选项。

## 1. 产物形态与文件清单

选择 Rust `staticlib`，按现有 `fqapi_core-{app_version}-{platform}{extension}` 命名原始 `.a`。没有引入 framework、XCFramework、Rust API 或 Cargo 依赖。最低 iOS 版本 15.0、Rust 1.99.1、FRB 2.13.0 和宿主 Flutter 3.50.0 均由 `release.json` 管理；App 版本和 Cargo 包版本不变。

| CI artifact | Rust target | 历史文件名示例 |
| --- | --- | --- |
| `core-ios-arm64` | `aarch64-apple-ios` | `fqapi_core-1.0.207+212-ios-arm64.a` |
| `core-ios-sim-arm64` | `aarch64-apple-ios-sim` | `fqapi_core-1.0.207+212-ios-sim-arm64.a` |
| `core-ios-sim-x86_64` | `x86_64-apple-ios` | `fqapi_core-1.0.207+212-ios-sim-x86_64.a` |

[build-ios.yml](../.github/workflows/build-ios.yml) 检出本次运行的 `github.sha`，按该提交的 `release.json` 核对 Rust 源码树、工具链、App 版本和绑定提交。Linux 宿主准备工具和依赖，iDroid 内设置 `CODE_SIGNING_ALLOWED=NO`，依次编译并校验上表三个目标。真机 ARM64 与模拟器 ARM64 的 Mach-O 平台不同，只有两份模拟器库可以合并。

候选位于 `dist/<平台键>/`，内部 `metadata.json` 绑定源码提交、Rust 树、App 版本、target、库 SHA256、大小、工具链与静态校验证据，并附 `ios-static-validation.log`。手动真加载时再写入成功握手记录及 `ios-validation.log`。Release 仍只上传九个原始成品库，内部元数据和日志不进入 Release。

## 2. 加载与符号契约

公开仓 `lib/services/rust_bootstrap_io.dart` 已为 iOS 调用 `RustLib.init(externalLibrary: ExternalLibrary.process(iKnowHowToUseIt: true))`。`ios/Flutter/Core.xcconfig` 按 SDK 选择 `ios/Frameworks/iphoneos/libfqapi_core.a` 或 `ios/Frameworks/iphonesimulator/libfqapi_core.a`，使用 `-force_load` 静态链接并导出符号，Debug 与 Release 均包含它。

静态库与现有契约改动最小。内嵌动态 framework 需要新 bundle、Embed & Sign 和加载约定，XCFramework 改变原始成品发布形态；裸 dylib 不作为 iOS 产物。

核心通过 unmangled C 符号提供 FRB dispatcher、内容 hash、Dart 通信和内存管理，以及 `fq_desktop_media_open/close/free`。完整清单为 `scripts/build_core.py` 的 `IOS_SYMBOLS`。Darwin `nm` 中的 C 符号有 `_` 前缀，Dart lookup 不带该前缀。

业务 `version()` 通过生成绑定调用 FRB dispatcher，不能用 `dlsym("version")` 替代。当前 FRB hash 为 `-284957787`，初始化检查 runtime/codegen 版本、Rust hash 并初始化 Dart 通信。`version()` 应返回 `fqapi_core 0.1.0`；这是 Cargo 包版本，与文件名的 App 版本不同。

## 3. CI 校验与证据

1. iDroid 内对每个目标执行 `cargo rustc --lib --crate-type staticlib` 和 `verify-ios-static`。静态检查核对架构、Mach-O 平台、部署下限、18 个必需的 FFI 符号，以及 Rust 和 `release.json.app_commit` 固定的 Dart 绑定之间的 FRB 版本与内容哈希。随后将同一份 `.a` 以 App 的 `-force_load` 和导出参数链接到对应 SDK 的最小探针，检查导出符号、部署版本、SDK 版本和系统动态依赖。
2. Linux 宿主运行 [verify_idroid.py](../scripts/verify_idroid.py)，检查归档成员、平台和全部公开符号，将导出列表写入 `exports.txt`。对照基准 [ios-abi.json](../scripts/ios-abi.json) 来自 `core-v1.0.208+224`。新库的 SHA-256 须匹配本次静态校验记录，允许与历史库不同。
3. GitHub 直接上传静态校验通过的三份 `core-ios-*` 归档。macOS 两个目标分别使用 `aarch64-apple-darwin` 和 `x86_64-apple-darwin`，构建脚本核对 Mach-O 动态库类型与 CPU 架构，并用 `otool -L` 列出依赖。
4. 九平台组装从同一次运行下载 `core-*`，核对提交、Rust 树、版本、大小、SHA-256、静态证据与日志哈希。结果见 `assembly-verification`。标签发版会重新核对同批产物。

`ios-build-evidence` 和 `macos-build-evidence` 中的 `toolchain.json` 记录工具和提交信息。`timings.md` 仅统计 iDroid 内各目标的编译与静态校验时间，不含宿主准备、额外比对和上传。

有意升级 Rust、Xcode 或改动导出符号时，请复核 ABI 基准。将独立核验过的三份参考库放入同一目录，在仓库根目录运行 `python3 scripts/verify_idroid.py --describe-release <目录> <版本号>`，版本号含构建号。审查输出与现有清单的差异及原因后再决定是否更新基准。

**静态校验不覆盖 FRB 初始化和实际调用。** 模拟器加载成功也不能证明真机签名、启动、播放或完整 App 验收通过。真机验证状态见 `physical_device_runtime_verified`。

### 本地模拟器验证

在装有 Xcode、对应架构模拟器及固定版本 Flutter 的 Mac 上检出构建时的 Core 提交，按 `release.json` 的 `app_commit` 准备壳仓。将对应的 `core-ios-sim-*` 归档解压至 `dist/<平台键>/`，保留元数据和日志。以 arm64 为例，启动模拟器后运行

```sh
python3 scripts/build_core.py verify-ios --platform ios-sim-arm64 --shell ../novel-sound --device auto
```

Intel Mac 使用 `ios-sim-x86_64`。该命令由临时 Flutter 宿主验证 `ExternalLibrary.process()`、`RustLib.init()` 和 `version()`。GitHub Actions 不执行此步骤。

## 4. 壳侧接入事项（本次未执行）

- 真机成品恢复为 `ios/Frameworks/iphoneos/libfqapi_core.a`，模拟器成品恢复为 `ios/Frameworks/iphonesimulator/libfqapi_core.a`。同时支持两种模拟器架构时，只对两份模拟器库使用 `lipo -create`。
- 保持 `process()` 与匹配的 FRB 绑定，不能用 `DynamicLibrary.open()` 加载 `.a`。保留 `-force_load`、`-Wl,-export_dynamic`、`-framework Security`、`-framework CoreFoundation`、`-liconv`、`-lz`，避免 Release stripping 移除入口。当前 FRB 无前缀模式要求进程中只有一个包使用这组符号。
- `.a` 只作为链接输入，不放入 Copy Bundle Resources 或 Embed Frameworks，代码最终随主二进制签名。
- 2026-12-06 的报告记录了当时公开仓的取包和平台配置限制。当前同步脚本会更新 `scripts/prepare_ios_core.sh` 的 iOS 校验值，完整 App 构建和运行仍需在壳仓单独验证。

## 5. 导入结论与未覆盖项

**iOS 不支持运行时「导入核心库」。** `.a` 必须在构建时链接，不能在启动后替换主二进制中的实现。更新核心需重新链接、签名并分发整个 App；随 App 签名的 framework 也不等于可导入任意下载的核心。

未覆盖：真机宿主运行、公开仓完整 iOS App、真机签名/分发、媒体播放和其他业务验收。

提交前排除 `dist/`、临时宿主、下载目录和 Python 缓存。2026-12-16 的静态校验调整新增 `scripts/test_build_core.py`，覆盖 Mach-O 版本与平台解析、系统依赖白名单、FRB 绑定一致性、SDK 链接命令、证据防篡改、手动运行门控和九平台／发布链路契约。
