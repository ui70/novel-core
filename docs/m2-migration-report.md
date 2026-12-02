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

## 验证状态

历史与源码一致性核对已完成。多平台 CI、Release 下载校验和 Android 成品回环抽验正在实施，最终结果将在本节记录；未完成前不把编译或测试状态当作交付成功。

## 检查点

不合并任何 PR、不改版本、不联系任何人、不删除公开源码、不改公开工作流，不进入 M3/M4。临时验证工作区最终删除，证据保存在本地私仓 Git 元数据目录，公开仓不留文件。
