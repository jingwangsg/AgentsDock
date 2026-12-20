---
name: redeploy
description: 在 AgentsDock 的 Local Hub 上执行 Server Config 的 Update & redeploy all，覆盖全部注册的受管 Server，向本次重启中断的原会话发送 Continue。适用于用户明确要求全量重新部署并恢复会话，或查询这次 Redeploy 的结果。
---

# Redeploy

在运行 Local Hub 的 Mac 上，以服务用户执行。以下命令使用用户级安装路径。若技能安装在项目内，使用本文件所在目录下的 `scripts/redeploy.py`。脚本从 `~/.config/agentsdock-local/env` 读取配置，只连接本机 Hub。

**部署中断后收到 Continue 或 Go on 时，直接查结果，不能再次启动部署。** 查询结果也用这条命令。

```sh
python3 ~/.agents/skills/redeploy/scripts/redeploy.py status
```

## 发起一次部署

先只读预览本地 Hub 和注册列表，包含隐藏 Server。检查快照里的错误。无法读取快照的会话无法自动恢复，先说明受影响范围。

```sh
python3 ~/.agents/skills/redeploy/scripts/redeploy.py plan
```

仅在用户明确要求现在执行全量部署并恢复会话时启动。直接调用 `/redeploy` 即表示执行。开发、安装、预览和查询请求只做相应操作。启动前在发起会话说明将更新 CLI、重启 Hub 和受管 Server、恢复中断的会话，并注明重启后只查 `status`。

```sh
python3 ~/.agents/skills/redeploy/scripts/redeploy.py start
```

每次授权只执行一次。独立的 launchd 任务会跟踪同一个部署编号。脚本核对原服务、重启实例、原生会话和中断的轮次，向原会话发送一条普通的 `Continue`。正常完成、用户停止、等待输入、已恢复或有排队消息的会话会跳过。不要重放旧提示、复制会话或替用户确认跨聊天消息。

## 汇报结果

`status` 读取 `~/.agentsdock/redeploy/latest.json`。若仍在运行，等同一任务结束。报告部署编号、每台服务的重启和错误情况、收到新运行编号的会话数，列出跳过和未确认的原会话及原因。新运行编号只证明服务已接受继续请求。按钮不部署的 loopback 条目单列。

遇到超时、回执丢失或部分失败，核对同一部署任务和原会话最新状态，避免重复部署或补发。不要打印凭据或会话正文。
