---
name: deploy-cluster-server
description: 将已有的 OCI SkyPilot 集群或 OSMO workflow 接入 AgentsDock 作为远端 AgentsServer。适用于新增服务入口、在同一目标重新部署，或更换集群时保留客户端 profile。
---

# 在 OCI 或 OSMO 上部署 AgentsDock 远端服务

先确定 Hub、目标的完整标识，以及用户想新增入口还是替换已有入口。命令在运行 **Hub 的主机和服务账号** 下执行。部署会在目标上安装并启动 AgentsServer。创建 GPU 集群、提交 workflow、停止旧作业各有独立的生命周期。

## 确认能到达目标

| 目标 | Hub 的 `ssh_host` | 部署前检查 |
|---|---|---|
| OCI 上的 SkyPilot 集群 | `oci@<完整集群名>` | 在正确的 Sky 环境与 workspace 执行 `sky status --config "active_workspace=$SKY_WORKSPACE" -r "$SKY_CLUSTER"`。对生成的别名运行 `ssh -G "$SKY_CLUSTER"`，然后用实际 SSH 连接执行 `hostname`，核对 head。 |
| OSMO workflow | `osmo@<完整 workflow ID>` | 执行下方查询，核对所有者、pool、`RUNNING` 状态和 lead task。lead 容器需要有能接受 Hub SSH 公钥的 root sshd，监听 22，且 workflow 会在所需服务期间持续运行。 |

```bash
osmo workflow query "$WORKFLOW" -t json |
  jq '{status, pool, leads: [.groups[].tasks[] | select(.lead == true) | .name]}'
```

`oci@` 和 `osmo@` 是 Hub 的路由语法。Sky 路径使用 Sky 生成的嵌套 SSH ProxyCommand 和 CA。OSMO 路径由 Hub 取出实际 lead，再以 `osmo workflow exec <workflow> <lead> --raw --raw-port 22` 作为 SSH 的字节流连接 `root@<workflow>`。在 Hub 的服务环境中确认对应 CLI 可用、登录有效。集群目标的密码字段留空。

若 OSMO 的 raw 连接失败，先通过 workflow exec 进入该 lead，检查 `command -v sshd`、`ss -ltn` 和获准的 Hub 公钥是否在 root 的 `authorized_keys` 中。要改镜像或启动命令时，沿用该 workflow 的 sshd 配方，保留已有公钥。OCI 连接失败则从 Hub 核对 DNS、VPN、Sky 登录和嵌套 SSH 跳转。一个可以执行 `osmo workflow query` 或 `sky status` 的账号还需要能实际连接容器。

## 选择能持久写入的目录

在目标上以实际服务用户运行 `findmnt -T "$PERSISTENT_HOME"` 和 `df -h "$PERSISTENT_HOME"`。在该目录用 `tempfile.NamedTemporaryFile` 创建小文件，写入、`flush`、`os.fsync`、读回并清掉探针。记录挂载类型和实际路径。共享盘可列目录甚至显示 `rw` 时，写入仍可能报 `ENOSPC`。

- Hub 的 `AGENTSDOCK_OCI_HOME`、`AGENTSDOCK_OSMO_HOME` 可列出按顺序尝试的持久 home。不同 OSMO pool 的 home 可通过 `AGENTSDOCK_OSMO_POOL_HOMES` 配置成空格分隔的 `<pool-glob>=<home>`。使用该目标实际挂载的 NFS 或 Lustre。
- 默认部署会探测已有安装及可写 home，每个目标使用独立的 `<home>/.agentsdock-server-<target>`。同一个 home 可以承载数个独立安装。每个 `state/` 同一时间只能有一个服务写入。
- 如果是换机且需要保留旧对话，先取得旧服务清单和备份，在选定目录完成恢复校验，再切换原入口。共享盘写满时可以用独立的节点本地目录临时上线，并明确记录本地数据的耐久性和回迁条件。[远端对话恢复流程](../recover-remote-chats/SKILL.md)

