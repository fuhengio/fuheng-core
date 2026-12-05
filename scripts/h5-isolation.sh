#!/usr/bin/env bash
# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
#
# H5 性能隔离测量（压测机，与被测机分开，避免压测程序自己抢被测机的 CPU）。
# 每一轮：先测安静租户的基线（每秒 10 次），再用 wrk 压满嘈杂租户、同时再测安静租户，得到这一轮的 P99 增幅。
# 测多轮，按增幅的中位数判断（单轮的 P99 只由最慢的少数几次决定，波动大）。
# 通过标准：增幅的中位数不超过 50%，且所有轮次里安静租户没有失败的请求。
# 前提：被测机上已运行 scripts/h5-setup.sh，并把根证书拷到本机；本机装有 wrk 和 python3。
# 用法：bash scripts/h5-isolation.sh <被测机地址> <根证书> [基础域名，默认 fuheng.local] [每段秒数，默认 180] [轮数，默认 5]
set -uo pipefail
cd "$(dirname "$0")/.."
IP=$1; CA=$2; BASE=${3:-fuheng.local}; SECS=${4:-180}; ROUNDS=${5:-5}
QUIET=guestbook-board-dev.acme.$BASE
NOISY=guestbook-shop-dev.globex.$BASE
probe() { python3 scripts/latency_probe.py "$QUIET" 10 "$SECS" --ip "$IP" --ca "$CA"; }
grep -q " $NOISY" /etc/hosts 2>/dev/null || echo "$IP $NOISY" >> /etc/hosts
RESULTS=$(mktemp)

for r in $(seq 1 "$ROUNDS"); do
  base=$(probe)
  wrk -t2 -c64 -d$((SECS + 25))s "https://$NOISY/" > /tmp/h5-wrk.txt 2>&1 &
  sleep 15
  stress=$(probe)
  wait
  non2xx=$(grep -E 'Non-2xx' /tmp/h5-wrk.txt | awk '{print $NF}')
  noisy="$(grep -E 'Requests/sec' /tmp/h5-wrk.txt | awk '{print $2}') 次/秒，非 2xx ${non2xx:-0} 次"
  echo "第 $r 轮  基线：$base"
  echo "        压力：$stress；嘈杂租户 $noisy"
  echo "$base|$stress" >> "$RESULTS"
done

python3 - "$RESULTS" <<'PY'
import re, statistics, sys
rows = [l.rstrip("\n").split("|") for l in open(sys.argv[1], encoding="utf-8") if "|" in l]
p99 = lambda s: float(re.search(r"P99 ([\d.]+)", s).group(1))
fails = lambda s: int(re.search(r"失败 (\d+)", s).group(1))
# 耗时只精确到 0.1 ms，增幅按 0.1% 取整再比较，避免浮点误差（如 3.8→5.7 ms 算出 50.000000000000014%）
incs = [round((p99(s) - p99(b)) / p99(b) * 100, 1) for b, s in rows]
failed = sum(fails(b) + fails(s) for b, s in rows)
med = statistics.median(incs)
ok = med <= 50 and failed == 0
print(f"H5：{len(rows)} 轮的 P99 增幅 {'、'.join(f'{i:.0f}%' for i in incs)}；中位数 {med:.0f}%（目标 ≤ 50%）；"
      f"安静租户失败 {failed} 次（目标 0）；{'通过' if ok else '未通过'}")
PY
rm -f "$RESULTS"
