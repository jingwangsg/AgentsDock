---
name: nightwatch
description: 每 20 分钟巡检 AgentsDock Hub、全部已登记的远端及其计算作业。适用于节点故障、抢占、GPU 不足、原会话和 Ray 训练的持续恢复，以及维护可接手的恢复 notebook。
---

# Nightwatch

在持有 AgentsDock Hub、GEAR 和 OSMO 正常登录环境的管理机运行。用户开启巡检后，用该 Hub 上一个持久的 AgentsDock Job 每 1,200 秒执行一次。本机 Hub 和注册表中所有远端都在清单内，包括隐藏服务器。监控范围随注册表更新；用户移除、停用或主动取消的资源要记入 notebook 的停用记录。一个不可达入口不能阻塞其他入口巡检。

## 每轮从这里开始

首次启用时，在 Hub 私有 notebook 写入 `policy.json` 的 `sky_owner.user_name`、`sky_owner.user_hash`，用已认证用户和自有对象的调度记录核实；未登记身份的资源仅观测。新部署使用 `~/WORKSPACE/gr00t/.venv/bin/python` 或设置 `NIGHTWATCH_GEAR_PYTHON` 为已登录的 GEAR 解释器。

在 AgentsDock checkout 执行以下命令。调度角色负责到最后一步处理发现的异常。

```bash
skill=.claude/skills/nightwatch
server/.venv/bin/python "$skill/scripts/scan.py" --repo "$PWD"
python3 "$skill/scripts/journal.py" open
python3 "$skill/scripts/journal.py" unreviewed
python3 "$skill/scripts/interrupted.py"
server/.venv/bin/python "$skill/scripts/fabric.py"
~/WORKSPACE/gr00t/.venv/bin/python "$skill/scripts/capture_recipes.py"
```

在自有 OCI GB300 用户 Ray 上，`fabric.py` 复用 GEAR 每个节点的只读 sysfs/GID 检查，使用 0 CPU、0 GPU 资源请求。结果按 round 存到 `fabric/`；有异常样本时复测并映射到具体物理节点。

扫描读取真实 Hub 路由、全部原对话及当前活动 run、每个 SSH 目标的用户 Ray dashboard、Sky 作业的调度记录和物理节点健康状态，以及 OSMO workflow 的 task 状态。用户 Ray 的常用端口是 8265，非标准端口按原 profile 在私有 `targets.json` 设置 `ray_port`。发现新 pool、非 SSH 路由、探针缺失或 Sky managed job 的临时 head 时，使用 GEAR 的对应后端查询补齐；记录未知项并保留最后一次成功的观测。

- 打开最新 round 及每个 profile 的 `previous` 指针。复核当前节点数、节点与 GPU 数量是否满足**每条在训作业**的 world size、GPU 型号、placement group、RDMA/拓扑和共享盘。正在训练时 GPU free 为零通常是正常的。多作业共用一个 Ray 时按各自的节点集合核对；alive 集合、实际训练进度和集合通信证据决定是否需要恢复。
- 每轮核对当前训练的 checkpoint、最近持久化 optimizer step、日志时间和现有监控登记。发生 membership 缩减、GPU Xid、RoCE/GID、NCCL watchdog、反复 setup 或进度停滞时，从原节点或可访问同一控制面的授权 sibling 再取一次独立证据。OCI 可用 GEAR 的 `oci_roce_gid_check.py` 检查各节点。把坏节点落实到物理 `nodeName`；只对被证实影响训练的节点设置作业级排除。
- 先分清 Hub/VPN/Sky 控制面故障、SSH 路由过期、远端进程未启动、整组重建、计算资源真的消失。健康接口、原 server identity、原会话回读和调度器需要交叉核对。多个入口一起掉线时，先测一个独立入口和集群内本地服务。现有 Ray 训练仍在推进时，优先恢复管理链路。
- 时间窗口内新出现的 `recovered_after_restart` 终止事件也要检查；一个会话可能在两次巡检之间开始并被中断。上轮没有活动快照时，使用事故窗口内的原始 `turn_started`、停止原因、服务实例变更和原 run ID 建立证据。首轮登记不把历史停止的任务全部启动。

