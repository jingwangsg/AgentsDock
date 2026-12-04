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
echo "[Step 3/6] Native macOS Swift 6 tests + AgentsDockV2.app + signed .pkg..."
"$ROOT/scripts/build_macos.sh"

echo ""
echo "[Step 4/6] Native Android JNI (.so) + Kotlin JUnit tests + signed .apk..."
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
ls -lh "$DIST/AgentsDockV2-2.0.0-mac-arm64.pkg" \
       "$DIST/AgentsDockV2-2.0.0-android-arm64.apk" \
       "$ROOT/target/release/agentsdock-server-rs" \
       "$DIST/benchmark_report.json" \
       "$DIST/head_to_head_evidence.json"
echo "=================================================================="
