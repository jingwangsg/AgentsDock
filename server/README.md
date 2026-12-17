# AgentsServer

![AgentsDock in action](assets/agentsdock-preview.png)

**AgentsServer is the self-hosted execution backend for
[AgentsDock](https://agentsdock.net).** AgentsDock provides
the polished desktop and mobile chat experience; AgentsServer runs on the
machine that owns your workspaces and agent CLI installations.
Together they provide persistent agent chats without routing private project
files through a third-party chat service.

The desktop and mobile client is also open source:
[ZhengyiLuo/AgentsDock](https://github.com/ZhengyiLuo/AgentsDock).

## Features

- Run agent chats from desktop and mobile, with persistent history.
- Work with files, images, videos, scheduled jobs, and persistent terminals.
- Use Claude Code, Codex, Cursor, or OpenCode where supported by your server
  release, client, and installed CLI.
- Run independent servers on the same machine.

## Get started

Use a Linux or Apple silicon macOS host with
[`uv`](https://docs.astral.sh/uv/getting-started/installation/) installed.
Install and authenticate the agent CLI you want to use on that host.
`tmux` is optional for terminal access and managed updates.

AgentsDock desktop can guide you through **Set up AgentsServer**. To install
from this repository instead:

```bash
git clone https://github.com/ZhengyiLuo/AgentsDock.git
cd AgentsDock/server
./install.sh
```

The installer starts the default server, normally on port **7850**, and prints
its URL and access token. Add that URL/token pair in AgentsDock. To show the token
again without restarting:

```bash
./install.sh --show-token
```

For access from another network, connect the server and your device through
Tailscale. Keep access tokens private and do not expose the agent port directly
to the public internet. See the [setup guide](https://agentsdock.net/setup.html)
for detailed instructions.

### Memory at launch

New agent turns require **2 GiB (2048 MiB) of available server RAM** by default;
scheduled jobs require **4 GiB (4096 MiB)**. This is a launch check, not total RAM or a
guarantee that every workload will fit. Low-memory errors show the available
amount, required minimum, and recovery advice. See [memory settings](docs/MEMORY_ADMISSION.md)
for operator overrides.

## Multiple servers on one machine

Add a separate server without replacing your original/default server:

```bash
# Create a server with an automatic name and free port
./instances.sh new

# Or choose its name and port
./instances.sh new --name work --port 7851

# List all servers and their connection URLs
./instances.sh list

# Uninstall one server (replace work with its name)
./uninstall.sh --instance work
```

Uninstall asks for confirmation and preserves history by default. Bare
`./uninstall.sh` selects all servers; use `--instance` to select just one.

Named instances retain separate legacy service units. The default server keeps
the current split service lifecycle; `--execution-mode split` is rejected for
named instances to avoid taking over the default gateway.

## Managed local SSH forwards

Managed SSH tunnels and standalone forwards report a connection only after OpenSSH creates the requested local listener. The supervisor abandons an SSH process that has not opened the port within 70 seconds. Managed server tunnels retry after 0.25, 0.5, 1 and then 2 seconds. Standalone forwards retry after two seconds, with repeated failures backing off to ten seconds. A listening tunnel still needs a working remote service. Restarting the manager preserves a saved port while old connections are in `TIME_WAIT` and moves it if another listener holds it.

The SSH forward service (`ssh_forward_service.py`) reads a private `<state-dir>/ssh-forwards.json` registry at startup. Each entry names an SSH host, local and remote ports, an IPv4-only or dual-loopback bind, and an optional CA bundle path. Forwards to SSH port 22 also probe the forwarded channel and maintain a local ControlMaster for clients such as Zed. Run the service under a user service manager so it restarts after a crash or login. The SSH host may also be `oci@<sky-cluster>`, `aws@<sky-cluster>` or `osmo@<workflow>`, resolved as for remote servers; `oci@` and `aws@` set Sky's CA bundle themselves. For remote-server deploys to these hosts, `AGENTSDOCK_OCI_HOME` and `AGENTSDOCK_OSMO_HOME` in the hub's environment name the cluster's persistent home; a deploy that keeps the default install directory then installs to `<home>/.agentsdock-server-<cluster or workflow>`, which outlives the cluster container. Clusters on different sites mount different storage (a SkyPilot cluster on GCP has no OCI Lustre), so either variable may list several homes, space-separated: the deploy takes the first that already holds the target's install, else the first the ssh user can write on the host. When none qualifies, the deploy searches the host's NFS and Lustre mounts for a directory named like the first home's last path component (normally the user name) that the ssh user can write, as `<mount>/<name>` or `<mount>/<dir>/<name>`: the first that holds the target's install, else the first that holds a Claude or Codex login, else the first. The server runs with that directory as HOME, and the deploy log names the install directory inside it; a directory that is already another remote's install is refused. Without such a directory the deploy uses the first home, whose creation then fails with the host's error. Changing a remote's SSH host lets its deploy choose the same way. OSMO pools can mount different storage: `AGENTSDOCK_OSMO_POOL_HOMES` (space-separated `<pool glob>=<home>` entries, first match wins, for example `gpu-a-*=/mnt/shared/me`) gives the workflows of matching pools that home instead; the hub reads a workflow's pool from `osmo workflow query`. A workflow that already has an install under `AGENTSDOCK_OSMO_HOME` keeps it, and its chats, unless its pool's home holds an install too. Each target gets its own install, so chats never mix between clusters and two servers never share one state directory; the Codex login in the home stays shared. `AGENTSDOCK_OCI_TUNNEL_SSH_ARGS` adds ssh arguments to the long-lived tunnel of `oci@` servers only, for example a `-R` reverse forward to a git server that only the hub's machine can reach. For each `-R <port>:<host>:<hostport>` there, the tunnel also points git on the host at the forward (`url.ssh://git@127.0.0.1:<port>/.insteadOf ssh://git@<host>:<hostport>/` in the server HOME's global git config) every time it connects, so repository URLs stay unchanged and a new cluster or home needs no setup. When direct TCP from the hub machine to the SkyPilot API server is blocked, set `AGENTSDOCK_SKY_PROXY_JUMP` to a reachable SSH jump host: `oci@` websocket proxies (`sky_ws_proxy.py`) and `sky` CLI calls still try direct TCP first and fall back to tunneling only the SkyPilot API endpoint's TCP connection through `ssh -W` on that jump host while keeping TLS verification, Sky auth, and SSH keys on the hub.

An `aws@<sky-cluster>` host is reached through the AWS SSM ProxyCommand of the cluster's Sky ssh entry, which needs AWS credentials. The hub needs no AWS keys of its own: it runs a short `sky exec` job on the cluster that mints a one-hour STS session with the cluster's keys and prints it encrypted with a key passed as a Sky secret. The hub keeps the session in `~/.aws/agentsdock-<cluster>.credentials` (mode 0600) and runs the job again when a connection starts within thirty minutes of the session's end; a job that failed is repeated after two minutes at the earliest. The hub's machine needs the `aws` CLI and its `session-manager-plugin`. An SSM session whose ssh client ended without closing the connection (a stopped hub) stays open on the cluster until SSM's idle timeout (about 20 minutes when measured).

A long-lived Claude token (from `claude setup-token`) in the hub's `CLAUDE_CODE_OAUTH_TOKEN` authenticates the hub's own Claude chats and is written into every remote install's env under the same name whenever the hub deploys it. It travels at the head of the bootstrap script on ssh stdin, never in argv or logs; a new or changed token restarts that server. A shared token avoids the logouts that OAuth refresh rotation causes when several hosts share one home.

After the hub next deploys a managed remote, ordinary Codex and Cursor chats use the hub user's native CLI logins. Sign in with `codex login` and `cursor-agent login` on the hub. The remote still runs its own CLI in its own workspace. It requests an access token over the hub's SSH connection. The hub owns renewal. For Cursor, the remote keeps its latest unexpired hub JWT in memory (never on disk) so turns, retries, and wakes keep working if the hub disconnects; an explicit hub denial clears that cache, and an unavailable login or expired token still prevents delegated work. Standalone servers keep their local sign-in, and explicitly configured custom Codex endpoints keep their own credentials.

A deploy over an install whose server is running stops that server before it replaces the source (`remote_deploy_drain.py`, run by the bootstrap). It first closes admission of new work and checks that the process it signals is the one that owns this install's state. A deploy the user confirmed stops the server while work runs: the apps' Redeploy and Update & redeploy all send `force: true` after their "running chats will stop" question, and the hub passes it to the bootstrap. The stopping server ends its running turns as stopped (`turn_finished` with `stopped: true`, `reason: "server_shutdown"`); in two measurements with running Claude turns it exited 15 s and 22 s after the signal. The deploy waits up to 130 s for that exit, which covers the server's own graceful shutdown budget of 125 s. A server that has not exited by then is ended with SIGKILL, as the server's own restart does after that budget, and the deploy goes on: a deploy that signaled the server ends with a running server. The setup log gets the line "The server did not stop within 130 s and was ended". This applies to a confirmed deploy and to the stop of an idle server, and also ends a server configured with the largest uvicorn window (a 165 s budget) at 130 s. The signal goes to the process the deploy verified before its first signal. The start that follows closes the turns the killed server left without an end as interrupted and reaps a Codex app-server it left running; session list writes that server had not flushed are lost. A process whose state lock is still held 20 s after SIGKILL fails the deploy with "The server process could not be stopped". A server that exits by itself at the end of the wait is not signaled again, and the deploy goes on. A deploy without `force` (a request from an app older than the field, a redeploy that found nothing running, a move, an add over an existing install) waits for the running work, with a "Waiting for running work before redeploy" line every 5 s, and deploys once the server is idle. The apps ask their question exactly when the deploy would wait: the hub applies the drain's own test (`busy` in `remote_deploy_drain.py`) to the server's health, in the check before update-all and as `deploy_waits` in `GET /api/admin/remote-servers/<id>/status`. So a server with no running chat but with background agents, shells or queued messages is asked about too; update-all lists it with `running: 0`. For a server whose health has no such counts, the running chats decide. Work can outlast any wait (a goal, a background task), so after 10 minutes the deploy ends with "Running work did not finish within 10 minutes; this server was not redeployed." and the running server stays as it is. Update & redeploy all reports that server in its error and goes on to the next server, the hub's CLIs and the hub restart.

The hub runs one deploy or update-all job at a time. While one runs, `GET /api/admin/remote-servers` carries its id as `running_job_id` (null otherwise), and `GET /api/admin/remote-servers/deploy/<id>` returns its log. The apps read it when their server list opens, so a job started on another device, or before the app restarted, shows there with its latest line instead of an idle Update & redeploy all button.

Update & redeploy all is one job (`POST /api/admin/remote-servers/update-all`). With `hub_first: true` in the request the hub restarts first. The job asks whether launchd runs this hub, writes a record to `<state-dir>/update-all.json` (mode 0600; the job id, `force`, the time the restart was asked for, each finished server's failures and the log so far, no token), waits 5 s and then asks launchd for the restart; the process launchd starts goes on with the job under the same id. A client that polls `deploy/<id>` or reads `running_job_id` therefore follows one job across the restart; the restart lines have the phase `hub-restart`. A cancel during the 5 s ends the job without a restart; after them the restart cannot be called back, and the cancelled job says so. The new process redeploys the remotes and updates the hub's CLIs beside them, so the restart comes right after the user's confirmation and the hub's CLI updates add no time. Every line about one server carries `server` (the remote's id, or `hub`) and `label` (the hub's name for it, which the message starts with). A server's last line is "Finished." or "Failed: …" (phase `failed`), written as soon as it has ended together with its entry in the job's `results` (what failed, an empty list for nothing), so a client can mark that server while the others still run. The job's `error` names every server that failed, and a cancel ends all of them. A remote removed from the hub while the job runs keeps its entry in `results` and `error`; an app that no longer lists it has no row to show its failure on.

Remotes that can write the same home directory are redeployed one after another, redeploy and CLI updates both, because the CLIs and their installers work in `$HOME/.local` and only a lock inside one server process keeps two CLI updates apart. Two remotes are in one such group when they have the same SSH host, or when their installs have the same parent directory and that parent is a home: a cluster home the hub's environment names for the target, which a deploy uses as HOME for any install directly in it, or the parent of a directory named `.agentsdock-server-…` (a target's own directory, also one kept by a remote that was moved to another target, and one the probe's search found). A host with installs in two homes joins both, so a group is everything these links connect. All other remotes run at the same time. A remote that fails, cannot be reached or runs into one of its limits delays only the remotes after it in its own group. One storage that two hosts mount under different paths cannot be seen by the hub: such remotes run at the same time.

The hand-over to the new process follows these rules, so that a hub start never redeploys remotes nobody asked for. Only the process started after the restart redeploys the remotes: the one that asked for the restart waits to be stopped, and if it still runs after 190 s it fails the job. A new process goes on only when it began at most 190 s after the request: 5 s of delay, 165 s for the stopping process by its own bounds (uvicorn's wait for open connections, at most 60 s, and 20 shutdown phases of 5 s each, plus 5 s), 20 s for launchd and the interpreter. That time is taken when the new process begins, so loading its chats does not count against it. A second limit runs from the request to the moment the process is ready to go on: 300 s, the first limit and 110 s to load (one measured start of a hub with many chats took 40 s to that point). It keeps a start that hangs from redeploying, and with `force` from stopping chats, long after the user's confirmation. The apps repeat a request that got no answer for the same 300 s, so a job that goes on is one its app still follows; after that they say that the job may still be running, and find it through `running_job_id` when the server list is opened again. A record outside either limit ends as failed with "The hub came back too late (its new process started … s after the restart was asked for; the limit is 190 s), so the remote servers were not redeployed." or "… (it was ready … s after the restart was asked for; the limit is 300 s) …", and the remotes are left alone. Before its first deploy the new process marks the record, and no later start goes on with a marked record: a hub that stops in the middle of the redeploys ends the job at its next start with "The hub stopped while it was redeploying the remote servers. Start the update again to finish it." Only a hub reads the record (the SSH forward service does not), its fields are read strictly, and a record that cannot be read is ignored. A finished job stays readable after later restarts, until the next update-all.

A hub that launchd does not run cannot restart itself: it redeploys the remotes in the same process, and the job's error says that the hub was not restarted. When launchctl does not say whether it runs the hub (it is asked twice), the job ends with "launchctl did not say whether launchd runs this server (asked twice), so the hub was not restarted. No remote server was redeployed; start the update again." and `hub/restart` answers 503. After a yes launchctl is not asked that question again; the restart 5 s later uses the proven label. If launchd then cannot be asked for the restart, the hub's log says "the hub's restart was not asked for: …": a job that restarts first ends with that reason and without a redeploy; a job that restarts last, which had ended with its restart line, is corrected (`restarting` false, the reason in `error` and in the hub's result); and nothing stays refused for a restart that does not come. While a restart is on its way, from the request until the hub is gone, `hub/restart`, update-all and deploys answer 409 "The hub is about to restart; try again when it is back."; they are also refused while the job runs, in both processes. `remote_servers_v1.update_all_hub_first` in `/api/health` tells an app that the hub takes `hub_first`.

Without `hub_first` (Android up to 105 does not send it) the remotes are redeployed first, by the same groups, then the hub's CLIs update and the hub restarts last, 5 s after the job has ended. Such an app reads a hub that stops answering after a `restart` line as the end of the update, so that line stays the job's last one, and the restart of a hub-first job has a phase of its own: an app from before the field that follows a hub-first job another device started shows a connection error at the restart, not a finished update, and follows the job again when its server list is opened again.

Every deploy and redeploy of a managed remote ends with a CLI step. Once the new server answers, the hub asks it to update Claude Code, Codex and Cursor, and on a server that offers Gemini chats the Antigravity CLI, one after another, and the server installs a missing one with its official installer. Each CLI and its result is a line in the deploy's progress. A CLI that fails does not fail the deploy: the deploy's last progress line states it, the job's `cli_failures` lists it, the hub's log gets one line with it, and the apps show it on the server's row after "Deployed." or "Redeployed.". A deploy that fails before the server answers runs no CLI step. The step waits up to three minutes for one CLI. It ends early, with one line, at a CLI the server did not answer for in that time (the update continues on the server), when the connection to the server is down, and when the server is already running a CLI update. A cancel during the step leaves the server deployed.

For global npm installations of Codex on Unix, the Python server and Rust servers with Python 3 available compare the CLI version with the registry before updating. If the versions match, the updater leaves the shared package in place. If npm reports `ENOTEMPTY` while renaming that package, the updater moves only the reported old directory under a unique `.agentsdock-retired-*` directory beside the package and retries once. This preserves files still open on NFS. Rust servers without Python 3 continue to run the CLI's own updater directly.

### Antigravity CLI with NVIDIA Inference Hub

Gemini chats run Google's Antigravity CLI (`agy`). Install it from the server's runtime settings: the installer is Google's `https://antigravity.google/cli/install.sh`, which writes `~/.local/bin/agy`, and **Update CLI** runs `agy update`. The CLI also updates itself in the background. To use another installation, put `agy` on the server PATH or set `AGY_BIN` to its executable.

AgentsServer drives `agy acp --disable-telemetry`, the CLI's Agent Client Protocol server. Each process signs in with a per-run Gemini API key that only the server's loopback gateway accepts, so the user's own `agy` settings and Google sign-in are not used or changed. The gateway forwards model requests to NVIDIA Inference Hub; with `--disable-telemetry` a turn sends nothing to Google. The CLI still checks Google's update server for new versions. Google's Antigravity FAQ (antigravity.google/docs/faq) says wrapping `agy` in third-party applications is not supported under consumer plans and recommends an API key; AgentsServer uses one.

On the Hub, store the NVIDIA Inference Hub bearer in a file named `gemini-inference-key` beside the server's configuration `env`, owned by the service user with mode `0600`. A service-supplied `AGENTSDOCK_GEMINI_INFERENCE_KEY` also works. The model picker lists the models `agy models` offers with a Gemini API key that the Hub serves, with each model's thinking levels; the default is Gemini 4 Argon. In runtime settings, select **Recheck CLIs**, then create an **Antigravity** chat. A budget-exhausted diagnostic requires available budget in the credential's project.

New chats use **Full access** (`--dangerously-skip-permissions`). The chat's tool permission selector also offers the CLI's **Default**, **Accept edits** and **Plan** modes. In those modes an action the CLI would ask about is declined. Thoughts stream into the collapsed reasoning trace.

After deploying a managed remote, the CLI runs with its workspace, tools, skills and conversations on that host; a loopback gateway reached over the Hub's SSH connection supplies model access, and the NVIDIA bearer stays on the Hub. The Hub must be updated first: a remote refuses a Hub gateway without Antigravity support. A conversation lives in `~/.gemini/antigravity-cli/conversations/` on its server and continues there in its original workspace. Import Chat lists and replays conversations through the CLI. ACP has no fork or rewind, so editing an earlier turn continues a copy of the conversation cut before that turn, and a Canvas comment is answered in a copy that is deleted afterwards (`agy conversations clean`). A chat started with the earlier Gemini CLI integration, or one whose conversation was deleted from the CLI's store, continues in a new conversation that receives the chat's history as memory text.

The SSH forward registry is separate from `remote-servers.json`: a forwarded service is never treated as an AgentsServer install or started by its tunnel manager. When a remote cluster is recreated under another SSH host name, update that entry's host in the private registry and restart the SSH forward service. There is no admin API or desktop UI for these forwards yet.


### SSH deployments managed by the Rust hub

On Unix, set `AGENTSDOCK_SSH_WORKER_DIR` on the Rust hub to a private directory owned by its service account. The SSH worker runs the maintained Python server application from this directory’s deployment configuration. Set its `AGENTSDOCK_STATE_DIR` to that directory, give it the hub’s native admin token, and run `python -m uvicorn agent_server:app --uds "$AGENTSDOCK_STATE_DIR/manager.sock" --no-access-log` from the installed Python server source. The worker owns the remote registry and SSH tunnels. The Rust hub authenticates the desktop’s management requests and serves the remote data path through those tunnels.

When the local worker uses `~/.agentsdock/ssh-worker` and `AGENTSDOCK_RUST_HUB_URL` is set, it maintains `ssh <name>` for saved `oci@`, `aws@` and `osmo@` deployments with unique SSH-compatible names. Each alias gets a dedicated compressed OpenSSH connection. The worker starts it when the main route resolves, retries after disconnects, and restores it on startup. A rename or target change retires the previous alias. Removing the deployment stops its connection. Plain SSH hosts and earlier user control socket settings retain precedence.

The connection is separate from the Hub tunnels and the inner SkyPilot SSH hop. On OpenSSH versions supporting `Match command`, SFTP, SCP and rsync transfers open their own connections to avoid delaying terminal input. Check the interactive connection with `ssh -O check <name>`. Use `ssh -S none <name>` to open a separate session for other large transfers. A dropped shell still needs to be reopened.

For Rust targets, set `AGENTSDOCK_REMOTE_RUST_RELEASE_DIR` in the worker environment. Place the selected Linux release binary there as `agentsdock-server-rs-linux-x86_64` or `agentsdock-server-rs-linux-aarch64`. Deploy and Redeploy verify the SHA-256 digest, start a canary and check its identity and histories before replacing the service. The remote needs a working systemd user manager. The Python state remains in `state/`, the Rust service uses `rust-state/`, and `rust-releases/rollback-*` retains the launch configuration. A reinstall of the same running Rust release retains its state.

To rebuild Rust binaries on demand from the `main` git worktree during Redeploy, Deploy, Update & redeploy all, and Hub Restart, set `AGENTSDOCK_ENABLE_RUST_AUTO_BUILD=1` (and `AGENTSDOCK_RUST_HUB_BIN` to the installed local Rust hub binary path; optionally override the source root with `AGENTSDOCK_RUST_SOURCE_DIR`). The builder hashes the Rust workspace and embedded `server/canvas_runtime/` inputs alongside the target and toolchain version, skips compilation when the installed binary and its `.build-meta.json` sidecar match, and otherwise builds natively with `cargo` (host target) or cross-compiles Linux targets with `cargo-zigbuild` (`zig`) before atomically replacing the target binary.

## Updating

For the default server installed from a checkout:

```bash
git pull --ff-only
./install.sh
```

Updates preserve its token and chat history. AgentsDock Settings also supports
signed server updates. See the [update guide](https://agentsdock.net/update.html).

## Documentation and support

- [Detailed API, configuration, and lifecycle reference](docs/SERVER_REFERENCE.md)

- [Setup and connection help](https://agentsdock.net/setup.html)
- [AgentsDock features](https://agentsdock.net/features.html)
- [Server releases](https://github.com/ZhengyiLuo/AgentsServer/releases)
- [Report a server issue](https://github.com/ZhengyiLuo/AgentsServer/issues)
- [Contributing and tests](CONTRIBUTING.md)

Features in this checkout may not yet be in a published release. The maintained server source is this repository's `server/` directory. The
standalone AgentsServer repository remains a compatibility distribution during
the update migration.

## License

AgentsServer's original code and documentation are licensed under the
[Apache License 2.0](LICENSE). See [NOTICE](NOTICE) for attribution.
Third-party components retain their respective copyrights and licenses.
