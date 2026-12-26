# Codemagic 构建与发布

`codemagic.yaml` 提供两条仅手动触发的工作流，用 Codemagic 的免费 `mac_mini_m2` 机器替代
GitHub Actions 的 macOS 排队。两者的构建输入、九平台产物、iOS 静态校验、Release 发布和
`novel-sound` 同步 PR 门禁与 GitHub Actions 保持一致；GitHub Actions 工作流保留为备用。
Linux 与 Windows 在 M2 上分别由 `cargo-zigbuild` 和 `cargo-xwin` 交叉编译，产物文件名、
格式与发布链路不变，但二进制字节不再与 GitHub Actions 原生宿主编译逐字节相同。

## 额度与机器约束

- 个人免费计划每月包含 500 分钟 `mac_mini_m2` 构建，每月 1 日重置；免费分钟不适用于 Team
  账号。连接本仓的 Codemagic 账号必须是个人账号并保持在 500 分钟内，否则会按当期价格计费。
- 免费额度只覆盖 macOS M2。Codemagic 的 Linux 与 Windows 机器没有免费分钟，本配置因此用
  一台 M2 顺序构建九个平台：Linux 使用 `cargo-zigbuild`，Windows 使用 `cargo-xwin`，
  Android 使用 macOS NDK，三个 Apple target 原生或交叉编译。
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
  发版仍由维护者在 Codemagic 中显式启动。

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

必须输入 `release_tag`。该值必须与 `release.json` 的 tag 完全一致，且 GitHub 上该 tag
指向的提交必须等于 Codemagic 实际检出的 `HEAD`；已有同名 Release、提交不符或版本不符都会在
构建前停止。构建并组装完整九平台产物后，脚本创建非草稿私有 Release，再下载该 Release 逐项
核对大小与 SHA-256，最后打开 `novel-sound` 同步 PR。失败不覆盖既有 Release。

手工启动时，在 Codemagic UI 选择 `core-release` 后输入完整 tag。要确保从精确 tag 而非
分支启动，推荐使用 REST API：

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
和平台耗时。用量以 Codemagic 当月账单为准；本次代码变更不代表已经完成真实云端运行。

## 与 GitHub Actions 的关系

GitHub Actions 的 `Build core` 工作流不删除，继续承担 PR/main 的 Rust 检查、tag 发版备用路径
和手动 iOS 模拟器真加载验证。`codemagic.yaml` 与 `scripts/test_codemagic.py` 已纳入其路径过滤
和 checks。Codemagic 保持无 webhook，所以 tag 推送只会由 GitHub Actions 自动处理；只有在
Codemagic 手动启动 `core-release` 时才会走 Codemagic 发版链路，不会重复发布。