## 恢复动作

先在 `incidents/` 写入现场、影响对象、已有恢复者和下一步。使用同一 resource key 对同一对象串行操作。资源锁名统一使用 `allocation:<remote_id>`、`chat:<server_identity>:<session_id>`、`train:<原输出路径或实验ID>`、`blocker:<workspace>:<不可变作业ID>`。调用平台前先 claim，再把 RPC 的请求 ID 写入 ledger。响应丢失或 agent 换手后，先按原 intent 查询平台和 notebook；仅在证明上一动作未生效、或已终止且原因已修复时才发起下一次。

```bash
python3 "$skill/scripts/journal.py" claim "$resource" "$key" "$evidence"
python3 "$skill/scripts/journal.py" record "$key" submitted "$receipt"
python3 "$skill/scripts/journal.py" record "$key" verified "$verification"
```

1. **计算资源。** 核对原所有者、workspace、不可变的 cluster hash / workflow 与 request ID、当前同名对象、仍在运行的训练和 checkpoint。存在原生重试、恢复者或已获批的替代申请时接管其回执。确需替换时使用原作业的节点数、每节点 GPU/CPU/RAM、镜像、NFS/Lustre、源码、拓扑和用户指定的排除项。Sky persistent cluster、Sky managed job、OSMO 分别用 GEAR 对应的作用域命令。普通工作站只恢复原主机服务/连接。切换前保住原状态及新写入，先让健康工作完成必要 checkpoint。
2. **优先级和抢占。** 新提交的计算作业在 notebook 登记为 `emergency`。提交前读该 pool 的实际最高可用优先级，提交后核对平台生效的 class/数值。若无此 class，使用该平台允许的最高对应等级，并记录实际值。对**他人的阻塞作业**，GEAR/Kueue 先查该 context 的 `GET /plugins/api/kueue/preemption_events`，明确我方在事件中是 victim 还是 preemptor，再与当前 node-workloads/placement 对账。把我方先前有效分配/预留、抢占事件或带时间的所有权变更、对方准确作业 ID 和当前阻塞同一资源的证据串起来。确认平台/池的回收规则允许当前身份取消它、没有适用的保护例外后，直接取消该精确作业，核对 terminal、资源释放和我方重新获配。遵循 notebook 中注明了原授权和适用范围的保护例外。普通占用、排队优先级、名称相似或单次 `Insufficient GPU` 各自都不能证明抢占。权限或证据不足时记录阻塞者、可用替代节点和下一步；让调度器按优先级处理，或在自己的申请中避开该节点。
3. **原会话。** 按同 checkout 的 [恢复远端会话](../recover-remote-chats/SKILL.md) 和 [部署集群服务](../deploy-cluster-server/SKILL.md) 流程恢复所有会话的可访问性，包括归档会话；保留 Hub `remote_id`、服务器身份、会话 ID、provider 的原生 ID、账号、cwd、历史与附件。一次只保留一个状态写入者。通过原客户端入口核验每个会话，并区分「可打开」「已开始续跑」「已有新进度」。Sky 更换 pod 时使用已验证的稳定 head 服务名，运行时和 provider 配置放在持久卷上。
4. **续跑中断的会话。** 已部署支持版本且由所有者设置 `AGENTSDOCK_RESUME_INTERRUPTED_TURNS=1` 的原 AgentsServer，会在启动队列恢复后自行检查中断轮次。扫描用 health 的 `local_interrupted_turn_resume_v1` 识别该能力。对于 `local_resume_enrolled=true` 的中断，先对账原服务；`turn_started` 的 `resumed_from_run_id`、`resumed_from_seq` 和同一新 run 的工具/助手事件可确认实际续跑。原服务等待原生记录或处理资源时，保留同一 intent，避免并发唤醒。旧版本已经终止的轮次继续按原路由流程处理。先确认原 run 因此次故障中断、原任务未完成。重读原会话尾部、原生绑定、代理队列和新的 `turn_started`。尊重人工停止、暂停、待用户输入、已结束或已归档，以及独立继续工作的外部作业。对已获授权的目标，使用原会话的恢复功能，或本次定时任务获授的 AgentsDock Chats `send` 路由，在原上下文说明从哪次中断继续并先核对已提交的外部操作。同一次运行可将 `interrupted.py <round>` 留下的事故候选作为起点，再查实时状态。每个原 server identity / session / run 只触发一次，取得接收回执，并核对新 run 和后续工具或助手事件。缺少逐会话路由或原生恢复入口时，记录为 awaiting_route，向用户给出精确目标以便在 Jobs 编辑器授权。不要向已恢复但原先空闲的聊天发送“继续”，也不要把旧 prompt 当作新的用户输入重放。Nightwatch 自己和已由原生调度器接管的任务避免递归唤醒。
5. **Ray 训练。** 用户已授权恢复因集群故障中断的在训任务。通过原 launcher 和实验记录区分训练、评测与独立服务，按各自的已登记意图处理。按 GEAR 的 `references/training_recovery_verification.md` 复核原提交者、工作目录、源码/配置、成员和输出 lineage。与专门负责该训练的恢复进程共享唯一提交者；先查旧 Ray job、同输出目录的活跃写入、已有替代 submission 和监控记录。取该训练最近一个**写完且可读的完整 checkpoint**，核对分片、optimizer、scheduler、RNG、dataloader 与资源形状。确认存储和需要的通信健康，使用原 launcher、实验/W&B 身份、输出目录和新的确定性 submission ID 续交。验证实际 restore step 及后续 optimizer steps、指标和最新 checkpoint，写回既有监控。Pending、已提交、已加载权重和恢复训练成功分别记录。新失败、无完整 checkpoint 或原实验有多种不等价的恢复方式时保留现场；不擅自重置权重或从头跑。