## 从 Hub 发起部署

可使用 **Manage Servers**，也可使用以下管理 API。示例函数使用 Bash、`curl` 和 `jq`。令 `HUB_URL` 指向本机 Hub 或已验证的 HTTPS Hub，并从这个 Hub 已授权的服务环境取得 `AGENTSDOCK_AGENT_TOKEN`。关闭 shell 跟踪，凭据只经标准输入交给 curl。

```bash
hub() {
  local path="$1"
  shift
  printf 'X-AgentsDock-Token: %s\n' "${AGENTSDOCK_AGENT_TOKEN:?}" |
    curl -fsS --connect-timeout 10 --max-time 90 --header @- \
      --header 'Content-Type: application/json' "$@" "${HUB_URL:?}$path"
}

hub /api/admin/remote-servers |
  jq '{running_job_id, servers: [.servers[] | {id,name,ssh_host,install_dir}]}'
```

按用户授权选择**一个**操作。示例中的 `TARGET` 含 `oci@` 或 `osmo@` 前缀。若现有 Hub 有正在进行的部署，跟踪其 `running_job_id` 到结束，再提交下一项。

| 操作 | API 和请求体 |
|---|---|
| 新增目标 | `POST /api/admin/remote-servers/deploy`，传 `ssh_host`、显示用的 `name`，按需传 `install_dir`。默认 `port=0` 会沿用已有安装的端口或选空闲端口。 |
| 同一目标重新部署 | `POST /api/admin/remote-servers/<remote_id>/redeploy`。先查看该 ID 的 `/status` 和 `deploy_waits`。强制中断正在运行的对话需要单独授权。 |
| 原入口换目标或安装目录 | `PATCH /api/admin/remote-servers/<remote_id>`，传新的 `ssh_host` 和已验证的 `install_dir`。保留原 `remote_id`、显示名称和客户端入口。移动入口本身不会迁移历史或释放旧集群。 |

新建示例中，按实际目标选择 `TARGET="oci@$SKY_CLUSTER"` 或 `TARGET="osmo@$WORKFLOW"`。

```bash
payload=$(jq -nc --arg h "$TARGET" --arg n "$DISPLAY_NAME" '{ssh_host:$h,name:$n}')
job=$(hub /api/admin/remote-servers/deploy -X POST --data-binary "$payload" | jq -er .job_id)
hub "/api/admin/remote-servers/deploy/$job" | jq '{phase,done,error,cli_failures,id:.server.id}'
```

保存返回的 job ID 并轮询同一个 ID，直到 `done=true`。检查 `error`、`cli_failures` 及所需后端。提交超时先从 Hub 查询已有任务。Hub 会探测目标、上传运行时、启动服务并维护 SSH 隧道，详情见该 job 的阶段日志。

## 验收客户端入口

```bash
hub "/api/admin/remote-servers/$REMOTE_ID/status" | jq '{tunnel:.tunnel.state, health:(.health != null)}'
hub "/api/remote/$REMOTE_ID/api/health" | jq '{server_identity,server_version}'
hub "/api/remote/$REMOTE_ID/api/sessions?summary=true" | jq 'if type=="array" then length else (.sessions|length) end'
```

核对目标主机、安装目录、持久挂载、部署结果和所需 provider。新装空服务的会话列表可以为空。已有服务要经同一入口打开一个预期的会话并读到历史。若隧道显示 connected 而代理返回 502，在 **head 或 lead 容器** 内查实际监听端口、安装目录的 `logs/server.log` 和写盘错误。核实旧计算任务的状态后，按用户指示处理旧机器。

以已安装 Hub 的 `/openapi.json` 核对接口版本。仓库实现入口为 `ssh_route`、`osmo_lead_task`、`RemoteServerManager._deploy` 和 `register_remote_server_routes`。[远端管理实现](../../../server/remote_servers.py) · [安装目录探测](../../../server/remote_probe.sh) · [远端启动流程](../../../server/remote_bootstrap.sh)
