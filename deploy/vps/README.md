# novel-core VPS 兜底服务端部署指南

本目录提供无 Docker 依赖的 Linux 裸机部署脚本与配置模板，用于将 `novel-core-server` 部署在自有 VPS 上，通过 **systemd + Caddy 自动 HTTPS** 对外提供受 HMAC-SHA256 鉴权保护的兜底后端服务。

## 架构概览

```text
客户端 (HTTPS + HMAC-SHA256 / /_signed/*)
        │
        ▼
   Caddy v2 (自动 TLS、请求体限制、隐私安全日志、注入 X-Real-IP)
        │  127.0.0.1:18921 (仅本地回环)
        ▼
 novel-core-server (systemd 沙箱运行，封装 fqapi_core)
        │
        ▼
 /var/lib/novel-core/instances/<sha256(实例ID)前32hex>/
   ├─ config/device_pool.json (该安装的上游设备身份，强制加密落盘)
   ├─ config/filter.json      (该安装的过滤配置)
   └─ src/                    (该安装的媒体缓存)
```

- **按安装实例隔离**：客户端每请求带 `X-FQ-Instance: <32 位小写 hex 安装实例 ID>`（缺失/非法直接 401），该值是 HMAC canonical string 的第 7 行；签名媒体路径为 `/_signed/{exp}/{instance}/{sig}/src/{rest}`，`sig = HMAC(secret, "SRC-CAP\n{exp}\n{instance}")`，旧的无实例格式不再接受。每个实例独立一份 `fqapi_core` Server：独立 DevicePool（上游设备身份/会话不共用）、独立 `src/` 缓存、独立 `config/`（`device_pool.json` + `filter.json`），目录为 `$NOVEL_CORE_DATA_DIR/instances/<sha256(instance) 前 32 hex>/`，首次鉴权请求时懒创建。书架导入/历史/评论配置等设备绑定个人数据随 pool 天然隔离。进程级共享的只有 pool 加密密钥与上游 App 身份配置（`config.json`），不构成实例间串话。注册表上限 `NOVEL_CORE_MAX_INSTANCES`（默认 128），超限淘汰最久未用实例并 retire 其 pool，目录保留、该安装回来时重新加载。
- **限流按实例计**：`NOVEL_CORE_RATE_LIMIT_*` 是每实例 bucket（鉴权成功后才扣，伪造的 `X-FQ-Instance`/签名路径扣不到别人头上；签名媒体按路径里的实例扣），另加全局 bucket `NOVEL_CORE_GLOBAL_RATE_LIMIT_*` 兜底所有请求（含未鉴权与 `/healthz`）。不再按 IP 限流，IP 只进日志。
- **安全默认项**：默认关闭设备绑定写路由（`NOVEL_CORE_ALLOW_DEVICE_WRITES=false`）与账号路由（`NOVEL_CORE_ALLOW_ACCOUNT_ROUTES=false`），仅回环代理可透传 `X-Real-IP`，Linux 下强制要求 `NOVEL_CORE_DEVICE_POOL_KEY`。
- **隐私保护**：服务端与 Caddy 均不记录 Cookie、密钥、查询字符串和 `/_signed/*` 媒体令牌。
- **严格私有构建**：Linux 服务端二进制仅在 `novel-core` 仓库私有 CI（`.github/workflows/vps-server.yml`）中构建和发布，绝不同步到公有仓库。

## 前置要求

