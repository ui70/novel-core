# iOS 核心构建与 CI 验证报告

日期：2026-12-06。核心基线 `aaebcc59eb10610c52ab309787263928891e16ee`。本轮在私有 novel-core 分支接通 Apple 构建和模拟器验证，通过 PR 跟进 CI，停在合并和 Release 发布之前。公开 novel-sound 仅由 CI 读取 `release.json.app_commit` 的三份 FRB Dart 绑定，没有修改公开仓。

本机为 Windows，真实 Apple 编译和运行均交给 GitHub macOS runner。验收以 PR 当前提交的完整 CI、可下载产物和运行日志为准；本地静态分析不能作为 iOS 成功证据。

> 2026-12-16 成本调整：日常 PR 与 `push main` 现只运行 `Rust checks`；下文九平台构建、模拟器验证和组装现由 `core-v*` tag 或 `workflow_dispatch` 的 `validate_release=true` 显式预检执行。模拟器验证的产出门槛与产物不变。

## 1. 产物形态与文件清单

选择 Rust `staticlib`，按现有 `fqapi_core-{app_version}-{platform}{extension}` 命名原始 `.a`。没有引入 framework、XCFramework、Rust API 或 Cargo 依赖。最低 iOS 版本 15.0、Rust 1.99.1、FRB 2.13.0 和宿主 Flutter 3.50.0 均由 `release.json` 管理；App 版本和 Cargo 包版本不变。

| CI artifact | Rust target | 当前版本文件名 |
| --- | --- | --- |
| `core-ios-arm64` | `aarch64-apple-ios` | `fqapi_core-1.0.207+212-ios-arm64.a` |
| `core-ios-sim-arm64` | `aarch64-apple-ios-sim` | `fqapi_core-1.0.207+212-ios-sim-arm64.a` |
| `core-ios-sim-x86_64` | `x86_64-apple-ios` | `fqapi_core-1.0.207+212-ios-sim-x86_64.a` |

三个 target 复用现有 iOS 条件编译和 C 实现。额外成本是三次编译、两个模拟器宿主运行；ARM64 使用 `macos-15`，Intel 模拟器使用 `macos-15-intel`。真机和模拟器 ARM64 的 Mach-O 平台不同，不能互换或合并。两种模拟器分别发布，组装方可只合并两份模拟器 `.a`。

候选位于 `dist/<平台键>/`，内部 `metadata.json` 绑定源码提交、Rust 树、App 版本、target、库 SHA256、大小、工具链与架构/符号检查。模拟器另附成功握手记录及 `ios-validation.log`。未来 Release 仍只上传九个原始成品库，内部元数据和日志不进入 Release。本轮不创建或发布 Release。

## 2. 加载与符号契约

公开仓 `lib/services/rust_bootstrap_io.dart` 已为 iOS 调用 `RustLib.init(externalLibrary: ExternalLibrary.process(iKnowHowToUseIt: true))`。`ios/Flutter/Core.xcconfig` 按 SDK 选择 `ios/Frameworks/iphoneos/libfqapi_core.a` 或 `ios/Frameworks/iphonesimulator/libfqapi_core.a`，使用 `-force_load` 静态链接并导出符号，Debug 与 Release 均包含它。

静态库与现有契约改动最小。内嵌动态 framework 需要新 bundle、Embed & Sign 和加载约定，XCFramework 改变原始成品发布形态；裸 dylib 不作为 iOS 产物。

核心通过 unmangled C 符号提供 FRB dispatcher、内容 hash、Dart 通信和内存管理，以及 `fq_desktop_media_open/close/free`。完整清单为 `scripts/build_core.py` 的 `IOS_SYMBOLS`。Darwin `nm` 中的 C 符号有 `_` 前缀，Dart lookup 不带该前缀。

业务 `version()` 通过生成绑定调用 FRB dispatcher，不能用 `dlsym("version")` 替代。当前 FRB hash 为 `-284957787`，初始化检查 runtime/codegen 版本、Rust hash 并初始化 Dart 通信。`version()` 应返回 `fqapi_core 0.1.0`；这是 Cargo 包版本，与文件名的 App 版本不同。

## 3. CI 真实路径与组装护栏

