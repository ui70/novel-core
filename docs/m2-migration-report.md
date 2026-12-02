# M2 核心私仓迁移报告

日期：2026-12-02。范围仅为私仓 `ch6vip/novel-core` 和本地验证；不进入 M3/M4。

## 现状与导入方法

- 公开仓先执行 `git pull --ff-only origin master`，确认 HEAD 为 `11f463a99b486b339192e5cdc8b9ff55d6ab5850`，工作树干净。后续不修改公开仓文件、不创建公开仓提交、不推送公开仓。
- App 版本保持 `1.0.207+212`，Rust crate 版本保持 `0.1.0`。
- 远端 `ch6vip/novel-core` 经 API 确认为 private 空仓，克隆到 `E:\aaa\fq\novel-core`。
- 从公开仓本地 master 获取完整历史，在私仓使用 `git filter-repo` 过滤路径；未改写公开仓历史。

导入路径为 `rust/`、`native/crypto_core/`、`native/third_party/tiny_aes/`、`assets/config/config.json`、`.cargo/config.toml`、`rustfmt.toml` 和 `LICENSE`。仓外 C 源码是桌面核心的直接构建输入，配置文件是既有测试输入；保留原相对路径，避免改动 Rust 工程。

```sh
git filter-repo --force --preserve-commit-hashes --preserve-commit-encoding \
  --prune-empty never --prune-degenerate never \
  --path rust/ --path native/crypto_core/ --path native/third_party/tiny_aes/ \
  --path assets/config/config.json --path .cargo/config.toml \
  --path rustfmt.toml --path LICENSE
```

路径过滤后没有所选文件变化的祖先仍保留为空提交，从而完整保留父提交拓扑。私仓导入端点为 `8b51716cdb0b17c0406fe337c6a3fd2abee6bb39`。原 SHA 到私仓 SHA 的完整映射见 [`migration-commit-map.txt`](migration-commit-map.txt)。

## 历史核对结果

| 核对项 | 公开仓基线 | 私仓导入端点 | 结果 |
| --- | ---: | ---: | --- |
| 全部可达祖先提交 | 1675 | 1675 | 一一映射 |
| `git rev-list <head> -- rust/` | 155 | 155 | 映射集合完全相同 |
| `rust/` 作者身份（原始姓名+邮箱） | 16 | 16 | 构成及逐身份提交数相同 |
| `rust/` 当前 tree | `f48210889ecb28ff3468eb8e56e21097d5e9d24d` | 同左 | 全部文件内容与模式相同 |

全部 1675 次提交逐一比较原始 author、committer、时区/时间、编码字段、提交说明和映射后的父提交列表，均一致；所有导入路径在当前端点的 blob/tree 也一致。作者字段未经规范化或 mailmap 合并；保留原历史中的别名、邮箱和原有字符。

| 原作者身份 | 公开仓 `rust/` 提交数 | 私仓 `rust/` 提交数 |
| --- | ---: | ---: |
| `AlphaCat <jinghao_chen@msn.com>` | 3 | 3 |
| `Cicada0719 <Cicada0719@users.noreply.github.com>` | 2 | 2 |
| `DavidHLP <lysf15520112973@163.com>` | 4 | 4 |
| `Ethan <hxh203186@gmail.com>` | 3 | 3 |
| `c940949574 <94094@users.noreply.github.com>` | 2 | 2 |
| `cainiao0502 <186147030+cainiao0502@users.noreply.github.com>` | 2 | 2 |
| `ch6vip <111047811+ch6vip@users.noreply.github.com>` | 11 | 11 |
| `ch6vip <ch6vip@users.noreply.github.com>` | 117 | 117 |
| `ch6vip <ch6vuo@gmail.com>` | 1 | 1 |
| `dependabot[bot] <49699333+dependabot[bot]@users.noreply.github.com>` | 1 | 1 |
| `likou123 <110286786+likou123@users.noreply.github.com>` | 1 | 1 |
| `macos-port <macos-port@local>` | 1 | 1 |
| `wudilsr <wudilsr@gmail.com>` | 3 | 3 |
| `李健 <186147030+cainiao0502@users.noreply.github.com>` | 2 | 2 |
| `梓仁沐白 <2274540432@qq.com>` | 1 | 1 |
| `野生虾米菌 <o677@163.com>` | 1 | 1 |

