# 成员节点滚动升级

仅适用于使用本目录默认路径、`novel-core` 系统用户和 systemd 单元的 Linux 节点。中心与成员均须支持新版心跳。中心按选中顺序派发排空和版本号，成员只允许激活由本机 root 预先指定的发行版。中心无法上传程序、指定下载地址或执行命令。

## 一次性准备

在每台成员机的可信部署目录中，以 root 身份安装本目录的三个文件。需 Python 3.9 或更新版本。升级助手独立于业务服务，由 systemd 按需启动，使用固定的本机 Unix 套接字。请确保 `novel-core` 组只有专用服务账户。

```bash
install -o root -g root -m 0644 upgrade.py /opt/novel-core/upgrade.py
install -o root -g root -m 0644 novel-core-upgrade.socket novel-core-upgrade@.service /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now novel-core-upgrade.socket
```

助手直接检查 `http://127.0.0.1:18921/healthz`。如果业务端口不同，请在模板单元 `novel-core-upgrade@.service` 中调整 `NOVEL_CORE_UPGRADE_PORT`，然后运行 `systemctl daemon-reload`。检查的是本机业务端口，不能指向管理端或负载均衡入口。

完成节点配对，在节点的私有环境文件中同时开启以下两项，并重启该节点的业务服务。

```ini
NOVEL_CORE_NODE_CONTROL=true
NOVEL_CORE_NODE_UPGRADE=true
```

未开启升级开关或未安装套接字时，成员不会主动声明可升级版本。要撤销本机升级能力，先在中心取消计划，核对已派发的任务是否结束，再关闭升级开关并重启节点，停用 `novel-core-upgrade.socket`。卸载服务前也应移除这套可选单元和助手文件。

## 每次升级前

1. 核对剩余节点容量，备份数据，确认新旧版本数据库兼容。检查各成员当前版本、业务入口和回退版本可用。请勿同时运行手工部署或版本清理。
2. 将经过来源和校验和验证的稳定发行版放到每台目标节点。目录必须与二进制内嵌的 `NOVEL_CORE_RELEASE_TAG` 一致，使用 `vps-vX.Y.Z` 且高于当前版本。以下以 `vps-v1.2.3` 为例，在可信工作目录以 root 身份执行。创建新目录失败时请先检查已有发行版，不要覆盖正在运行的程序。

```bash
set -e
release=/opt/novel-core/releases/vps-v1.2.3
mkdir -m 0755 "$release"
install -o root -g root -m 0755 novel-core-server-linux-x86_64 "$release/novel-core-server"
ln -sT "$release" /opt/novel-core/staged
```

3. 等待心跳更新。在中心「服务器管理」中只选同一目标版本的健康节点，核对次序并启动滚动升级。中心逐台处理，全部目标在升级期间均被预留。建议先选单台做小范围验证。
4. 中心发出排空请求，等待节点确认无在途请求、无排队。助手再次核对预置链接、文件归属和本机排空状态，然后原子切换 `current` 并重启服务。重启失败或本地健康检查未通过时尝试恢复旧链接并重启。成功后旧版本保留为 `previous`，助手移除本次 `staged` 链接。
5. 中心检查新启动标识和目标版本，至少间隔 15 秒再次收到该进程的健康上报，并确认此前的预置版本已消耗后才推进。中心每次派发排空前都会复核整批节点状态。每个阶段超时 5 分钟。中心重启后从数据库继续，超时计划停止派发。

## 异常处理

取消会阻止后续派发，已交给成员的任务可能仍在执行。计划停止后先核对「服务器管理」和「操作审计」，再在目标节点查看本机状态。

```bash
systemctl status novel-core-server novel-core-upgrade.socket
journalctl -u 'novel-core-upgrade@*.service' -n 80
readlink /opt/novel-core/current
curl -i http://127.0.0.1:18921/healthz
```

若节点仍在排空，先检查是否有助手在运行，再按需从面板结束排空。若版本号与实际二进制不符、上报失败或健康复核期间再次重启，中心会停止计划；请核对已运行的版本后决定是否手工回退。助手仅在本地激活失败时尝试回滚，不会还原数据库或回退已完成的其他节点。