## 持久 notebook

Hub 管理机的 `~/.agentsdock/nightwatch/` 权限为 0700，独立于被替换的 GPU head。每轮开头先读 `NOTEBOOK.md`、`index.json`、尚未关闭的 incident 和 ledger；交接时在相同位置追加结论。

| 位置 | 恢复所需的内容 |
| --- | --- |
| `rounds/*.json.gz`、`index.json` | 实际注册表和稳定 profile ID、每层最后成功的 round、原 server/instance、聊天和 native ID、故障前活跃 run、Ray session 和每个 submission、物理节点、GPU 与调度条件。断线结果单独保存。 |
| `recipes/<profile>/` | Sky/OSMO 原始提交和不可变产物引用、镜像、资源、拓扑、挂载、优先级与排除项。Ray 按逻辑训练登记完整 launcher / manifest 路径、git SHA、输出和 W&B、checkpoint 格式及校验、动作负责人。Ray 的临时 `gcs://` 包在 head 丢失时可能消失，应趁健康时在已授权的持久卷保留可校验的源码/工作目录。保留凭据的来源名称；secret 值通过原凭据源绑定。 |
| `incidents/`、`actions.sqlite3` | 事故窗口、精确对象与故障证据、当时在跑的对话/训练、intent、平台回执、已执行动作、下一轮应核对的对象，以及原入口、原历史、实际训练进度的验收。用户主动停止和 superseded 关系也写在这里。 |

## 启用与复核

在 Hub 的 AgentsDock Jobs 先 list/get；复用唯一命名 `nightwatch` 的任务。用独立运行上下文每 1,200 秒循环，提示词写明 checkout、skill 位置及本 notebook。先实际验证目标是否能被调度器持久授权。当前版本的 Job 编辑器支持同服务器目标；交互中可见的跨服务器路由未必可登记给定时任务。需要发恢复指令的受支持对话，通过 Jobs 的 `--chat-route` 或用户的任务编辑器绑定 exact target；随 cron 启动的 agent 只继承该 job 的授权。用 Jobs get/runs 回读 enabled、间隔、next run 和真实运行回执，并核对 notebook 出现对应新 round。Hub 关机或休眠期间由恢复后的首轮对账。检视 `unreviewed` 给出的所有轮次（包括进程上次中断前落盘的轮次）；处理完或将未完成动作及下一步持久交接后才执行 `journal.py reviewed <round>`。每轮输出当前可用量、实际恢复进展和仍需关注的异常；健康巡检留在 notebook。
