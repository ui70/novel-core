# iOS 核心构建与 CI 验证报告

日期：2026-12-06。核心基线 `aaebcc59eb10610c52ab309787263928891e16ee`。本轮在私有 novel-core 分支接通 Apple 构建和模拟器验证，通过 PR 跟进 CI，停在合并和 Release 发布之前。公开 novel-sound 仅由 CI 读取 `release.json.app_commit` 的三份 FRB Dart 绑定，没有修改公开仓。

本机为 Windows，真实 Apple 编译、静态 SDK 链接以及手动真加载均交给 GitHub macOS runner。验收以 PR 当前提交的完整 CI、可下载产物和验证日志为准；本机单元测试只覆盖解析、门控与证据校验逻辑。

> 2026-12-16 成本调整：日常 PR 与 `push main` 只运行 `Rust checks`；九平台构建、iOS 静态校验和组装只在 `core-v*` tag 或 `workflow_dispatch` 的 `validate_release=true` 显式预检执行。默认发版不再启动模拟器或安装 Flutter，改为精确 archive 的 Mach-O／SDK 链接静态校验；模拟器真加载保留为 `validate_release=true` 加 `verify_ios_runtime=true` 的手动选项，桥接层或绑定变化时使用。九平台产物及发布链路不变。

## 1. 产物形态与文件清单

选择 Rust `staticlib`，按现有 `fqapi_core-{app_version}-{platform}{extension}` 命名原始 `.a`。没有引入 framework、XCFramework、Rust API 或 Cargo 依赖。最低 iOS 版本 15.0、Rust 1.99.1、FRB 2.13.0 和宿主 Flutter 3.50.0 均由 `release.json` 管理；App 版本和 Cargo 包版本不变。

| CI artifact | Rust target | 当前版本文件名 |
| --- | --- | --- |
| `core-ios-arm64` | `aarch64-apple-ios` | `fqapi_core-1.0.207+212-ios-arm64.a` |
| `core-ios-sim-arm64` | `aarch64-apple-ios-sim` | `fqapi_core-1.0.207+212-ios-sim-arm64.a` |
| `core-ios-sim-x86_64` | `x86_64-apple-ios` | `fqapi_core-1.0.207+212-ios-sim-x86_64.a` |

三个 target 复用现有 iOS 条件编译和 C 实现。默认成本是三次编译加三次静态 SDK／链接校验；仅手动选择真加载时才增加两个 Flutter 模拟器宿主。默认五个 macOS job 均使用 `macos-15`（Apple Silicon）：`macos-x86_64` 与 `ios-sim-x86_64` 通过显式 Cargo target 和 Xcode `--target` 交叉编译、链接；手动 x86 模拟器真加载使用 `macos-15-intel`。真机和模拟器 ARM64 的 Mach-O 平台不同，不能互换或合并。两种模拟器分别发布，组装方可只合并两份模拟器 `.a`。

当 Apple Silicon 运行器持续排队时，可在分支上手动启动 Build core，勾选 `validate_release` 和 `intel_preflight`，关闭 `verify_ios_runtime`。这会用 `macos-15-intel` 交叉编译五个 Apple 目标，保留三份 iOS 静态链接验证和九产物组装。标签构建与模拟器真加载忽略该备用选项。Intel 机型也可能排队，切换后仍需确认九项产物和组装全部通过。

候选位于 `dist/<平台键>/`，内部 `metadata.json` 绑定源码提交、Rust 树、App 版本、target、库 SHA256、大小、工具链与静态校验证据，并附 `ios-static-validation.log`。手动真加载时再写入成功握手记录及 `ios-validation.log`。Release 仍只上传九个原始成品库，内部元数据和日志不进入 Release。

## 2. 加载与符号契约

公开仓 `lib/services/rust_bootstrap_io.dart` 已为 iOS 调用 `RustLib.init(externalLibrary: ExternalLibrary.process(iKnowHowToUseIt: true))`。`ios/Flutter/Core.xcconfig` 按 SDK 选择 `ios/Frameworks/iphoneos/libfqapi_core.a` 或 `ios/Frameworks/iphonesimulator/libfqapi_core.a`，使用 `-force_load` 静态链接并导出符号，Debug 与 Release 均包含它。

静态库与现有契约改动最小。内嵌动态 framework 需要新 bundle、Embed & Sign 和加载约定，XCFramework 改变原始成品发布形态；裸 dylib 不作为 iOS 产物。

核心通过 unmangled C 符号提供 FRB dispatcher、内容 hash、Dart 通信和内存管理，以及 `fq_desktop_media_open/close/free`。完整清单为 `scripts/build_core.py` 的 `IOS_SYMBOLS`。Darwin `nm` 中的 C 符号有 `_` 前缀，Dart lookup 不带该前缀。

业务 `version()` 通过生成绑定调用 FRB dispatcher，不能用 `dlsym("version")` 替代。当前 FRB hash 为 `-284957787`，初始化检查 runtime/codegen 版本、Rust hash 并初始化 Dart 通信。`version()` 应返回 `fqapi_core 0.1.0`；这是 Cargo 包版本，与文件名的 App 版本不同。

