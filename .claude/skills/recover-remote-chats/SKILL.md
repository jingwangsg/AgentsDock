---
name: recover-remote-chats
description: 在 AgentsDock 远端入口离线、集群换机或共享盘写满后恢复原对话和原生 provider 会话。用于找回历史、保留原 profile、核验重放的消息，并处理掉线时中断的轮次。
---

# 恢复远端对话

这套流程让客户端从已有事件日志重新呈现对话。恢复结束时报告哪些原对话可读、后续写入落在哪里，以及哪些中断的任务已开始续跑。

## 1. 定位旧状态

从用户选中的每个入口取得原 `remote_id`、`ssh_host`、`install_dir` 和服务器身份。分别检查 Hub 到目标的 SSH、目标本机的 AgentsServer 健康接口、客户端走的 `/api/remote/<remote_id>/api/health`。若底层是集群，另查实际 head、worker 和正在运行的计算任务。遇到一组入口同时离线，还要检查 Hub 的网络及它们共用的存储。

在旧安装的 `env` 中只读取所需路径，确认实际 `AGENTSDOCK_STATE_DIR`、工作目录和 provider 的 HOME。宿主已失效但共享盘可读时，可从挂载同一存储的授权节点读取。核对挂载、剩余容量，并以运行服务的账号实际创建小文件、写入、fsync、读回。保护仍在工作的计算任务，单独确认旧集群的处置范围。

## 2. 为每个入口建立可恢复的快照

- 从 `sessions.json` 枚举**全部**对话，含归档项。记录 AgentsDock 的内部 ID、原生 provider 会话 ID、backend、cwd 和归档状态。保留 `server-identity`。即使在一个共享 HOME 下，不同安装也要分开备份和恢复。
- 以一致时间点保存整个旧 `state/`。包括注册表、每个 `sessions/<id>/events.jsonl`、附件 `files/`、Canvas、代码差异、群聊/侧聊及其数据库。活跃写者要先安全停写或使用一致快照。SQLite 有 WAL 时使用 SQLite backup 或关库后的完整副本。日志很大时可先抢救注册表、身份和事件日志，再补齐附件与关联状态。索引缺失时仍可按原日志核验。独立备份保存在有空间、权限受限的持久介质。
- 保留原生续聊依赖。按注册表的 cwd、原生 ID 和实际服务环境定位 Claude 的 `.claude/projects/<project>/<id>.jsonl`、Codex 的 rollout 和 `CODEX_SQLITE_HOME`（如已设置），以及 Cursor 的 `chats/<md5(cwd)>/<id>/store.db` 与关联记录。核对其他实际使用的后端。共享 HOME 仍可用时可以复用。HOME 改到本地盘时为对应会话准备可写副本，走 Hub 的正常认证流程。若向本地 HOME 复制了 `.claude/settings.json` 或 `.cursor/hooks.json`，**必须一并把其中 `hooks` 与 `statusLine` 引用的脚本目录（如 `.claude/hooks/`、`.claude/scripts/`）复制到本地盘**，避免缺失 `PreToolUse` 脚本时 `python3` 以退出码 `2` 阻断 Claude Code 和 Cursor CLI 的全部 Shell/Bash 工具调用；`skills/`、`agents/`、`commands/` 等大目录可按需软链回共享盘。单独导入 provider transcript 会创建新的 AgentsDock 会话，适用于仅剩原生历史时的降级恢复。[Cursor 原生历史说明](../../../server/docs/CURSOR_LOCAL_IMPORT.md)

从仓库根目录调用下方只读工具（Python 3.9+）。`STATE` 是旧状态目录或它的一致只读挂载，`BACKUP_STATE` 和 `STAGED_STATE` 是实际备份与待启用副本。创建清单不会备份数据。空间不足时，可以流式把备份传到可信机器，在那里读取归档并校验。

```bash
umask 077
audit=.claude/skills/recover-remote-chats/scripts/history_manifest.py
python3 "$audit" capture "$STATE" > "$MANIFEST.tmp" && mv "$MANIFEST.tmp" "$MANIFEST"
python3 "$audit" verify "$BACKUP_STATE" "$MANIFEST"
python3 "$audit" verify "$STAGED_STATE" "$MANIFEST"
```

