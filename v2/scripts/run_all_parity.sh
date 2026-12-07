#!/bin/zsh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DIST="$ROOT/dist"
mkdir -p "$DIST"

echo "=================================================================="
echo " AgentsDock v2 (Rust + Native macOS + Native Android) Full Parity"
echo "=================================================================="

echo ""
echo "[Step 1/6] Rust workspace release tests (proto + core + server + 1000-agent bench)..."
(cd "$ROOT" && cargo test --workspace --release)

echo ""
echo "[Step 2/6] Quantitative low-bandwidth & 1,000-agent benchmarks..."
(cd "$ROOT" && cargo build --release -p agentsdock-bench -p agentsdock-server-rs -p agentsdock-core && ./target/release/agentsdock-bench | tee "$DIST/benchmark_report.json")

echo ""
echo "[Step 3/6] Rust desktop host, React UI, macOS installer and Swift tests..."
"$ROOT/scripts/build_macos.sh"
python3 "$ROOT/scripts/test_macos_pkg_smoke.py" "$DIST/AgentsDock-2.0.0-mac-arm64.pkg"
(cd "$ROOT" && cargo build --release -p agentsdock-core)
(cd "$ROOT/macos" && swift test)

echo ""
echo "[Step 4/6] Android Rust JNI, React Native UI and signed sideload APK..."
"$ROOT/scripts/build_android.sh"

echo ""
echo "[Step 5/6] Head-to-head Legacy Python vs Rust AgentsServer empirical benchmark..."
python3 "$ROOT/scripts/head_to_head_server_bench.py"

echo ""
echo "[Step 6/6] Live Legacy Python AgentsServer interoperability test..."
python3 "$ROOT/scripts/test_python_server_interop.py"

echo ""
echo "=================================================================="
echo " ALL AUTOMATED PARITY SUITES, BENCHMARKS, PKG & APK PASSED!"
echo " Artifacts:"
ls -lh "$DIST/AgentsDock-2.0.0-mac-arm64.pkg" \
       "$DIST/AgentsDock-2.0.0-android-arm64.apk" \
       "$ROOT/target/release/agentsdock-server-rs" \
       "$DIST/benchmark_report.json" \
       "$DIST/head_to_head_evidence.json"
echo "=================================================================="