## 3. CI 真实路径与组装护栏

1. PR、main 只运行 `Rust checks`。exact `core-v*` tag 或手动 `validate_release=true` 才构建九平台；PR 检出实际 head SHA，产物元数据因此绑定被检查提交。
2. 三个 iOS target 使用 `cargo rustc --lib --crate-type staticlib`。`verify-ios-static` 随后读取公开仓 `release.json.app_commit` 固定的三份 Dart 绑定，并检查：archive 只有预期架构；每个 Mach-O 成员的平台匹配目标且最低系统版本不高于 iOS 15.0；18 个 FFI 符号均有定义；Rust 与壳侧 FRB codegen 版本和 content hash 一致；精确 `.a` 以实际 App 的 `-force_load`／导出标志链接进对应 `iphoneos` 或 `iphonesimulator` SDK 的最小可执行探针，链接后导出符号仍存在，最低系统版本和 SDK 版本精确匹配，动态依赖仅限 `/usr/lib/` 与 `/System/Library/Frameworks/`。Rust 标准库 archive 成员含有 LLVM 23 bitcode，符号检查继续使用固定工具链的 `llvm-tools-preview`，不用 Xcode 自带 `nm`。
3. 默认路径到此结束，不安装 Flutter、不启动模拟器。静态证据写入 `metadata.json` 和 `ios-static-validation.log`，并与库一起进入 CI artifact。静态检查能拦住错误架构／平台、过高最低系统版本、缺失或重复符号、FRB 绑定漂移、未解析的 SDK 依赖、非系统 dylib、静态链接失败，以及源提交或日志哈希漂移。
4. 手动选择 `verify_ios_runtime=true` 时，两个模拟器 job 额外安装固定 Flutter、启动匹配架构的 iPhone 模拟器，并用临时宿主对精确 `.a` 执行 `ExternalLibrary.process()`、`RustLib.init()` 和真实 `version()`；成功记录写入 `ios-validation.log` 与元数据。组装用 `--require-ios-runtime` 强制要求两份运行记录，缺任一记录即失败。
5. `assemble` 和 `publish` 始终核对九库身份、大小与 SHA-256，要求三个 iOS 库具有同一源码提交、Rust 树、App 版本和部署下限，且各自的静态证据和日志哈希有效；若存在运行记录，也继续核对设备、FRB hash、版本、架构、Flutter 版本和绑定哈希。`assembly-verification` 记录静态证据、手动运行的 `runtime_verified` 状态及 `physical_device_runtime_verified: false`；tag Release 重读同批 artifact 并复核，只有 tag 事件可发布。

**默认静态校验不能证明 `DynamicLibrary.process()` 完成符号解析、FRB 运行时初始化成功或 `version()` 实际执行，也不覆盖模拟器 ABI 回归；这些由手动真加载选项保留。** 真机库仍没有真机运行验收，静态链接也不能验证真机签名、设备行为、媒体播放或完整 App 启动。

## 4. 壳侧接入事项（本次未执行）

- 真机成品恢复为 `ios/Frameworks/iphoneos/libfqapi_core.a`，模拟器成品恢复为 `ios/Frameworks/iphonesimulator/libfqapi_core.a`。同时支持两种模拟器架构时，只对两份模拟器库使用 `lipo -create`。
- 保持 `process()` 与匹配的 FRB 绑定，不能用 `DynamicLibrary.open()` 加载 `.a`。保留 `-force_load`、`-Wl,-export_dynamic`、`-framework Security`、`-framework CoreFoundation`、`-liconv`、`-lz`，避免 Release stripping 移除入口。当前 FRB 无前缀模式要求进程中只有一个包使用这组符号。
- `.a` 只作为链接输入，不放入 Copy Bundle Resources 或 Embed Frameworks，代码最终随主二进制签名。
- 公开仓 `ios/Runner.xcodeproj/project.pbxproj` 仍有“缺少 iOS 成品”的无条件失败阶段，后续须同步更新取包、校验、说明和 CI。模拟器还须核对原有 `SUPPORTED_PLATFORMS = iphoneos`。本轮不修改公开仓配置。

## 5. 导入结论与未覆盖项

**iOS 不支持运行时「导入核心库」。** `.a` 必须在构建时链接，不能在启动后替换主二进制中的实现。更新核心需重新链接、签名并分发整个 App；随 App 签名的 framework 也不等于可导入任意下载的核心。

未覆盖：真机宿主运行、公开仓完整 iOS App、真机签名/分发、媒体播放和其他业务验收。

提交前排除 `dist/`、临时宿主、下载目录和 Python 缓存。2026-12-16 的静态校验调整新增 `scripts/test_build_core.py`，覆盖 Mach-O 版本与平台解析、系统依赖白名单、FRB 绑定一致性、SDK 链接命令、证据防篡改、手动运行门控和九平台／发布链路契约。
