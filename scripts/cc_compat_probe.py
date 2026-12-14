#!/usr/bin/env python3
"""Claude Code 互通形态探测：把网关所有模型按 CC 真实流量形态各打一轮，输出兼容矩阵。

背景：2026-06-10 两起互通事故（midconv role:system → 入口 400；tool_reference → axum 422），
失败点均在网关入口、与模型无关。本脚本验证该结论的覆盖面，并逐模型探明基线/agentic 形态
（thinking 历史回灌、工具往返）在原生/翻译两条路上的实际表现；--direct 模式直打已配 anthropic
原生端的上游，对照各家 shim 对 CC beta 形态的宽容度（小米实测全收，其他家未知）。

用法：
  FFLOCORE_PROBE_VKEY=pk_xxx python3 scripts/cc_compat_probe.py            # 网关全模型
  python3 scripts/cc_compat_probe.py --models mimo-v2.5-pro,MiniMax-M3     # 指定模型
  python3 scripts/cc_compat_probe.py --direct                              # 加测上游直连对照
  python3 scripts/cc_compat_probe.py --json                                # 机器可读输出

只看 HTTP 状态与错误指纹，max_tokens 压到很小，全程非流式（两个已知失败点都在流开始前）。
"""

import argparse
import concurrent.futures
import json
import os
import re
import sys
import urllib.error
import urllib.request

# ── 测试形态（CC 真实流量蒸馏） ──────────────────────────────────────────────

TOOL = {
    "name": "get_weather",
    "description": "查天气",
    "input_schema": {
        "type": "object",
        "properties": {"city": {"type": "string"}},
        "required": ["city"],
    },
}


def payloads(model: str, max_tokens: int) -> dict:
    base = {"model": model, "max_tokens": max_tokens}
    return {
        # T0 基线：顶层 system + 单轮 user
        "T0_baseline": {
            **base,
            "system": "You are a helpful assistant.",
            "messages": [{"role": "user", "content": "只说ok"}],
        },
        # T1 CC mid-conversation-system beta：messages 中途 role:system
        "T1_midconv_system": {
            **base,
            "messages": [
                {"role": "user", "content": "你好"},
                {"role": "assistant", "content": "你好！"},
                {"role": "system", "content": "<system-reminder>测试中途系统消息</system-reminder>"},
                {"role": "user", "content": "只说ok"},
            ],
        },
        # T2 CC ToolSearch：tool_result 内层 tool_reference 块
        "T2_tool_reference": {
            **base,
            "messages": [
                {"role": "user", "content": "调用工具"},
                {
                    "role": "assistant",
                    "content": [
                        {"type": "tool_use", "id": "call_probe01", "name": "Skill", "input": {"skill": "x"}}
                    ],
                },
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": "call_probe01",
                            "content": [{"type": "tool_reference", "tool_name": "Workflow"}],
                        }
                    ],
                },
                {"role": "user", "content": "继续，只说ok"},
            ],
        },
        # T3 thinking 历史回灌（CC 多轮必带；signature 可能为空串）
        "T3_thinking_history": {
            **base,
            "messages": [
                {"role": "user", "content": "你好"},
                {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "用户打招呼。", "signature": ""},
                        {"type": "text", "text": "你好！"},
                    ],
                },
                {"role": "user", "content": "只说ok"},
            ],
        },
        # T4 正常工具往返（agentic 基线，不含任何 beta 形态）
        "T4_tools_roundtrip": {
            **base,
            "tools": [TOOL],
            "messages": [
                {"role": "user", "content": "北京天气如何"},
                {
                    "role": "assistant",
                    "content": [
                        {"type": "tool_use", "id": "call_probe02", "name": "get_weather", "input": {"city": "北京"}}
                    ],
                },
                {
                    "role": "user",
                    "content": [
                        {"type": "tool_result", "tool_use_id": "call_probe02", "content": "晴 25 度"}
                    ],
                },
            ],
        },
    }


TEST_ORDER = ["T0_baseline", "T1_midconv_system", "T2_tool_reference", "T3_thinking_history", "T4_tools_roundtrip"]

# ── 已知失败指纹（区分「网关入口拒」vs「上游/模型问题」） ────────────────────

FINGERPRINTS = [
    (re.compile(r"不支持的消息角色"), "GW-400(role)"),
    (re.compile(r"did not match any variant of untagged enum"), "GW-422(parse)"),
]

# --direct 模式：已配 anthropic 原生端的上游（key 从 FFLOCORE_TENANT_CREDENTIALS 解析）
DIRECT_TARGETS = [
    ("xiaomi-direct", "mimo-v2.5-pro", "https://token-plan-sgp.xiaomimimo.com/anthropic/v1/messages", "mimo_api_key"),
    ("deepseek-direct", "deepseek-v4-flash", "https://api.deepseek.com/anthropic/v1/messages", "deepseek_api_key"),
]

NON_CHAT = re.compile(r"-(asr|tts)\b|voiceclone|voicedesign")


