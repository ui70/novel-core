# Codemagic 手动备用流程

九平台预检和发版默认走 GitHub Actions 的 [Build core](../.github/workflows/build-core.yml)。
手动勾选 `validate_release` 可预检，推送匹配当前版本的 `core-v*` 标签会触发正式发版和
`novel-sound` 同步 PR。三份 iOS 静态库和两份 macOS 动态库默认在 iDroid 中编译，本地模拟器验证见
[iOS 核心构建与验证](ios-core-report.md)。

[codemagic.yaml](../codemagic.yaml) 保留两条独立的手动工作流。仅需备用验证时选
`core-validation`。如需接手发版，先确认同一标签的 GitHub 发版任务已结束且尚无同名
Release，再启动 `core-release`。如果 Release 已创建、仅同步失败，应单独处理同步任务，
避免重复发布。

## 额度与机器约束

- 个人免费计划每月包含 500 分钟 `mac_mini_m2` 构建，每月 1 日重置；免费分钟不适用于 Team
  账号。连接本仓的 Codemagic 账号必须是个人账号并保持在 500 分钟内，否则会按当期价格计费。
- 免费额度只覆盖 macOS M2。Codemagic 的 Linux 与 Windows 机器没有免费分钟，本配置因此用
  一台 M2 顺序构建九个平台：Linux 使用 `cargo-zigbuild`，Windows 使用 `cargo-xwin`，
  Android 使用 macOS NDK，两份 macOS 库和三份 iOS 库使用本机 Apple 工具链。
- Bootstrap 在同一台 M2 上并行准备 Rust 工具链、Homebrew 和 Python 虚拟环境。三个安装任务
  都成功后再验证工具和全部目标。后续九次构建共用这套工具链，各自继续检查源码和产物。
- Bootstrap 会分别安装 Homebrew 的 `llvm@20` 与 `lld@20`；后者提供独立的 `lld-link`。
  `ziglang==0.17.1` 的 macOS wheel 只安装 `ziglang/zig` 而不创建 `zig` 命令，因此 Bootstrap
  会在私有 venv 中生成委托给 `python -m ziglang` 的 `zig` 包装脚本，并显式设置
  `cargo-zigbuild` 使用的 Python 与 Zig 路径。
- Bootstrap 在开始编译前一次性汇总检查 Homebrew、Xcode/`xcrun`/SDK、Rust 组件与九个 target、
  `llvm-tools-preview`、Android NDK、LLVM/LLD、Python 交叉工具以及 Zig；缺失、不可执行、
  路径不是固定版本或探活失败会一次列出全部问题，避免每修一个才发现下一个。
- `run_codemagic.py` 在机器不满足 Apple Silicon、CPU 品牌不是 `Apple M2` 时立即拒绝运行，
  避免任务意外落到收费机器。单次构建上限设为 120 分钟。
- 工作流没有 `triggering` 配置，不会因 PR、push 或 tag webhook 自动运行，避免额外分钟消耗。
  GitHub Actions 失败也不会自动启动 Codemagic。

## 首次配置

1. 在 Codemagic 连接 `ch6vip/novel-core`，选择仓库根目录的 `codemagic.yaml`。
2. 在 Codemagic 应用或团队设置中建立变量组 `novel_core_release_credentials`，两个值都标记为
   Secret。不要把值写进仓库或 YAML：
   - `NOVEL_CORE_RELEASE_TOKEN`：仅授权 `ch6vip/novel-core` 的 fine-grained PAT，至少需要
     `Contents: Read and write` 与 `Metadata: Read`。
   - `NOVEL_SOUND_SYNC_TOKEN`：仅授权 `ch6vip/novel-sound` 的 fine-grained PAT，需要
     `Contents: Read and write`、`Pull requests: Read and write` 与 `Metadata: Read`。
3. `core-validation` 不引用该变量组；只有 `core-release` 引用。Codemagic 当前只能把变量组
   绑定到工作流，脚本启动时即从子进程环境移除两个 secret；发版前只读取核心仓 token，创建
   Release 前校验同步 token 对目标仓的访问，且到同步阶段才把同步 token 设为 `GH_TOKEN`。
   同步脚本只创建待审 PR，不启用自动合并。
4. 在 Codemagic 应用设置中确认 `mac_mini_m2` 可选择 Xcode `26.3`。若该账号的机器矩阵尚未
   提供此组合，先调整 YAML 中的固定版本并在本地跑
   `python scripts/test_codemagic.py`，不要改为付费机器。

## 工作流

### `core-validation`

手动选择待验证分支运行。依次执行源码与版本检查、工具链 bootstrap、Rust/发布脚本测试、
固定绑定拉取、九平台构建、三个 iOS 静态校验和 Release 组装，不上传 Release、不创建 PR。
构建结束后可在 Codemagic artifacts 下载：

- `release-assets/*`：九个原始平台库；
- `assembly-metadata.json`：组装清单与 iOS 静态证据；
- `codemagic-report.json`：阶段、平台耗时、工具版本、九个资产的字节数和 SHA-256；
- `dist/*/metadata.json` 与 `dist/*/ios-static-validation.log`：单项校验证据。

本地回归：

```sh
python -m pip install PyYAML==6.0.3
python scripts/test_codemagic.py
python scripts/test_build_core.py
python scripts/test_sync_core_release.py
python scripts/build_core.py validate
```

### `core-release`

必须输入 `release_tag`，格式为 `core-v<app_version>`，其中版本号取自 `release.json`。
GitHub 上该标签指向的提交必须等于 Codemagic 实际检出的 `HEAD`。已有同名 Release、
提交不符或版本不符都会在构建前停止。脚本组装九份库，创建非草稿 Release，再逐项下载并
核对大小与 SHA-256，最后打开 `novel-sound` 同步 PR。失败不覆盖既有 Release。

在 Codemagic UI 选择 `core-release` 后输入完整标签。也可用 REST API 指定标签启动构建。

```sh
curl --fail-with-body --request POST \
  "https://codemagic.io/api/v3/apps/${CODEMAGIC_APP_ID}/builds" \
  --header "x-auth-token: ${CODEMAGIC_API_TOKEN}" \
  --header "Content-Type: application/json" \
  --data "{
    \"workflow_id\": \"core-release\",
    \"tag\": \"${RELEASE_TAG}\",
    \"inputs\": {\"release_tag\": \"${RELEASE_TAG}\"}
  }"
```

`CODEMAGIC_APP_ID` 和 `CODEMAGIC_API_TOKEN` 只保存在维护者的本机或安全凭据中，不属于仓库。
构建完成后，从 build overview 读取机器实际计费分钟，从 `codemagic-report.json` 读取各阶段
和平台耗时。用量以 Codemagic 当月账单为准。
