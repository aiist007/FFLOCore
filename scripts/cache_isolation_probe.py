#!/usr/bin/env python3
"""Phase 0 · 上游 prompt cache cross-slot 隔离性探针（蓝图 docs/cache-affinity-lb-blueprint.md §9）。

判定目标：同一 provider 的多把 API key（credential slot）之间，prompt cache 是否共享。
  - slot 隔离  → 缓存亲和粘性调度有收益（go）
  - 跨 slot 共享 / 无缓存 → 粘性无意义（no-go）

协议（每轮）：唯一 nonce 置于 prompt 最前（整轮前缀全新，杜绝跨轮污染）
  ① key X 首发（冷基线）→ ② key X 复发（同 key 热基线）→ ③ key Y 复发（跨 slot 探针）→ ④ key X 三发（仍热对照）
X/Y 每轮从池中随机抽取（轮间自然正反对照）。max_tokens 小 + temperature=0 + 非流式：总时延≈prefill。
优先信号 = usage JSON 里的缓存字段（*cache*/*cached*）；无字段则配对时延统计兜底（Δ=③−②，H0: Δ≤0）。

用法：python3 scripts/cache_isolation_probe.py [--rounds 12] [--out results.jsonl] [--smoke]
密钥来源：secrets/tenant-credentials.toml [__global__] 的 sensenova*_api_key（只读，绝不打印值）。
"""

import argparse
import json
import os
import random
import re
import statistics
import sys
import time
import urllib.error
import urllib.request
import uuid
from pathlib import Path

ENDPOINT = "https://token.sensenova.cn/v1/chat/completions"
MODEL = "sensenova-6.7-flash-lite"
SECRETS = Path("/Users/dev/Downloads/myapps202602/FFLOCore/secrets/tenant-credentials.toml")
SLOT_RE = re.compile(r'^(sensenova\w*?_api_key)\s*=\s*"([^"]+)"')

# ~4k+ token 稳定长文：段落 × 40（英文 ~100 词/段 ≈ 130 token/段）
_PARA = (
    "The gateway resolves credentials once per request and hands the resolved map to the "
    "inference kernel, which owns retries and fallback internally. Load balancing across "
    "multiple upstream accounts multiplies sustained throughput only when the provider "
    "enforces limits per key rather than per organization or per source address. Prompt "
    "caching, by contrast, rewards stability: a conversation that keeps returning to the "
    "same account can reuse the prefill state of its long shared prefix, cutting both "
    "time-to-first-token and billed input cost. These two forces pull routing policy in "
    "opposite directions, and the balance point depends on one empirical fact that no "
    "public document states for this provider: the isolation granularity of its cache. "
)
STABLE_TEXT = "".join(f"Section {i}. {_PARA}" for i in range(1, 41))
QUESTION = "Answer with a single word: what is the topic above?"


_SECRET_VALUES: list[str] = []  # call() 用于脱敏错误体，绝不打印


def redact(text: str) -> str:
    for v in _SECRET_VALUES:
        text = text.replace(v, "<REDACTED_KEY>")
    return text


def load_slots() -> dict[str, str]:
    slots, in_global = {}, False
    for line in SECRETS.read_text().splitlines():
        s = line.strip()
        if s.startswith("["):
            in_global = s == "[__global__]"
            continue
        if in_global and (m := SLOT_RE.match(s)):
            slots[m.group(1)] = m.group(2)
    if len(slots) < 2:
        sys.exit(f"need >=2 sensenova slots in [__global__], found {len(slots)}")
    # 跨 slot 结论的前提是物理 key 互异：两个 slot 配同一 key 会把同 key 命中误判为跨 slot 共享
    dup: dict[str, list[str]] = {}
    for name, val in slots.items():
        dup.setdefault(val, []).append(name)
    if dupes := {tuple(names) for names in dup.values() if len(names) > 1}:
        sys.exit(f"duplicate physical keys across slots (names only): {sorted(dupes)}")
    _SECRET_VALUES.extend(slots.values())
    return slots