1. PR、main 和手动工作流构建九个平台。PR 检出实际 head SHA，使产物元数据与被检查提交一致。三个 iOS target 使用 `cargo rustc --lib --crate-type staticlib`，随后用 `lipo`、Rust 同版本 `llvm-nm`、`otool` 检查架构、必需符号及 iOS/模拟器平台。Rust 标准库 archive 成员含有 LLVM 23 bitcode，Xcode 16 自带的 `nm` 不能解析，因此通过固定工具链的 `llvm-tools-preview` 做完整符号检查；原有 LTO 优化、必需符号断言和 Xcode 真实宿主链接均保留。
2. 两个模拟器 job 分别读取公开仓固定提交中的 `lib/src/rust`，安装固定 Flutter，启动 runner 已有且架构匹配的 iPhone 模拟器。临时 Flutter 宿主只链接本 job 刚生成的精确 `.a`，复用公开仓绑定执行 `ExternalLibrary.process()`、`RustLib.init()` 和真实 `version()`。成功结果与候选 SHA256、设备信息、绑定哈希和日志哈希一起写入元数据。
3. 库、元数据和日志在同一 CI artifact 内传递。`Validate Release assembly` 每次下载本次 run 的九个 `core-*` artifact，核对身份和校验值，再实际组装，不调用发布命令。
4. 组装和发布入口均要求两个模拟器运行记录匹配各自 `.a` SHA256、FRB hash、版本、架构和模拟器设备身份，同时检查固定的壳侧提交、Flutter 版本、三份绑定哈希字段和下载后运行日志的 SHA256。真机库须通过自身编译/符号检查，并与两个模拟器具有同一源码提交、Rust 树、App 版本和部署下限。缺记录、错哈希或不同源码会停止整批组装/发布。
5. 组装另上传 `assembly-verification`，其中 `assembly-metadata.json` 记录九库 SHA256、两个模拟器运行记录，以及真机的 `simulator-same-source` 替代证据，明确 `physical_device_runtime_verified: false`。tag Release 重新读取同批 artifact 并重复检查，只有 tag 事件可进入发布 job。本轮只运行 PR，不创建 tag。

**真机库仅完成编译与符号检查，运行验证由模拟器同源代码代替。** 这是本轮明确接受的 CI 边界，不代表 iPhone 已加载真机 `.a`，也不能验证真机签名、输入输出、媒体播放或完整 App 启动。

## 4. 壳侧接入事项（本次未执行）

- 真机成品恢复为 `ios/Frameworks/iphoneos/libfqapi_core.a`，模拟器成品恢复为 `ios/Frameworks/iphonesimulator/libfqapi_core.a`。同时支持两种模拟器架构时，只对两份模拟器库使用 `lipo -create`。
- 保持 `process()` 与匹配的 FRB 绑定，不能用 `DynamicLibrary.open()` 加载 `.a`。保留 `-force_load`、`-Wl,-export_dynamic`、`-framework Security`、`-framework CoreFoundation`、`-liconv`、`-lz`，避免 Release stripping 移除入口。当前 FRB 无前缀模式要求进程中只有一个包使用这组符号。
- `.a` 只作为链接输入，不放入 Copy Bundle Resources 或 Embed Frameworks，代码最终随主二进制签名。
- 公开仓 `ios/Runner.xcodeproj/project.pbxproj` 仍有“缺少 iOS 成品”的无条件失败阶段，后续须同步更新取包、校验、说明和 CI。模拟器还须核对原有 `SUPPORTED_PLATFORMS = iphoneos`。本轮不修改公开仓配置。

## 5. 导入结论与未覆盖项

**iOS 不支持运行时「导入核心库」。** `.a` 必须在构建时链接，不能在启动后替换主二进制中的实现。更新核心需重新链接、签名并分发整个 App；随 App 签名的 framework 也不等于可导入任意下载的核心。

未覆盖：真机宿主运行、公开仓完整 iOS App、真机签名/分发、媒体播放和其他业务验收。本轮不合并 PR、不发 Release、不动公开仓，不复用旧版本 tag 补传 iOS 文件。

提交前排除 `dist/`、临时宿主、下载目录和 Python 缓存，只提交实现与文档。未新增测试文件或用例，Rust 既有检查由 PR CI 执行。