def post(url: str, key: str, body: dict, timeout: int):
    req = urllib.request.Request(
        url,
        data=json.dumps(body).encode(),
        headers={
            "content-type": "application/json",
            "x-api-key": key,
            "anthropic-version": "2023-06-01",
        },
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return r.status, r.read(400).decode("utf-8", "replace")
    except urllib.error.HTTPError as e:
        return e.code, e.read()[:400].decode("utf-8", "replace")
    except Exception as e:  # 超时/连接错误
        return 0, f"{type(e).__name__}: {e}"


def classify(status: int, body: str) -> str:
    if 200 <= status < 300:
        return "PASS"
    for pat, tag in FINGERPRINTS:
        if pat.search(body):
            return tag
    snippet = re.sub(r"\s+", " ", body)[:48]
    return f"{status or 'ERR'}:{snippet}"


def discover_models(gateway: str, vkey: str, timeout: int) -> list:
    req = urllib.request.Request(f"{gateway}/v1/models", headers={"x-api-key": vkey})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        data = json.load(r)
    return [m["id"] for m in data["data"]]


def load_credential(name: str) -> str | None:
    path = os.environ.get("FFLOCORE_TENANT_CREDENTIALS", os.path.expanduser("~/.fflocore-credentials.toml"))
    try:
        text = open(path).read()
    except OSError:
        return None
    m = re.search(rf'^{re.escape(name)}\s*=\s*"([^"]+)"', text, re.M)
    return m.group(1) if m else None


def run_target(label: str, model: str, url: str, key: str, max_tokens: int, timeout: int) -> dict:
    results = {}
    for test, body in payloads(model, max_tokens).items():
        status, resp = post(url, key, body, timeout)
        results[test] = {"verdict": classify(status, resp), "status": status}
    return {"target": label, "model": model, "results": results}


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--gateway", default="http://127.0.0.1:9999")
    ap.add_argument("--vkey", default=os.environ.get("FFLOCORE_PROBE_VKEY", ""))
    ap.add_argument("--models", help="逗号分隔；缺省自动发现并跳过 asr/tts")
    ap.add_argument("--direct", action="store_true", help="加测已配 anthropic 原生端的上游直连对照")
    ap.add_argument("--max-tokens", type=int, default=24)
    ap.add_argument("--timeout", type=int, default=60)
    ap.add_argument("--concurrency", type=int, default=4)
    ap.add_argument("--json", action="store_true", help="输出 JSON 而非表格")
    args = ap.parse_args()

    if not args.vkey:
        print("需要 vkey：--vkey 或环境变量 FFLOCORE_PROBE_VKEY", file=sys.stderr)
        return 2

    if args.models:
        models = [m.strip() for m in args.models.split(",") if m.strip()]
    else:
        models = [m for m in discover_models(args.gateway, args.vkey, args.timeout) if not NON_CHAT.search(m)]

    jobs = [("gateway", m, f"{args.gateway}/v1/messages", args.vkey) for m in models]
    if args.direct:
        for label, model, url, cred in DIRECT_TARGETS:
            key = load_credential(cred)
            if key:
                jobs.append((label, model, url, key))
            else:
                print(f"⚠ 跳过 {label}：凭证 {cred} 未找到", file=sys.stderr)

    rows = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.concurrency) as ex:
        futs = [ex.submit(run_target, lb, m, u, k, args.max_tokens, args.timeout) for lb, m, u, k in jobs]
        for f in concurrent.futures.as_completed(futs):
            rows.append(f.result())
    rows.sort(key=lambda r: (r["target"] != "gateway", r["model"]))

    if args.json:
        print(json.dumps(rows, ensure_ascii=False, indent=2))
        return 0

    headers = ["target", "model"] + [t.split("_")[0] for t in TEST_ORDER]
    widths = [max(len(headers[0]), *(len(r["target"]) for r in rows)), max(len(headers[1]), *(len(r["model"]) for r in rows))]
    cell = 18
    print("  ".join([headers[0].ljust(widths[0]), headers[1].ljust(widths[1])] + [h.ljust(cell) for h in headers[2:]]))
    print("-" * (sum(widths) + 2 + (cell + 2) * len(TEST_ORDER)))
    for r in rows:
        cells = [r["target"].ljust(widths[0]), r["model"].ljust(widths[1])]
        cells += [r["results"][t]["verdict"][:cell].ljust(cell) for t in TEST_ORDER]
        print("  ".join(cells))

    print("\n图例：PASS=2xx | GW-400(role)=网关入口拒 role:system（已知缺口①） | "
          "GW-422(parse)=网关入口拒 tool_reference（已知缺口②） | 其他=状态码:错误摘要")
    print("说明：T1/T2 在网关侧应全列 GW-*（失败在入口、与模型无关）；T0/T3/T4 反映各模型真实可用性。")
    return 0


if __name__ == "__main__":
    sys.exit(main())