机器可读结果见 [`migration-history-audit.json`](migration-history-audit.json)。路径过滤必然改变 tree 和提交 SHA，原来 121 个提交的加密签名不能继续有效，过滤时被移除；这与作者署名保留是不同事项。原始签名仍留在未改动的公开历史，可按映射追溯。原有 LICENSE 和 tiny-AES 许可文件均保留，搬仓不作新的许可结论。

## 私仓构建与版本对应

`release.json` 是 App 版本、公开源码基线和工具链的发布元数据来源。Rust 1.99.1、FRB 2.13.0、NDK 28.2.13676358、Android API 21；Android Cargo 配置保留 16 KiB 对齐参数。版本 tag 使用 `core-v1.0.207+212`，不改变 App 或 crate 版本。

工作流构建 Android ARM64/ARMv7、Windows x64、Linux x86_64、macOS ARM64/x86_64 六个原始共享库，附 manifest 和 SHA256 清单；仅在本私仓建立 Release，不切换公开仓构建和正式发布链路。

## CI 与私有 Release

M2 已完成。发布构建提交为 `6a46130f7a3878779e993efd5b5c0c9e1c96d0e9`，annotated tag `core-v1.0.207+212` 固定指向该提交；本报告的最终补充只改文档，不移动 tag 或重发产物。

