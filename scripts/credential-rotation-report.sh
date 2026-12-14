#!/usr/bin/env bash
#
# 凭证轮换账号级失败率报告（承 #384 逐请求轮换 + #390 账号级可观测）。
# 从网关 /metrics 读 fflocore_credential_rotation_total{slot} 与
# fflocore_credential_rotation_error_total{slot,reason}，按 slot 汇总成一张表
# （使用数 / 各 reason 失败数 / 失败率），供回答「上游是模型级共享限流还是 per-key 限流」：
#   - 轮换保证各 slot 使用数近似均匀，故直接比 rate_limited 计数即可；
#   - rate_limited 各 slot 相近（同涨同落）→ 更像模型级/账号组共享限流；
#   - rate_limited 集中在个别 slot、其余干净 → 更像 per-key 独立限流。
#
# 口径注意（与 ingress.rs record_rotation_outcome 同源，读数前先懂）：
#   - 成功、外层超时不记 error（超时非账号信号）；
#   - 账号 429 被链内 failover 救活、请求最终成功 → 不计 error（保守，会低估 per-key 429）；
#   - counter 自进程启动累计，网关重启即清零——跨天对比请定期 `curl …/metrics > 快照.txt`
#     存档，再拿本脚本读快照文件对比。
#
# 用法：
#   scripts/credential-rotation-report.sh                          # 默认读 http://127.0.0.1:9999/metrics
#   scripts/credential-rotation-report.sh http://host:port/metrics # 指定网关
#   scripts/credential-rotation-report.sh path/to/metrics快照.txt   # 读离线快照

set -euo pipefail

SRC="${1:-http://127.0.0.1:9999/metrics}"

if [[ "$SRC" == http://* || "$SRC" == https://* ]]; then
  command -v curl >/dev/null || { echo "需要 curl" >&2; exit 1; }
  METRICS="$(curl -sf -m 10 "$SRC")" || { echo "抓取 $SRC 失败（网关没起？）" >&2; exit 1; }
else
  [[ -r "$SRC" ]] || { echo "读不到文件 $SRC" >&2; exit 1; }
  METRICS="$(cat "$SRC")"
fi

echo "# 凭证轮换账号级报告 — 源: $SRC"
echo

awk '
  # 标签顺序无关地抽取 label 值
  function label(name,    m) {
    if (match($0, name "=\"[^\"]*\"")) {
      m = substr($0, RSTART, RLENGTH)
      sub(name "=\"", "", m); sub("\"$", "", m)
      return m
    }
    return ""
  }
  /^fflocore_credential_rotation_total\{/ {
    s = label("slot"); used[s] += $NF; slots[s] = 1; next
  }
  /^fflocore_credential_rotation_error_total\{/ {
    s = label("slot"); r = label("reason")
    err[s "\034" r] += $NF; errtot[s] += $NF; slots[s] = 1
    if (r == "rate_limited") rl[s] += $NF
    next
  }
  END {
    if (length(slots) == 0) {
      print "（无 credential_rotation 指标——轮换未启用，或网关重启后还没有流量）"
      exit
    }
    # slot 名排序（插入排序：BSD awk 无 asorti，slot 数量个位数）
    n = 0
    for (s in slots) { n++; order[n] = s }
    for (i = 2; i <= n; i++) {
      v = order[i]; j = i - 1
      while (j >= 1 && order[j] > v) { order[j + 1] = order[j]; j-- }
      order[j + 1] = v
    }
    printf "%-28s %8s %14s %15s %16s %10s\n", "slot", "used", "rate_limited", "account_error", "upstream_error", "err_rate"
    tot_used = 0; tot_err = 0; tot_rl = 0
    for (i = 1; i <= n; i++) {
      s = order[i]
      u = used[s] + 0; e = errtot[s] + 0
      rate = (u > 0) ? sprintf("%.1f%%", 100 * e / u) : "-"
      printf "%-28s %8d %14d %15d %16d %10s\n", s, u, \
        err[s "\034rate_limited"] + 0, err[s "\034account_error"] + 0, \
        err[s "\034upstream_error"] + 0, rate
      tot_used += u; tot_err += e; tot_rl += rl[s] + 0
      tot_ae += err[s "\034account_error"] + 0
      tot_ue += err[s "\034upstream_error"] + 0
      if (rl[s] + 0 > 0) rl_hit++
      if (rl[s] + 0 > rl_max) rl_max = rl[s] + 0
    }
    printf "%-28s %8d %14d %15d %16d %10s\n", "TOTAL", tot_used, tot_rl, tot_ae, tot_ue, \
      (tot_used > 0) ? sprintf("%.1f%%", 100 * tot_err / tot_used) : "-"
    print ""
    # 判读提示（启发式，人工拍板）
    if (tot_rl == 0) {
      print "判读：尚无 rate_limited 数据——继续积累真实流量，或加大并发压到限流阈值再看。"
    } else if (rl_hit >= length(slots) * 0.7) {
      printf "判读：429 落在 %d/%d 个 slot 上（最多单 slot %d 次）——分布广，更像模型级/账号组共享限流。\n", rl_hit, length(slots), rl_max
    } else {
      printf "判读：429 集中在 %d/%d 个 slot（最多单 slot %d 次）——更像 per-key 独立限流。\n", rl_hit, length(slots), rl_max
    }
    print "（口径：failover 救活的 429 不计入，per-key 429 会被低估——结论存疑时看网关日志对时间轴。）"
  }
' <<<"$METRICS"
