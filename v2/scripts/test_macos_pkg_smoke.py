"""Exercise the installed payload and its failure signals against an isolated Rust Hub."""

import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
import tempfile

from head_to_head_server_bench import RUST_SERVER, free_port, seed_legacy_state, wait_health


if __name__ == "__main__":
    pkg = Path(sys.argv[1]).resolve()
    with tempfile.TemporaryDirectory(prefix="agentsdock-pkg-test-") as scratch:
        root = Path(scratch)
        subprocess.run(["pkgutil", "--expand-full", str(pkg), str(root / "expanded")], check=True)
        app = root / "expanded/Payload/AgentsDock.app"
        subprocess.run(["codesign", "--verify", "--deep", "--strict", str(app)], check=True)
        binary = app / "Contents/MacOS/AgentsDock"
        seed_legacy_state(root / "sample", 2, 4)
        subprocess.run(["git", "init", "-q", "-b", "smoke", str(root / "sample")], check=True)
        token = secrets.token_hex(24)
        http = f"127.0.0.1:{free_port()}"
        env = {**os.environ, "AGENTSDOCK_CONFIG_ENV_FILE": os.devnull, "AGENTSDOCK_DISABLE_BACKGROUND_PROBES": "1"}
        hub = subprocess.Popen([str(RUST_SERVER), "serve", "--http", http, "--quic", "127.0.0.1:0",
                                "--state-dir", str(root / "hub"), "--import-legacy-dir", str(root / "sample")],
                               env={**env, "AGENTSDOCK_AGENT_TOKEN": token}, stdout=subprocess.DEVNULL)
        try:
            wait_health(f"http://{http}", token)
            env.update(AGENTSDOCK_HUB_URL=f"http://{http}", AGENTSDOCK_HUB_TOKEN=token)
            env.pop("AGENTSDOCK_RENDERER_DIR", None)
            for scenario in ("startup", "reopen", "crash-page", "bridge-rejection"):
                overrides = {}
                if scenario in ("crash-page", "bridge-rejection"):
                    renderer = root / scenario
                    renderer.mkdir()
                    # Both fixtures have enough visible text to satisfy the old DOM-length gate.
                    text = "Visible test content " * 64
                    dom = (f'<div class="app-crash" role="alert">{text}</div>' if scenario == "crash-page"
                           else f'<main class="app-shell"><section class="conversation-pane">{text}</section></main>')
                    (renderer / "index.html").write_text(f'<div id="root">{dom}</div><script src="probe.js"></script>')
                    (renderer / "probe.js").write_text(
                        'window.agentsDock.sessions.list = async () => { throw Error("test bridge rejection") };'
                    )
                    overrides["AGENTSDOCK_RENDERER_DIR"] = str(renderer)
                profile = root / ("valid-profile" if not overrides else scenario + "-profile")
                run = subprocess.run([str(binary), "--smoke-test"], cwd=root, capture_output=True, text=True,
                                     timeout=90, env={**env, **overrides, "AGENTSDOCK_USER_DATA": str(profile)})
                output = run.stdout + run.stderr
                if overrides:
                    failure = "WEBVIEW_SMOKE_FAILED: renderer" if scenario == "crash-page" else "test bridge rejection"
                    if run.returncode == 0 or "WEBVIEW_SMOKE_OK" in output or failure not in output:
                        raise RuntimeError(f"{scenario}: invalid failure signal ({run.returncode})\n{output}")
                else:
                    if run.returncode or "WEBVIEW_SMOKE_OK:" not in output or " live=" not in output:
                        raise RuntimeError(f"{scenario}: package startup failed ({run.returncode})\n{output}")
                    live = json.loads(output.split(" live=", 1)[1].splitlines()[0])
                    if (live["sessionCount"], live["timelineEvents"], live["gitBranch"]) != (2, 4, "smoke"):
                        raise RuntimeError(f"{scenario}: wrong test workspace {live}")
                print(f"PASS {scenario}", flush=True)
        finally:
            hub.terminate()
            hub.wait(timeout=15)