- main 构建 [46804344664](https://github.com/ch6vip/novel-core/actions/runs/46804344664) 全部成功。
- tag 发布构建 [46804943290](https://github.com/ch6vip/novel-core/actions/runs/46804943290) 已结束，Rust checks、六个平台构建、Private Release 共 **8/8 任务成功**。
- Rust checks 完成手写源码 rustfmt、Clippy `--all-targets -- -D warnings` 和 `cargo test --manifest-path rust/Cargo.toml --locked`。完整既有套件为 **338 项唯一测试成功、0 失败**；另有原本默认忽略的两项真实上游测试 `live_search_then_titlepage`、`live_toc_then_chapter`，本次未改。两项子进程重复日志不重复计数。
- 初次 CI 的生成 FRB 格式误报已按公开仓原有手写源码检查边界修正；Windows 自动换行问题以私仓 `.gitattributes` 固定 Rust LF 解决，未改 Rust blob。旧失败或取消 run 不计作成功，以上为最终发布提交的实际结果。
- 独立审查原有 Important / Minor 发现均已关闭，无未关闭的 Critical / Important / Minor 发现。历史全量核对、下载校验及下述 Android 运行由主线程实际执行，未以子代理结论替代。

已发布非草稿的私有 Release：
[core-v1.0.207+212](https://github.com/ch6vip/novel-core/releases/tag/core-v1.0.207%2B212)。
私仓及 Release 仍为 private，未设置为公开仓的正式发行产物，也没有切换公开仓 App 的构建链路。

## 全部产物下载与校验

八个 Release 文件已实际下载到本机。六库逐一核对 `SHA256SUMS`、manifest 中的大小、target、App 版本、公开源码提交、Rust tree、私仓构建提交和工具链；同时核对 ELF / PE / Mach-O 架构。两个 Android 库的全部 PT_LOAD 均为 16384 字节对齐。

下表文件的共同前缀为 `fqapi_core-1.0.207+212-`：

| 产物后缀 | 字节数 | SHA256 |
| --- | ---: | --- |
| `android-arm64.so` | 7061312 | `3136dca9a3d477837f06786a211a961e66f31f4c5766739d5875b00f0239603b` |
| `android-armv7.so` | 4593320 | `6a470a2c51ab95a5d1a525f6820cf376bf914218a9b634970781900aeaa0d9ef` |
| `windows-x64.dll` | 8140288 | `b46d32ab7844b2405efef6ec221fb06c57af967b32945f4d353c826b30096809` |
| `linux-x86_64.so` | 7823432 | `40b307b125476911b1dd7d8214b998d5e92cf583cd6fee6ada09065585ab48a7` |
| `macos-arm64.dylib` | 6695696 | `8376719ecfe84ae336e1e883a615fa9d8d41633b175f017e9ba9ed80dc557ad4` |
| `macos-x86_64.dylib` | 6774664 | `02d4b1b5795ed1a710eb8a87352aca9a741a6085e0efeeeb508328ad298e220e` |

另外两个文件：

- `manifest.json`：`a0613115839e5e3421e0d6f2fb5210308112cd8a87e68b4fa633aef87993c72a`。
- `SHA256SUMS`：`d386b0a23814fc08f63e9917dc3cbea8ef73d5796ec408760bffdc8f594ae02b`。

**八个文件的本地 SHA256 还分别与 GitHub Release API 的 asset.digest 比较，全部一致**。下载与原始校验记录保存在本地 `.git/m2-evidence/`，不提交二进制到源码树。

## Android ARM64 成品真实回环

在独立临时私仓工作区内，把从上述 Release 下载的 ARM64 原库作为核心运行输入，恢复加载名 `libfqapi_core.so`；未用本地重编核心替代成品。主机、设备上同一库的 SHA256 均为 `3136dca9a3d477837f06786a211a961e66f31f4c5766739d5875b00f0239603b`。

使用已有 MuMu 实例 0（QA-PR503、Android 12 / SDK 32），通过其已有 Houdini ARM64 转译实际执行 AArch64 harness 和该共享库。临时 harness 走现有 FRB 2.13.0 C dispatcher，完成端口初始化、核心初始化、会话 capability、HTTP 回环与 shutdown；maps 记录确认进程加载了该 Release SO 和 Houdini。未新建或克隆模拟器，未安装 APK，未访问已有 App 数据。

成功运行时间为 2026-12-02 03:53:55–03:54:02 UTC，实际结果：

| 实际请求 / 输出 | 结果 |
| --- | --- |
| `/api/v1/search/fanqie?q=m2-android-20261202035355721&offset=0` | HTTP 200，返回 1 本书 |
| `/api/v1/books/m2-android-book-01/directory/novel` | HTTP 200，返回 2 章 |
| 实际上游 socket 请求 | 搜索和目录各 1 次，均有 Argus、Ladon、Khronos 签名头 |
| 退出与持久化 | 进程退出码 0，正常 shutdown，生成 `FQPOOL1` 加密池文件，1959 字节 |

两次前置尝试因 ADB 转发后的 Host 端口和设备监听端口不一致返回 403；Node fetch 没有保留指定 Host。用独立本地 HTTP 接收端确认后，仅把临时 driver 改为保留 Host 的原生 `http.get`，第三次成功。产品代码、Release 二进制、Host 校验和断言均未改变。失败与成功记录全部保留，不把前两次记作通过。

运行记录：`.git/m2-evidence/android-smoke/smoke-20261202035355721.json` 及同名 `.log`。Harness SHA256 为 `a84bea8c5034b0808dc13ccfe3b99a862fff0d1da673543009fadd011fe98563`。上游响应来自受控本地 mock；这是实际 Android ARM64 成品执行和核心回环证据，不代表真实远端服务、原生 ARM 硬件、Flutter UI / APK 或 M4 真机验收。

## 清理与最终边界

- 三个临时私仓工作区 `novel-core-m2-build`、`novel-core-m2-review`、`novel-core-m2-android` 及对应临时分支已清理；私仓仅保留主工作区与 main 分支。
- Android scratch 的 12 个文件先计算 SHA256 并归档到私仓 `.git/m2-evidence/android-smoke/archived-scratch/`，随后用原生 `git worktree remove` 删除干净工作区，没有强制删除未归档文件。
- 三次运行的设备临时目录均逐一确认不存在；ADB forward / reverse 恢复为空。既有 MuMu 实例恢复任务前的关闭状态，`is_process_started`、`is_android_started` 均为 false。
- 最终只读核对公开仓本地 HEAD 和远端 master 均为 `11f463a99b486b339192e5cdc8b9ff55d6ab5850`，公开仓工作树干净。旧 M1 工作区保持原样。
- 私仓导入的 `rust/`、`native/`、`assets/`、`.cargo/`、`rustfmt.toml`、`LICENSE` 与导入端点之间 diff 为空。App `1.0.207+212` 和 crate `0.1.0` 均未改。

M2 无未完成的构建、下载或回环阻塞。原有两项 live ignore、非真机 / 受控上游验证边界和历史签名失效情况如上；未将本次迁移描述为完成许可清理。

## 检查点

不合并任何 PR、不改版本、不联系任何人、不删除公开源码、不改公开工作流，不进入 M3/M4。M2 已停在该检查点；本地证据保存在私仓 Git 元数据目录，公开仓不留迁移文件。
