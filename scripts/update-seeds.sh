#!/usr/bin/env bash
#
# 重抓发现层的 vendored 种子快照（models.dev + LiteLLM），并打印漂移 diff，供人工核对后采纳。
# 「不定期」按需手动运行——这两个上游是持续增长的社区库（见 crates/fflocore-discovery/data/SEED-SOURCES.md）。
#
# 边界：
#   - 只刷新 models.dev / LiteLLM 这两个**可抓取的** blob。
#   - **绝不**触碰 config/discovery/native_prices.cn.toml（国产 RMB 原生价，人工闸 curated）或 overrides.toml（人工 override）。
#   - 失败/JSON 非法 → 不覆盖现有文件（先下到临时文件校验，过了才原子替换）。
#
# 审计 run-1（update-seeds.unpinned-mutable-blob.value-blind-diff）后的两条硬闸：
#   1) **摘要账本闸**：下载 blob 的 sha256 必须已登记在 data/SEED-SOURCES.md 的「刷新摘要账本」表里
#      才允许替换——未记账 → 打印摘要并拒绝（采纳 = 把新摘要记入该已提交文件，人工闸落到显式 diff）。
#      脚本开跑时还先校验「仓库内 blob ↔ 账本」一致（防账本/blob 漂移）。
#   2) **值感知 diff**：除 provider/模型增减外，显式打印已有条目的价格/协议旗标原地变更——
#      此前 diff 只比 key 集合，上游被投毒改价时人工闸全绿（计费直喂 cost()）。
#
# 跑完务必：
#   1) 看下方 diff（含值级变更），确认无异常下架/锐减/可疑改价；
#   2) 把新 blob 的 sha256 记入 SEED-SOURCES.md 摘要账本（脚本已强制的采纳动作）；
#   3) cargo test -p fflocore-discovery（解析守卫）+ cargo test -p fflocore-gateway --lib get_models（含 seed_slug_for 映射守卫）；
#   4) 若新增/改名了 provider，按测试提示更新 crates/fflocore-gateway/src/admin/catalog.rs 的 seed_slug_for；
#   5) 更新 SEED-SOURCES.md 的「取回日期」。

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DATA_DIR="$REPO_ROOT/crates/fflocore-discovery/data"
LEDGER="$DATA_DIR/SEED-SOURCES.md"
CHECK_SCRIPT="$REPO_ROOT/scripts/check-seed-digests.py"

MODELS_DEV_URL="https://models.dev/api.json"
LITELLM_URL="https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json"

command -v curl >/dev/null || { echo "需要 curl" >&2; exit 1; }
command -v python3 >/dev/null || { echo "需要 python3" >&2; exit 1; }
command -v shasum >/dev/null || command -v sha256sum >/dev/null || { echo "需要 shasum 或 sha256sum" >&2; exit 1; }

sha256_of() {
  if command -v shasum >/dev/null; then shasum -a 256 "$1" | awk '{print $1}'; else sha256sum "$1" | awk '{print $1}'; fi
}

# 闸 0：仓库内 blob ↔ 账本先对齐（漂移即中止，先人工核账）。
python3 "$CHECK_SCRIPT"

# ledger_digest <blob 文件名> → 该文件在账本中登记的 sha256（未登记 → 空）。
ledger_digest() {
  python3 - "$1" "$LEDGER" <<'PY'
import re, sys
blob, ledger = sys.argv[1], sys.argv[2]
for line in open(ledger, encoding="utf-8"):
    if not line.strip().startswith("| `"):
        continue
    cells = [c.strip() for c in line.strip().strip("|").split("|")]
    if len(cells) >= 2 and cells[0].strip("`") == blob:
        m = re.fullmatch(r"[0-9a-f]{64}", cells[1].strip("`"))
        print(cells[1].strip("`") if m else "")
        break
PY
}

