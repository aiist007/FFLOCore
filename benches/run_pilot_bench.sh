#!/usr/bin/env bash
# FFLOCore Pilot 性能测试 —— 真实链路（本地 qwen + 语义路由）
# 用法: bash benches/run_pilot_bench.sh
set -euo pipefail

BASE="http://localhost:9999"
RESULTS="benches/results/pilot"
mkdir -p "$RESULTS"

# ─── 颜色 ────────────────────────────────────────────────
G='\033[0;32m'; Y='\033[1;33m'; R='\033[0;31m'; C='\033[0;36m'; NC='\033[0m'
info()  { echo -e "${G}[INFO]${NC} $*"; }
warn()  { echo -e "${Y}[WARN]${NC} $*"; }
header(){ echo -e "\n${C}╔══════════════════════════════════════════════════════════╗${NC}"; echo -e "${C}║  $1${NC}"; echo -e "${C}╚══════════════════════════════════════════════════════════╝${NC}\n"; }

# ─── 0. 前置检查 ──────────────────────────────────────────
info "检查 pilot 实例..."
READYZ=$(curl -sf "$BASE/readyz" 2>/dev/null) || { echo -e "${R}[ERROR]${NC} $BASE 不可达，请确认 pilot 实例在运行"; exit 1; }
echo "  readyz: $READYZ"

info "检查 wrk..."
if ! command -v wrk &>/dev/null; then
    warn "wrk 未安装，用 ab 替代"
    BENCH_TOOL="ab"
else
    BENCH_TOOL="wrk"
fi
info "负载工具: $BENCH_TOOL"

# ─── 1. 环境信息 ─────────────────────────────────────────
header "环境信息"
cat << EOF
  CPU:      $(sysctl -n machdep.cpu.brand_string 2>/dev/null)
  Cores:    $(sysctl -n hw.ncpu 2>/dev/null)
  OS:       macOS $(sw_vers -productVersion 2>/dev/null)
  Rust:     $(rustc --version 2>/dev/null || echo N/A)
  工具:     $BENCH_TOOL
  Pilot:    $BASE
  时间:     $(date -Iseconds)
EOF

# ─── 2. 链路验证 ─────────────────────────────────────────
header "链路验证 (4 模型 × 4 协议)"

verify() {
    local label="$1" resp
    shift
    resp=$(curl -sf -w "\n%{http_code} %{time_total}" "$@" 2>&1) || true
    local code=$(echo "$resp" | tail -1 | awk '{print $1}')
    local time=$(echo "$resp" | tail -1 | awk '{print $2}')
    local body=$(echo "$resp" | head -n -1)
    if echo "$body" | grep -qE '"choices"|"content"|"candidates"|"output"'; then
        echo -e "  ${G}✓${NC} $label  HTTP=$code  ${time}s"
    else
        echo -e "  ${R}✗${NC} $label  HTTP=$code  ${time}s"
    fi
}

# OpenAI Chat
verify "OpenAI Chat / qwen" \
    -X POST "$BASE/v1/chat/completions" -H "content-type: application/json" \
    -d '{"model":"qwen","messages":[{"role":"user","content":"hi"}],"max_tokens":16}'

verify "OpenAI Chat / deepseek-v4-flash" \
    -X POST "$BASE/v1/chat/completions" -H "content-type: application/json" \
    -d '{"model":"deepseek-v4-flash","messages":[{"role":"user","content":"hi"}],"max_tokens":16}'

verify "OpenAI Chat / mimo-v2.5-pro" \
    -X POST "$BASE/v1/chat/completions" -H "content-type: application/json" \
    -d '{"model":"mimo-v2.5-pro","messages":[{"role":"user","content":"hi"}],"max_tokens":16}'

# OpenAI Responses
verify "OpenAI Responses / qwen" \
    -X POST "$BASE/v1/responses" -H "content-type: application/json" \
    -d '{"model":"qwen","input":"hi"}'

# Anthropic
verify "Anthropic / deepseek-v4-flash" \
    -X POST "$BASE/v1/messages" -H "content-type: application/json" -H "x-api-key: open" \
    -d '{"model":"deepseek-v4-flash","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}'

# Gemini
verify "Gemini / deepseek-v4-flash" \
    -X POST "$BASE/v1beta/models/deepseek-v4-flash:generateContent" -H "content-type: application/json" -H "x-goog-api-key: open" \
    -d '{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}'

# ─── 3. 读取路由指标基线 ─────────────────────────────────
header "路由指标基线 (pre-test)"
METRICS_PRE=$(curl -sf "$BASE/metrics" 2>/dev/null)
echo "$METRICS_PRE" | grep -E 'fflocore_routing_reroute_total|fflocore_routing_decisions_total|fflocore_routing_embed_seconds_count|fflocore_routing_embed_cache' | head -20
echo ""

# ─── 4. 单请求延迟基线 (qwen 本地) ───────────────────────
header "单请求延迟基线 (qwen 本地, 串行 20 次)"