- Linux x86_64（推荐 Ubuntu 22.04/24.04 或 Debian 12）
- `systemd`、`curl`、`openssl`（可选 `jq` 或 `python3` 用于解析私有 Release）
- 如需自动 HTTPS，预先安装裸机版 [Caddy v2](https://caddyserver.com/docs/install) 并确保域名 A/AAAA 记录已指向当前 VPS 且开放 80/443 端口

## 首次安装

### 方式一：使用本地二进制文件安装

```bash
chmod +x deploy/vps/deploy.sh

sudo ./deploy/vps/deploy.sh install \
  --binary /path/to/novel-core-server-linux-x86_64 \
  --sha256 <可选的64位sha256> \
  --domain api.example.com \
  --port 18921
```

### 方式二：从私有 GitHub Release 安装

```bash
export GITHUB_TOKEN="<具备 contents:read 权限的细粒度 PAT>"
export NOVEL_CORE_REPO="<owner>/<repo>"

sudo -E ./deploy/vps/deploy.sh install \
  --version vps-v0.1.0 \
  --domain api.example.com
```

首次安装会自动完成：
1. 创建无登录权限的系统用户 `novel-core` 与目录 `/opt/novel-core`、`/var/lib/novel-core`、`/etc/novel-core`。
2. 如 `/etc/novel-core/server.env` 不存在，自动生成随机 32 字节（64 hex）`NOVEL_CORE_HMAC_SECRET` 和 `NOVEL_CORE_DEVICE_POOL_KEY`，权限设为 `0600`（`root:root`）。
3. 将二进制放入 `/opt/novel-core/releases/<timestamp>-<label>/` 并原子切换 `/opt/novel-core/current` 符号链接。
4. 安装并启动 hardened systemd 服务，轮询 `http://127.0.0.1:18921/healthz` 验证存活。
5. 若传入 `--domain`，渲染 `Caddyfile.template` 并校验重载 Caddy。

查看首次生成的客户端共享密钥：

```bash
sudo grep '^NOVEL_CORE_HMAC_SECRET=' /etc/novel-core/server.env
```

## 升级与自动回滚

`upgrade` 会先记录当前版本到 `/opt/novel-core/previous`，再原子切换 `/opt/novel-core/current` 并重启服务。若 15 秒内 `/healthz` 未返回 200，脚本会**自动原子回滚**到上一版本并恢复服务：

```bash
# 本地二进制升级
sudo ./deploy/vps/deploy.sh upgrade \
  --binary /path/to/novel-core-server-linux-x86_64 \
  --sha256 <可选的64位sha256>

# 或从私有 Release 升级
sudo -E ./deploy/vps/deploy.sh upgrade --version vps-v0.1.1
```

## 手动回滚、状态检查与卸载

```bash
# 手动回滚至上一版本
sudo ./deploy/vps/deploy.sh rollback

# 查看当前版本、systemd 状态及本地 /healthz
sudo ./deploy/vps/deploy.sh status

# 卸载二进制与 systemd 服务（保留配置和数据）
sudo ./deploy/vps/deploy.sh uninstall

# 彻底卸载并删除 /etc/novel-core 与 /var/lib/novel-core
sudo ./deploy/vps/deploy.sh uninstall --purge
```

## 一键停用开关（客户端自动切回本地）

停用时除 `/healthz` 外全部返回 503，`/healthz` 停用时也返回 503（正常时 200），客户端据此自动切回本地核心。两种方式：

```bash
# 方式一：文件开关（每请求检查，touch 即停、rm 即恢复，无需重启）
sudo -u novel-core touch /var/lib/novel-core/DISABLED
sudo rm /var/lib/novel-core/DISABLED

# 方式二：环境变量（改后需重启服务）
# /etc/novel-core/server.env 中设 NOVEL_CORE_DISABLED=true
sudo systemctl restart novel-core-server
```

注意：停用期间 `deploy.sh upgrade/status` 的 `/healthz` 检查会失败（升级会触发自动回滚），升级前先确认开关已清除。

## 零停机 HMAC 密钥轮换

1. 生成新密钥：`openssl rand -hex 32`
2. 编辑 `/etc/novel-core/server.env`：
   - 将原 `NOVEL_CORE_HMAC_SECRET` 移至 `NOVEL_CORE_HMAC_SECRET_PREV`
   - 将新密钥写入 `NOVEL_CORE_HMAC_SECRET`
3. 重载服务：`sudo systemctl restart novel-core-server`
4. 更新客户端配置中的 HMAC 密钥；确认所有客户端切换完毕后，清空 `NOVEL_CORE_HMAC_SECRET_PREV` 并再次重启服务。

## 运维排障

```bash
# 查看服务端实时日志
sudo journalctl -u novel-core-server -f

# 检查 Caddy 配置与日志
sudo caddy validate --config /etc/caddy/Caddyfile --adapter caddyfile
sudo journalctl -u caddy -n 50 --no-pager

# 手动验证无鉴权存活接口（应返回 {"status":"ok"}）
curl -sS http://127.0.0.1:18921/healthz
```
