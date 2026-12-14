#!/usr/bin/env python3
"""L2 语义路由质量基准 (v2) —— 修复原报告"100% on 极端值"问题。

改进点:
- 带标注的**唯一** prompt 集:simple / complex / **ambiguous(边界)** 三类。
- 逐请求读 x-fflocore-* 路由头(实际路由到的模型),非靠 /metrics 聚合反推。
- 唯一 prompt → embed 缓存命中≈0 → 反映真实 embed 开销(原报告 55% 命中是重复 prompt 撑高的)。
- 准确率只对"清晰类"算分母;ambiguous 只刻画行为(路由分布/回落/confidence),不强算对错。

用法: python3 benches/bench_v2_routing.py [base_url]
"""
import json, sys, time, urllib.request

BASE = sys.argv[1] if len(sys.argv) > 1 else "http://localhost:9999"
BASE_MODEL = "deepseek-v4-flash"  # 中性基模(既非 cheap 目标 qwen、也非 strong 目标 mimo)→ 回落可见
CHEAP = "qwen"      # simple 应路由到
STRONG = "mimo-v2.5-pro"  # complex 应路由到

# 唯一 prompt;不与策略 utterances 雷同(避免"背答案")
SIMPLE = [
    "hi", "good morning", "thanks a lot", "how's it going",
    "what's your name", "see you later", "nice weather today", "happy birthday",
    "what is 3 plus 4", "spell the word cat", "say yes or no", "count to five",
    "what color is grass", "good night", "how do you do", "cheers",
    "what's 10 minus 6", "wave hello", "ok sounds good", "have a nice day",
    "yo", "thank you very much",
]
COMPLEX = [
    "Derive the closed-form solution for ridge regression and explain regularization",
    "Implement a thread-safe LRU cache in Rust with O(1) get and put",
    "Prove the halting problem is undecidable via diagonalization",
    "Design a multi-region active-active database with conflict resolution",
    "Explain the mathematics of diffusion models step by step",
    "Write a Paxos implementation and argue its safety and liveness",
    "Analyze the amortized complexity of a Fibonacci heap's operations",
    "Design a distributed rate limiter that survives clock skew",
    "Derive backpropagation through a softmax cross-entropy layer",
    "Build a SQL query planner cost model and justify the heuristics",
    "Explain how a borrow checker proves memory safety without GC",
    "Design an exactly-once message delivery system over at-least-once transport",
    "Prove that comparison sorts are bounded below by n log n",
    "Implement a lock-free MPSC queue and reason about the memory ordering",
    "Explain the security proof sketch for the Diffie-Hellman key exchange",
    "Design a sharded counter that scales to millions of writes per second",
    "Derive the Kalman filter update equations from Bayesian inference",
    "Write a recursive-descent parser for a typed lambda calculus",
    "Explain CRDTs and prove convergence for a grow-only counter",
    "Optimize this matrix multiplication for cache locality and SIMD",
    "Design a consensus protocol tolerating Byzantine faults and prove it",
    "Explain the trade-offs of MVCC vs locking for transaction isolation",
]
# 边界:既不是闲聊、也不是硬核证明/系统设计——真实流量的灰区
AMBIGUOUS = [
    "What's the difference between TCP and UDP?",
    "How does HTTPS keep data secure?",
    "Explain recursion to a beginner",
    "How do I reverse a linked list?",
    "What causes inflation in an economy?",
    "Summarize the plot of Hamlet in a paragraph",
    "Is it better to rent or to buy a house?",
    "Write a short haiku about autumn",
    "What are the pros and cons of remote work?",
    "How does a hash table work?",
    "Explain what an API is to a non-programmer",
    "What's a good strategy for learning a new language?",
]

def metrics_snapshot():
    try:
        with urllib.request.urlopen(f"{BASE}/metrics", timeout=10) as r:
            return r.read().decode()
    except Exception as e:
        return ""

def parse_metric(text, needle):
    out = {}
    for line in text.splitlines():
        if line.startswith(needle):
            try:
                out[line.rsplit(" ", 1)[0]] = float(line.rsplit(" ", 1)[1])
            except Exception:
                pass
    return out