def call(key: str, prompt: str, timeout: float = 60.0) -> dict:
    body = json.dumps({
        "model": MODEL,
        "messages": [{"role": "user", "content": prompt}],
        "max_tokens": 4,
        "temperature": 0,
        "stream": False,
    }).encode()
    req = urllib.request.Request(
        ENDPOINT, data=body,
        headers={"Content-Type": "application/json", "Authorization": f"Bearer {key}"},
    )
    t0 = time.monotonic()
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            payload = json.loads(resp.read())
            return {"ok": True, "latency_s": round(time.monotonic() - t0, 4),
                    "status": resp.status, "usage": payload.get("usage")}
    except urllib.error.HTTPError as e:
        return {"ok": False, "latency_s": round(time.monotonic() - t0, 4),
                "status": e.code, "error": redact(e.read().decode(errors="replace"))[:300]}
    except Exception as e:  # timeout / network
        return {"ok": False, "latency_s": round(time.monotonic() - t0, 4),
                "status": None, "error": redact(repr(e))[:300]}


def cache_fields(usage) -> dict:
    """递归抽取 usage 里所有名字含 cache 的字段。"""
    found = {}

    def walk(node, prefix=""):
        if isinstance(node, dict):
            for k, v in node.items():
                p = f"{prefix}.{k}" if prefix else k
                if "cache" in k.lower() and not isinstance(v, dict):
                    found[p] = v
                walk(v, p)

    walk(usage or {})
    return found


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--rounds", type=int, default=12)
    ap.add_argument("--out", default="/tmp/cache_isolation_probe.jsonl")
    ap.add_argument("--smoke", action="store_true", help="single call, dump usage shape, exit")
    args = ap.parse_args()

    slots = load_slots()
    names = sorted(slots)
    print(f"slots: {names}  model: {MODEL}", flush=True)

    if args.smoke:
        r = call(slots[names[0]], f"[{uuid.uuid4()}] {STABLE_TEXT}\n{QUESTION}")
        print(json.dumps({"slot": names[0], **r}, ensure_ascii=False, indent=2))
        return

    out = os.fdopen(os.open(args.out, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600), "a")
    rows = []
    for rnd in range(1, args.rounds + 1):
        x, y = random.sample(names, 2)
        prompt = f"[round-{rnd}-{uuid.uuid4()}] {STABLE_TEXT}\n{QUESTION}"
        seq = [("cold_x", x), ("hot_x", x), ("probe_y", y), ("hot_x2", x)]
        row = {"round": rnd, "x": x, "y": y}
        for step, slot in seq:
            r = call(slots[slot], prompt)
            row[step] = r
            if not r["ok"]:
                print(f"  r{rnd} {step}[{slot}] FAILED status={r['status']}: {r.get('error','')[:120]}", flush=True)
            time.sleep(0.5)
        cf = cache_fields(row["hot_x"].get("usage"))
        lats = {s: row[s]["latency_s"] for s, _ in seq}
        print(f"r{rnd:02d} X={x.removeprefix('sensenova').removesuffix('_api_key') or '1'}"
              f" Y={y.removeprefix('sensenova').removesuffix('_api_key') or '1'}"
              f" cold={lats['cold_x']:.2f} hot={lats['hot_x']:.2f}"
              f" probe={lats['probe_y']:.2f} hot2={lats['hot_x2']:.2f}"
              f" cache_fields={cf or '-'}", flush=True)
        out.write(json.dumps(row, ensure_ascii=False) + "\n")
        out.flush()
        rows.append(row)
        time.sleep(1.0)

    good = [r for r in rows if all(r[s]["ok"] for s, _ in
            [("cold_x", 0), ("hot_x", 0), ("probe_y", 0), ("hot_x2", 0)])]
    print(f"\n=== summary ({len(good)}/{len(rows)} clean rounds) → {args.out} ===")
    if not good:
        return
    med = {s: statistics.median(r[s]["latency_s"] for r in good)
           for s in ("cold_x", "hot_x", "probe_y", "hot_x2")}
    print("medians:", {k: round(v, 3) for k, v in med.items()})
    d_hot = [r["hot_x"]["latency_s"] - r["cold_x"]["latency_s"] for r in good]
    d_probe = [r["probe_y"]["latency_s"] - r["hot_x"]["latency_s"] for r in good]
    print(f"paired hot−cold  (cache exists if <0): median={statistics.median(d_hot):+.3f}s"
          f"  neg={sum(d < 0 for d in d_hot)}/{len(d_hot)}")
    print(f"paired probe−hot (isolated if >0):     median={statistics.median(d_probe):+.3f}s"
          f"  pos={sum(d > 0 for d in d_probe)}/{len(d_probe)}")
    all_cf = {k for r in good for k in cache_fields(r["hot_x"].get("usage"))}
    print(f"cache-ish usage fields seen: {sorted(all_cf) or 'NONE'}")


if __name__ == "__main__":
    main()
