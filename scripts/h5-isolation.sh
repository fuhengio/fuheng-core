#!/usr/bin/env bash
# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
#
# H5 性能隔离测量（压测机，与被测机分开，避免压测程序自己抢被测机的 CPU）。
# 安静租户每秒 10 次访问自己的留言板，先测基线；再用 wrk 压满嘈杂租户的留言板，同时再测安静租户。
# 通过标准：安静租户的 P99 增幅不超过 50%，且没有失败的请求。
# 前提：被测机上已运行 scripts/h5-setup.sh，并把根证书拷到本机；本机装有 wrk 和 python3。
# 用法：bash scripts/h5-isolation.sh <被测机地址> <根证书> [基础域名，默认 fuheng.local] [测量秒数，默认 60]
set -uo pipefail
cd "$(dirname "$0")/.."
IP=$1; CA=$2; BASE=${3:-fuheng.local}; SECS=${4:-60}
QUIET=guestbook-board-dev.acme.$BASE
NOISY=guestbook-shop-dev.globex.$BASE
probe() { python3 scripts/latency_probe.py "$QUIET" 10 "$SECS" --ip "$IP" --ca "$CA"; }
grep -q " $NOISY" /etc/hosts 2>/dev/null || echo "$IP $NOISY" >> /etc/hosts

echo "== 基线：安静租户 10 次/秒，$SECS 秒"
base=$(probe); echo "$base"
echo "== 压力下：wrk 压满嘈杂租户，同时测安静租户"
wrk -t2 -c64 -d$((SECS + 30))s "https://$NOISY/" > /tmp/h5-wrk.txt 2>&1 &
sleep 20
stress=$(probe); echo "$stress"
wait
echo "嘈杂租户：$(grep -E 'Requests/sec' /tmp/h5-wrk.txt | tr -s ' ')；$(grep -E 'Non-2xx' /tmp/h5-wrk.txt | tr -s ' ' || echo '全部 2xx')"
python3 - "$base" "$stress" <<'PY'
import re, sys
p99 = lambda s: float(re.search(r"P99 ([\d.]+)", s).group(1))
fails = lambda s: int(re.search(r"失败 (\d+)", s).group(1))
b, s = p99(sys.argv[1]), p99(sys.argv[2])
inc = (s - b) / b * 100
ok = inc <= 50 and fails(sys.argv[2]) == 0
print(f"H5：P99 {b:.1f} → {s:.1f} ms，增幅 {inc:.0f}%（目标 ≤ 50%）；压力下失败 {fails(sys.argv[2])} 次（目标 0）；{'通过' if ok else '未通过'}")
PY