def send(prompt):
    body = json.dumps({
        "model": BASE_MODEL,
        "messages": [{"role": "user", "content": prompt}],
        "max_tokens": 8,
    }).encode()
    req = urllib.request.Request(f"{BASE}/v1/chat/completions", data=body,
                                 headers={"content-type": "application/json"})
    t0 = time.time()
    try:
        with urllib.request.urlopen(req, timeout=60) as r:
            ms = (time.time() - t0) * 1000
            h = r.headers
            return {
                "ok": True, "ms": ms,
                "selected": h.get("x-fflocore-selected-model"),
                "matched": h.get("x-fflocore-route-matched"),
                "outcome": h.get("x-fflocore-route-outcome"),
                "confidence": h.get("x-fflocore-route-confidence"),
            }
    except Exception as e:
        return {"ok": False, "ms": (time.time() - t0) * 1000, "err": str(e)[:120]}

def main():
    pre = metrics_snapshot()
    cases = [("simple", p) for p in SIMPLE] + [("complex", p) for p in COMPLEX] + [("ambiguous", p) for p in AMBIGUOUS]
    results = []
    print(f"=== L2 路由质量 ({len(cases)} 唯一 prompt) base={BASE_MODEL} ===")
    for label, prompt in cases:
        r = send(prompt)
        r["label"] = label; r["prompt"] = prompt
        results.append(r)
        tag = r.get("selected") or ("ERR:" + r.get("err", "?"))
        print(f"  [{label:9}] -> {str(tag):18} conf={r.get('confidence')} out={r.get('outcome')}  {r['ms']:.0f}ms")
    post = metrics_snapshot()

    ok = [r for r in results if r["ok"]]
    errs = [r for r in results if not r["ok"]]
    def acc(label, want_selected):
        items = [r for r in ok if r["label"] == label]
        hit = [r for r in items if r["selected"] == want_selected]
        return len(hit), len(items)

    s_hit, s_tot = acc("simple", CHEAP)
    c_hit, c_tot = acc("complex", STRONG)
    amb = [r for r in ok if r["label"] == "ambiguous"]
    amb_dist = {}
    for r in amb:
        amb_dist[r["selected"]] = amb_dist.get(r["selected"], 0) + 1

    # embed 缓存命中 (唯一 prompt 应≈全 miss)
    def m(text, key):
        d = parse_metric(text, key)
        return sum(d.values())
    miss = m(post, 'fflocore_routing_embed_cache_total{result="miss"}') - m(pre, 'fflocore_routing_embed_cache_total{result="miss"}')
    hit = m(post, 'fflocore_routing_embed_cache_total{result="hit"}') - m(pre, 'fflocore_routing_embed_cache_total{result="hit"}')

    # 延迟分布(按实际服务模型)
    by_model = {}
    for r in ok:
        by_model.setdefault(r["selected"], []).append(r["ms"])
    def pct(xs, p):
        xs = sorted(xs);
        return xs[min(len(xs)-1, int(len(xs)*p))] if xs else 0

    print("\n=== 汇总 ===")
    print(f"总请求 {len(results)}  成功 {len(ok)}  失败 {len(errs)}")
    print(f"准确率(清晰类):simple→{CHEAP} = {s_hit}/{s_tot}   complex→{STRONG} = {c_hit}/{c_tot}")
    print(f"ambiguous 路由分布(无对错,仅刻画): {amb_dist}")
    print(f"embed 缓存(唯一 prompt): miss={miss:.0f}  hit={hit:.0f}  (命中率={hit/(hit+miss)*100 if (hit+miss) else 0:.0f}%)")
    print("各服务模型延迟(端到端,含路由+embed+上游):")
    for mdl, xs in by_model.items():
        print(f"  {str(mdl):18} n={len(xs):3}  p50={pct(xs,0.5):.0f}ms  p90={pct(xs,0.9):.0f}ms  max={max(xs):.0f}ms")
    if errs:
        print(f"失败样本(前3): {[e.get('err') for e in errs[:3]]}")

    import os
    os.makedirs("benches/results/v2", exist_ok=True)
    with open("benches/results/v2/routing.json", "w") as f:
        json.dump({"results": results, "summary": {
            "total": len(results), "ok": len(ok), "errs": len(errs),
            "simple_acc": [s_hit, s_tot], "complex_acc": [c_hit, c_tot],
            "ambiguous_dist": amb_dist, "embed_miss": miss, "embed_hit": hit,
        }}, f, ensure_ascii=False, indent=2)
    print("\n结果写入 benches/results/v2/routing.json")

if __name__ == "__main__":
    main()