例如，在能同时读取停写源和写入持久备份盘的主机，先用 `install -d -m 700 "$BACKUP_STATE"` 创建该 profile 专用的空目录，再执行 `rsync -a --exclude=/.server-process.lock --exclude=/.remote-deploy.lock -- "$STATE/" "$BACKUP_STATE/"`。在目标用同样方式将已验证的备份复制到独立的暂存目录，随后执行上面的 `verify`。跨主机传输可以采用受保护的 SSH 通道，原卷写满时将 tar 输出直接写到接收端。

工具核对原 ID、关键注册表字段、服务器身份（源文件存在时），并逐字节校验原长度内事件日志的 SHA-256。恢复后允许追加新事件。遇到原始日志短读、缺失或摘要变化，保留两个副本并定位差异。历史文本和 token 都无需打印。

## 3. 在原 profile 上切换

优先使用已经实测可写的持久安装目录。只有一个实例可以写同一份状态。若原共享盘满，先留下独立持久备份，再在新 head 的私有本地目录放入已校验的状态，确认磁盘和 provider HOME 可写。明确告知用户临时本地写入会随节点回收。持久盘恢复后，用包含切换以来**新增事件**的一致快照回迁，复核校验结果再停用临时实例。

新目录里的事件日志和注册表就绪后，对已有 `remote_id` 调用 `PATCH /api/admin/remote-servers/<remote_id>`，显式传目标 `ssh_host` 和已准备好的 `install_dir`。在返回的部署 job 上等待 `done` 并检查错误。这样原客户端入口、深链接和会话 ID 都能继续使用。旧服务仍可运行且使用原共享目录时，交接前要确认它已释放写入权。[部署与 Hub API 示例](../deploy-cluster-server/SKILL.md)

```bash
# hub 使用部署 skill 中的认证函数。INSTALL_DIR 是包含已校验 state/ 的安装目录。
payload=$(jq -nc --arg h "$TARGET" --arg d "$INSTALL_DIR" '{ssh_host:$h,install_dir:$d}')
receipt=$(hub "/api/admin/remote-servers/$REMOTE_ID" -X PATCH --data-binary "$payload")
jq -e --arg id "$REMOTE_ID" '.server.id == $id' <<<"$receipt"
job=$(jq -r '.job_id // empty' <<<"$receipt")
if [[ -n "$job" ]]; then
  hub "/api/admin/remote-servers/deploy/$job" | jq '{phase,done,error,cli_failures}'
fi
```

## 4. 从用户的入口验收

1. 经 `/api/remote/<remote_id>/api/health` 核对身份，再读同一前缀的 `/api/sessions?summary=true`。逐项匹配清单中的 ID、标题、归档状态、backend 和 cwd。
2. 对清单里的**每一个** ID 打开 `/api/sessions/<id>?tail=true&limit=3`。从备份选一个早期和一个近期的用户或助手事件，用 `?after=<seq-1>&limit=4` 回读，比较事件 ID、序号与客户端可见正文，必要时在内存中计算摘要。服务端可能过滤内部事件，也可能追加恢复事件。原始日志用字节前缀验，客户端用真实消息验。
3. 核对附件和 Canvas 的引用与内容，抽查实际使用的 provider 可以从原会话 ID 和原 cwd 继续，并核实实际 `HOME` 下 `.claude/settings.json`、`.cursor/hooks.json` 引用的 `PreToolUse` hook 脚本全部存在且在无害 Shell/Bash 探测下退出码为 `0`（避免恢复后历史可读但工具被 hook 阻断）。记录原会话数、可打开数、缺失项以及持久性。SSH、监听端口或空白的新聊天都不足以验收旧历史。

## 5. 续跑中断的任务

读取每个会话尾部的 `turn_finished`、`turn_stopped`、`recovered_after_restart` 和 `queued_turns`。服务重启会把遗留运行标记为中断，已接受的输入不会自动重发。从中断处按事件序号往后读。若已有新的 `turn_started`，用它的 `run_id` 核对后续工具或助手输出，将该会话记为已续跑。对剩余会话核对已有队列及外部作业、提交记录和检查点，避免重复提交、发送或删除。

对用户要求继续且确实未完成的轮次，使用原对话和原生会话上下文。从同一对话客户端继续，或使用本次运行获准的 AgentsDock Chats 路由发续跑指令。缺少目标路由时，请用户在当前消息中 `@` 选中对应对话。保留投递回执，并在目标历史里观察新的运行已开始。只看到已投递或可打开时，按该状态报告。将已经完成、已归档、已续跑和仍待触发的会话分别计数。[重启时的轮次处理](../../../server/agent_server.py)
