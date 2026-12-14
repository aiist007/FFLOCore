#!/usr/bin/env python3
"""校验 vendored 种子 blob 与 SEED-SOURCES.md「刷新摘要账本」登记的 sha256 一致。

审计 run-1（update-seeds.unpinned-mutable-blob.value-blind-diff）配套闸：种子 blob 直喂计费
（resolver → metering::cost），换 blob 不记账、或记账后忘提交 blob，都在这里被拦下。
用法：python3 scripts/check-seed-digests.py   （CI check job 与 update-seeds.sh 开跑时各跑一次）
"""
import hashlib
import re
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
LEDGER = REPO / "crates/fflocore-discovery/data/SEED-SOURCES.md"
DATA_DIR = LEDGER.parent

# 账本行形：| `models.dev.json` | `<sha256>` | <ref> | <date> |
ROW = re.compile(r"^\|\s*`([^`]+)`\s*\|\s*`?([0-9a-f]{64})`?")


def parse_ledger():
    entries = {}
    for line in LEDGER.read_text(encoding="utf-8").splitlines():
        m = ROW.match(line.strip())
        if m:
            entries[m.group(1)] = m.group(2)
    return entries


def main() -> int:
    ledger = parse_ledger()
    if not ledger:
        print(f"✗ {LEDGER} 中未解析到任何摘要账本行（| `<file>` | `<sha256>` | ...）", file=sys.stderr)
        return 1
    # 账本里登记的文件必须真实存在（防止把 blob 删了账还挂着）。
    rc = 0
    for blob, expected in sorted(ledger.items()):
        path = DATA_DIR / blob
        if not path.is_file():
            print(f"✗ {blob}: 账本有登记但文件不存在", file=sys.stderr)
            rc = 1
            continue
        actual = hashlib.sha256(path.read_bytes()).hexdigest()
        if actual != expected:
            print(
                f"✗ {blob}: 仓库内 sha256={actual} ≠ 账本登记 {expected}\n"
                f"  两种可能：① 刷新后忘了把新摘要记入 SEED-SOURCES.md；② blob 与账本被分别改动。\n"
                f"  处理：人工核对上游内容后更新账本（采纳），或 git checkout 还原 blob（拒绝）。",
                file=sys.stderr,
            )
            rc = 1
        else:
            print(f"✓ {blob}: sha256 与账本一致")
    # 反向闸：data/ 下的种子 blob 必须全部记账（新增 blob 走人工账本登记，不许静默混入）。
    tracked_blobs = {"models.dev.json", "litellm_model_prices.json"}
    for blob in tracked_blobs:
        if blob not in ledger:
            print(f"✗ {blob}: 存在于 data/ 但未登记进摘要账本", file=sys.stderr)
            rc = 1
    if rc == 0:
        print("✓ 种子摘要账本与 blob 全部一致")
    return rc


if __name__ == "__main__":
    sys.exit(main())
