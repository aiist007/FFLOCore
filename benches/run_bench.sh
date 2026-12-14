#!/usr/bin/env bash
# FFLOCore 路由效率基准测试
# 用法: cd FFLOCore && bash benches/run_bench.sh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
GATEWAY_PORT=9999
MOCK_PORT=9999
RESULTS_DIR="$ROOT/benches/results"

# ─── 颜色 ────────────────────────────────────────────────
RED='\033[0;31m'; GREEN='\033[0;32m'; YELLOW='\033[1;33m'; NC='\033[0m'
info()  { echo -e "${GREEN}[INFO]${NC} $*"; }
warn()  { echo -e "${YELLOW}[WARN]${NC} $*"; }
err()   { echo -e "${RED}[ERROR]${NC} $*"; }

# ─── 清理函数 ─────────────────────────────────────────────
MOCK_PID=""
GATEWAY_PID=""
cleanup() {
    info "清理进程..."
    [ -n "$MOCK_PID" ]    && kill "$MOCK_PID" 2>/dev/null || true
    [ -n "$GATEWAY_PID" ] && kill "$GATEWAY_PID" 2>/dev/null || true
    wait 2>/dev/null || true
}
trap cleanup EXIT

# ─── 0. 检查依赖 ─────────────────────────────────────────
if ! command -v wrk &>/dev/null; then
    info "安装 wrk..."
    brew install wrk
fi

# ─── 1. 环境信息 ─────────────────────────────────────────
mkdir -p "$RESULTS_DIR"
CPU=$(sysctl -n machdep.cpu.brand_string 2>/dev/null || echo "unknown")
CORES=$(sysctl -n hw.ncpu 2>/dev/null || echo "unknown")
OS=$(sw_vers -productVersion 2>/dev/null || echo "unknown")
RUSTC=$(rustc --version 2>/dev/null || echo "unknown")

cat > "$RESULTS_DIR/00-env.txt" <<EOF
=== FFLOCore Benchmark Environment ===
Date:    $(date -Iseconds)
CPU:     $CPU
Cores:   $CORES
OS:      macOS $OS
Rust:    $RUSTC
EOF
info "环境: $CPU ($CORES cores), macOS $OS, $RUSTC"

# ─── 2. 编译（release） ──────────────────────────────────
info "编译 mock LLM server (release)..."
(cd "$ROOT/benches/mock-llm" && cargo build --release) 2>&1 | tail -3

info "编译 FFLOCore gateway (release)..."
cargo build --release -p fflocore-gateway 2>&1 | tail -3

MOCK_BIN="${CARGO_TARGET_DIR:-$ROOT/target}/release/mock-llm"
GATEWAY_BIN="${CARGO_TARGET_DIR:-$ROOT/target}/release/fflocore-gateway"

if [ ! -f "$MOCK_BIN" ]; then
    err "Mock server 编译失败"; exit 1
fi
if [ ! -f "$GATEWAY_BIN" ]; then
    err "Gateway 编译失败"; exit 1
fi

# ─── 3. 启动 Mock LLM Server ─────────────────────────────
info "启动 Mock LLM server (port $MOCK_PORT)..."
MOCK_PORT=$MOCK_PORT MOCK_DELAY_MS=0 "$MOCK_BIN" &
MOCK_PID=$!
sleep 1

# 验证 mock server 是否启动
if ! curl -sf "http://127.0.0.1:$MOCK_PORT/health" >/dev/null 2>&1; then
    err "Mock server 未启动"; exit 1
fi
info "Mock server 就绪 (PID=$MOCK_PID)"

# ─── 4. 启动 Gateway (S0: 纯代理，无额外策略) ─────────────
info "启动 FFLOCore gateway (S0 纯代理模式, port $GATEWAY_PORT)..."
FFLOCORE_TZ_CONFIG="$ROOT/benches/bench_provider.toml" \
BENCH_API_KEY=bench-key \
FFLOCORE_BIND="0.0.0.0:$GATEWAY_PORT" \
"$GATEWAY_BIN" &
GATEWAY_PID=$!
sleep 2

# 验证 gateway 是否就绪
READYZ=$(curl -sf "http://127.0.0.1:$GATEWAY_PORT/readyz" 2>/dev/null || echo "FAIL")
if echo "$READYZ" | grep -q '"ready"'; then
    info "Gateway 就绪 (PID=$GATEWAY_PID, kernel=ready)"
else
    warn "Gateway readyz=$READYZ — 可能内核未加载，继续测试..."
fi

# ─── 5. 快速功能验证 ─────────────────────────────────────
info "验证请求链路..."
RESP=$(curl -sf -X POST "http://127.0.0.1:$GATEWAY_PORT/v1/chat/completions" \
    -H "Content-Type: application/json" \
    -H "Authorization: Bearer bench-key" \
    -d '{"model":"bench","messages":[{"role":"user","content":"test"}],"stream":false}' 2>&1)

if echo "$RESP" | grep -q "chatcmpl-bench"; then
    info "链路验证通过 ✓"
else
    err "链路验证失败: $RESP"
    exit 1
fi

# ─── 6. Benchmark: S0 非流式 ──────────────────────────────
echo ""
echo "╔══════════════════════════════════════════════════════════╗"
echo "║  S0: 纯代理 — 非流式 (非流式 chat completion)            ║"
echo "╚══════════════════════════════════════════════════════════╝"
echo ""

# 暖机 5s
info "暖机 (5s)..."
wrk -t4 -c50 -d5s -s "$ROOT/benches/chat.lua" \
    "http://127.0.0.1:$GATEWAY_PORT/v1/chat/completions" >/dev/null 2>&1

# 正式测试 30s
info "正式测试 (30s, 4 threads, 100 connections)..."
wrk -t4 -c100 -d30s -s "$ROOT/benches/chat.lua" \
    "http://127.0.0.1:$GATEWAY_PORT/v1/chat/completions" \
    2>&1 | tee "$RESULTS_DIR/S0-nonstream.txt"

echo ""

# ─── 7. Benchmark: S0 流式 ────────────────────────────────
echo "╔══════════════════════════════════════════════════════════╗"
echo "║  S0: 纯代理 — 流式 (SSE streaming)                      ║"
echo "╚══════════════════════════════════════════════════════════╝"
echo ""

info "暖机 (5s)..."
wrk -t4 -c50 -d5s -s "$ROOT/benches/chat_stream.lua" \
    "http://127.0.0.1:$GATEWAY_PORT/v1/chat/completions" >/dev/null 2>&1

info "正式测试 (30s, 4 threads, 100 connections)..."
wrk -t4 -c100 -d30s -s "$ROOT/benches/chat_stream.lua" \
    "http://127.0.0.1:$GATEWAY_PORT/v1/chat/completions" \
    2>&1 | tee "$RESULTS_DIR/S0-stream.txt"

# ─── 8. 汇总 ─────────────────────────────────────────────
echo ""
echo "╔══════════════════════════════════════════════════════════╗"
echo "║  基准测试完成                                            ║"
echo "╚══════════════════════════════════════════════════════════╝"
echo ""
info "结果保存在: $RESULTS_DIR/"
ls -la "$RESULTS_DIR/"
echo ""
info "对照行业基准: TensorZero P99 <1ms @ 10K QPS (Rust, c7i.xlarge)"
info "本次环境: $CPU, $CORES cores, macOS $OS"