TOTAL_MS=0
MIN_MS=99999
MAX_MS=0
for i in $(seq 1 20); do
    TIME_S=$(curl -sf -o /dev/null -w "%{time_total}" \
        -X POST "$BASE/v1/chat/completions" -H "content-type: application/json" \
        -d '{"model":"qwen","messages":[{"role":"user","content":"Say hello"}],"max_tokens":32}' 2>/dev/null)
    TIME_MS=$(echo "$TIME_S * 1000" | bc 2>/dev/null || echo "0")
    TIME_INT=${TIME_MS%.*}
    TOTAL_MS=$((TOTAL_MS + TIME_INT))
    [ "$TIME_INT" -lt "$MIN_MS" ] && MIN_MS=$TIME_INT
    [ "$TIME_INT" -gt "$MAX_MS" ] && MAX_MS=$TIME_INT
done
AVG_MS=$((TOTAL_MS / 20))
echo "  qwen (本地): min=${MIN_MS}ms  avg=${AVG_MS}ms  max=${MAX_MS}ms"

# 单请求延迟基线 (deepseek 云端)
TOTAL_MS=0; MIN_MS=99999; MAX_MS=0
for i in $(seq 1 5); do
    TIME_S=$(curl -sf -o /dev/null -w "%{time_total}" \
        -X POST "$BASE/v1/chat/completions" -H "content-type: application/json" \
        -d '{"model":"deepseek-v4-flash","messages":[{"role":"user","content":"Say hello"}],"max_tokens":32}' 2>/dev/null)
    TIME_MS=$(echo "$TIME_S * 1000" | bc 2>/dev/null || echo "0")
    TIME_INT=${TIME_MS%.*}
    TOTAL_MS=$((TOTAL_MS + TIME_INT))
    [ "$TIME_INT" -lt "$MIN_MS" ] && MIN_MS=$TIME_INT
    [ "$TIME_INT" -gt "$MAX_MS" ] && MAX_MS=$TIME_INT
done
AVG_MS=$((TOTAL_MS / 5))
echo "  deepseek-v4-flash (云端): min=${MIN_MS}ms  avg=${AVG_MS}ms  max=${MAX_MS}ms"

# ─── 5. 吞吐测试: qwen 本地 (非流式) ─────────────────────
header "吞吐测试: qwen 本地 非流式 (50 并发, 30s)"

cat > /tmp/bench_qwen.json << 'EOF'
{"model":"qwen","messages":[{"role":"user","content":"Say hello in one word"}],"max_tokens":16,"stream":false}
EOF

if [ "$BENCH_TOOL" = "wrk" ]; then
    wrk -t4 -c50 -d30s -s /dev/stdin "$BASE/v1/chat/completions" << 'WRKSCRIPT' | tee "$RESULTS/qwen-nonstream.txt"
request = function()
   wrk.headers["Content-Type"] = "application/json"
   return wrk.format("POST", nil, nil, '{"model":"qwen","messages":[{"role":"user","content":"Say hello in one word"}],"max_tokens":16,"stream":false}')
end
WRKSCRIPT
else
    # ab 暖机 + 正式
    ab -n 50 -c 5 -p /tmp/bench_qwen.json -T "application/json" \
        "$BASE/v1/chat/completions" >/dev/null 2>&1
    ab -n 500 -c 50 -p /tmp/bench_qwen.json -T "application/json" \
        "$BASE/v1/chat/completions" 2>&1 | tee "$RESULTS/qwen-nonstream.txt" \
        | grep -E "Requests per|Time per request|Failed|50%|90%|95%|99%|100%|Non-2xx"
fi

# ─── 6. 吞吐测试: qwen 本地 (流式) ───────────────────────
header "吞吐测试: qwen 本地 流式 (20 并发, 30s)"

cat > /tmp/bench_qwen_stream.json << 'EOF'
{"model":"qwen","messages":[{"role":"user","content":"Say hello in one word"}],"max_tokens":16,"stream":true}
EOF

if [ "$BENCH_TOOL" = "wrk" ]; then
    wrk -t4 -c20 -d30s -s /dev/stdin "$BASE/v1/chat/completions" << 'WRKSCRIPT' | tee "$RESULTS/qwen-stream.txt"
request = function()
   wrk.headers["Content-Type"] = "application/json"
   return wrk.format("POST", nil, nil, '{"model":"qwen","messages":[{"role":"user","content":"Say hello in one word"}],"max_tokens":16,"stream":true}')
end
WRKSCRIPT
else
    ab -n 200 -c 20 -p /tmp/bench_qwen_stream.json -T "application/json" \
        "$BASE/v1/chat/completions" 2>&1 | tee "$RESULTS/qwen-stream.txt" \
        | grep -E "Requests per|Time per request|Failed|50%|90%|95%|99%|100%|Non-2xx"
fi