# fetch_and_diff <kind: modelsdev|litellm> <url> <dest> <blob 文件名>
fetch_and_diff() {
  local kind="$1" url="$2" dest="$3" blob="$4"
  local tmp
  tmp="$(mktemp)" || { echo "✗ mktemp 失败（磁盘满？），跳过 $kind" >&2; return 1; }
  trap 'rm -f "${tmp:-}"' RETURN

  echo "→ 抓取 $kind: $url"
  if ! curl -fsSL --max-time 120 "$url" -o "$tmp"; then
    echo "✗ 下载失败，保留现有 $dest 不变" >&2
    return 1
  fi
  if ! python3 -c "import json,sys; json.load(open(sys.argv[1]))" "$tmp"; then
    echo "✗ 下载内容非合法 JSON，保留现有 $dest 不变" >&2
    return 1
  fi

  # 闸 1：摘要账本——未登记的下载内容一律不落地（采纳 = 把 sha256 记入 SEED-SOURCES.md 后重跑）。
  local new_digest
  new_digest="$(sha256_of "$tmp")"
  local recorded
  recorded="$(ledger_digest "$blob")"
  if [ "$new_digest" != "$recorded" ]; then
    echo "✗ $blob 的下载快照未登记（下载 sha256 = $new_digest，账本 = ${recorded:-<无>}）" >&2
    echo "  采纳流程：人工核对上游内容后，把上面的 sha256 记入 $LEDGER" >&2
    echo "  「刷新摘要账本」表对应行（含上游 ref），再重跑本脚本。" >&2
    return 1
  fi

  if [ -f "$dest" ]; then
    if ! python3 - "$kind" "$dest" "$tmp" <<'PY'
import json, sys
kind, old_path, new_path = sys.argv[1], sys.argv[2], sys.argv[3]
old = json.load(open(old_path)); new = json.load(open(new_path))

def fmt(v):
    if isinstance(v, float):
        return f"{v:g}"
    return str(v)

LITELLM_PRICE_FIELDS = [
    "input_cost_per_token", "output_cost_per_token", "output_cost_per_second",
    "cache_read_input_token_cost", "cache_write_input_token_cost", "mode",
]
MODELSDEV_COST_FIELDS = ["input", "output", "cache_read", "cache_write"]
MAX_LINES = 40

def print_value_changes(title, changes):
    if not changes:
        print(f"  ~ {title}: 0（已有条目无值级变更）")
        return
    print(f"  ~ {title}: {len(changes)} 项**值级变更**（人工闸重点核对，尤其价格）")
    for line in changes[:MAX_LINES]:
        print(f"      {line}")
    if len(changes) > MAX_LINES:
        print(f"      …(+{len(changes) - MAX_LINES} 条)")

if kind == "modelsdev":
    def modelsdev_index(d):
        # {(provider, model): cost_dict}——cost 缺失记 {}，便于「补价/删价」也显形。
        return {
            (p, m): ((v.get("models") or {}).get(m) or {}).get("cost") or {}
            for p, v in d.items() for m in (v.get("models") or {})
        }
    op = set(old.keys()); np_ = set(new.keys())
    om = {(p, m) for p, v in old.items() for m in (v.get("models") or {})}
    nm = {(p, m) for p, v in new.items() for m in (v.get("models") or {})}
    print(f"  providers: {len(op)} → {len(np_)}   models: {len(om)} → {len(nm)}")
    add_p, del_p = sorted(np_ - op), sorted(op - np_)
    if add_p: print(f"  + provider 新增({len(add_p)}): {', '.join(add_p)}")
    if del_p: print(f"  - provider 移除({len(del_p)}): {', '.join(del_p)}")
    add_m, del_m = nm - om, om - nm
    if add_m: print(f"  + 模型新增: {len(add_m)}")
    if del_m:
        print(f"  - 模型移除: {len(del_m)}")
        for p, m in sorted(del_m)[:30]:
            print(f"      {p}/{m}")
        if len(del_m) > 30:
            print(f"      …(+{len(del_m) - 30} 条)")
    oi, ni = modelsdev_index(old), modelsdev_index(new)
    changes = []
    for key in sorted(set(oi) & set(ni)):
        oc, nc = oi[key], ni[key]
        for f in MODELSDEV_COST_FIELDS:
            if oc.get(f) != nc.get(f):
                changes.append(f"{key[0]}/{key[1]} cost.{f}: {fmt(oc.get(f))} → {fmt(nc.get(f))}")
    print_value_changes("已有模型值级变更", changes)
else:  # litellm: 扁平 {model: {...}}，含 sample_spec 占位
    ok, nk = set(old.keys()), set(new.keys())
    print(f"  entries: {len(ok)} → {len(nk)}")
    add, dele = sorted(nk - ok), sorted(ok - nk)
    if add: print(f"  + 新增: {len(add)}")
    if dele:
        print(f"  - 移除: {len(dele)}")
        for k in dele[:30]:
            print(f"      {k}")
        if len(dele) > 30:
            print(f"      …(+{len(dele) - 30} 条)")
    changes = []
    for k in sorted(ok & nk):
        for f in LITELLM_PRICE_FIELDS:
            if old[k].get(f) != new[k].get(f):
                changes.append(f"{k} {f}: {fmt(old[k].get(f))} → {fmt(new[k].get(f))}")
    print_value_changes("已有条目值级变更", changes)
PY
    then
      echo "✗ diff 计算失败，保留现有 $dest 不变" >&2
      return 1
    fi
  else
    echo "  (无现有文件，首次落地)"
  fi

  mv "$tmp" "$dest"
  trap - RETURN
  echo "✓ 写入 $dest"
  echo
}

echo "=== 重抓发现层种子快照 → $DATA_DIR ==="
echo
# 两个 blob 相互独立：一个失败不影响另一个，也不跳过末尾核对清单（`|| rc=1` 吸收失败，避免 set -e 提前退出）。
rc=0
fetch_and_diff modelsdev "$MODELS_DEV_URL" "$DATA_DIR/models.dev.json" "models.dev.json" || rc=1
fetch_and_diff litellm "$LITELLM_URL" "$DATA_DIR/litellm_model_prices.json" "litellm_model_prices.json" || rc=1

cat <<'EOF'
=== 下一步（人工核对，勿跳过）===
1) 复核上方 diff（含值级变更）：provider/模型有无异常下架或锐减、已有条目有无可疑改价/旗标翻转
   （疑似上游抽风或投毒则别采纳，git checkout 还原）。
2) 把采纳的新 blob sha256 记入 SEED-SOURCES.md「刷新摘要账本」（脚本已强制：未记账的下载不会落地）。
3) 验证解析 + 映射守卫：
     cargo test -p fflocore-discovery
     cargo test -p fflocore-gateway --lib admin::tests   # 含 get_models + seed_slug_for 一致性守卫
   若守卫红，按提示更新 crates/fflocore-gateway/src/admin/catalog.rs 的 seed_slug_for。
4) 更新 SEED-SOURCES.md 的「取回日期」。
5) native_prices.cn.toml / overrides.toml 为人工 curated，本脚本未动，勿被本次刷新覆盖。
EOF

exit "$rc"