# ─── 7. 语义路由效率测试 ─────────────────────────────────
header "语义路由效率测试 (混合 prompt → 观测路由分布)"

SIMPLE_PROMPTS=(
    "Hello!"
    "Good morning"
    "How are you?"
    "Thank you"
    "What time is it?"
    "Translate hello to Chinese"
    "What is 2+2?"
    "Nice to meet you"
    "Tell me a joke"
    "What color is the sky?"
)
COMPLEX_PROMPTS=(
    "Prove there are infinitely many primes using Euclid's method"
    "Design a fault-tolerant distributed consensus protocol"
    "Analyze the time complexity of merge sort with detailed proof"
    "Write a Rust implementation of a lock-free concurrent queue"
    "Explain the CAP theorem and its implications for distributed databases"
    "Derive the Fourier transform from first principles"
    "Design a rate limiting algorithm for a distributed API gateway"
    "Explain how transformer attention mechanisms work mathematically"
    "What are the trade-offs between Raft and Paxos consensus?"
    "Implement a B+ tree with concurrent read/write operations"
)

info "发送 20 个 simple prompt (预期路由到 qwen/cheap)..."
SIMPLE_OK=0
for p in "${SIMPLE_PROMPTS[@]}"; do
    RESP=$(curl -sf -X POST "$BASE/v1/chat/completions" -H "content-type: application/json" \
        -d "{\"model\":\"mimo-v2.5-pro\",\"messages\":[{\"role\":\"user\",\"content\":\"$p\"}],\"max_tokens\":8}" 2>/dev/null)
    if echo "$RESP" | grep -q '"choices"'; then
        SIMPLE_OK=$((SIMPLE_OK + 1))
    fi
done
echo "  simple: $SIMPLE_OK/${#SIMPLE_PROMPTS[@]} 成功"

info "发送 10 个 complex prompt (预期路由到 mimo/strong)..."
COMPLEX_OK=0
for p in "${COMPLEX_PROMPTS[@]}"; do
    RESP=$(curl -sf -X POST "$BASE/v1/chat/completions" -H "content-type: application/json" \
        -d "{\"model\":\"qwen\",\"messages\":[{\"role\":\"user\",\"content\":\"$p\"}],\"max_tokens\":8}" 2>/dev/null)
    if echo "$RESP" | grep -q '"choices"'; then
        COMPLEX_OK=$((COMPLEX_OK + 1))
    fi
done
echo "  complex: $COMPLEX_OK/${#COMPLEX_PROMPTS[@]} 成功"

# ─── 8. 路由指标 post-test ───────────────────────────────
header "路由指标 (post-test)"
METRICS_POST=$(curl -sf "$BASE/metrics" 2>/dev/null)
echo "$METRICS_POST" | grep -E 'fflocore_routing_reroute_total|fflocore_routing_decisions_total|fflocore_routing_embed_seconds_count|fflocore_routing_embed_cache' | head -20

# 计算增量
echo ""
info "路由增量计算:"
REROUTE_PRE=$(echo "$METRICS_PRE" | grep 'fflocore_routing_reroute_total' | awk '{print $2}' | paste -sd+ | bc 2>/dev/null || echo "0")
REROUTE_POST=$(echo "$METRICS_POST" | grep 'fflocore_routing_reroute_total' | awk '{print $2}' | paste -sd+ | bc 2>/dev/null || echo "0")
echo "  reroute_total 增量: $((REROUTE_POST - REROUTE_PRE))"

CHEAP_PRE=$(echo "$METRICS_PRE" | grep 'to_tier="cheap"' | awk '{print $2}' | head -1)
CHEAP_POST=$(echo "$METRICS_POST" | grep 'to_tier="cheap"' | awk '{print $2}' | head -1)
CHEAP_PRE=${CHEAP_PRE:-0}; CHEAP_POST=${CHEAP_POST:-0}
echo "  → cheap (qwen 本地): $((CHEAP_POST - CHEAP_PRE)) 次"

STRONG_PRE=$(echo "$METRICS_PRE" | grep 'to_tier="strong"' | awk '{print $2}' | head -1)
STRONG_POST=$(echo "$METRICS_POST" | grep 'to_tier="strong"' | awk '{print $2}' | head -1)
STRONG_PRE=${STRONG_PRE:-0}; STRONG_POST=${STRONG_POST:-0}
echo "  → strong (mimo):     $((STRONG_POST - STRONG_PRE)) 次"

# ─── 9. 总结 ─────────────────────────────────────────────
header "测试完成"
echo "  结果保存在: $RESULTS/"
ls -la "$RESULTS/" 2>/dev/null
echo ""
echo "  关键指标回顾:"
echo "  - qwen 本地延迟: avg=${AVG_MS}ms (单请求串行)"
echo "  - 路由分流: cheap=$((CHEAP_POST-CHEAP_PRE)) / strong=$((STRONG_POST-STRONG_PRE))"
echo "  - 吞吐数据: 见 $RESULTS/*.txt"
