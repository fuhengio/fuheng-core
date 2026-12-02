#!/usr/bin/env bash
# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
#
# 平台自身的资源占用（H4：2 核 4GB 机器上空闲时内存不超过 1.5GB、CPU 不超过 0.3 核）。
# 在装好符衡、没有业务负载时运行；按进程统计 PSS（共享页按比例分摊），CPU 取 60 秒平均。
# 用法：sudo bash scripts/measure.sh [采样秒数，默认 60]
set -uo pipefail
SECS="${1:-60}"
pss_of() { local t=0; for p in "$@"; do t=$((t + $(awk '/^Pss:/ {s+=$2} END {print s+0}' "/proc/$p/smaps_rollup" 2>/dev/null || echo 0))); done; echo $((t / 1024)); }
ticks_of() { local t=0; for p in "$@"; do t=$((t + $(awk '{print $14+$15}' "/proc/$p/stat" 2>/dev/null || echo 0))); done; echo $t; }

# 平台组件：k3s 服务端（内含 API、调度、kubelet）、containerd、各容器的 shim、符衡自己的进程
server_pids=$(pgrep -f 'k3s (server|agent)'; pgrep -x containerd)
shim_pids=$(pgrep -f containerd-shim)
k3s_pids="$server_pids $shim_pids"
fh_pids=$(pgrep -x fuheng-kernel; pgrep -x pg-hosted; pgrep -x kv-hosted; pgrep -x fuheng-gateway)
sys_pids=$(for ns in kube-system; do k3s kubectl -n $ns get pod -o jsonpath='{range .items[*]}{.metadata.uid}{"\n"}{end}' 2>/dev/null; done |
  while read -r uid; do grep -lE "$uid|${uid//-/_}" /proc/[0-9]*/cgroup 2>/dev/null | cut -d/ -f3; done | sort -u)

t0_all=$(ticks_of $k3s_pids $fh_pids $sys_pids); sleep "$SECS"; t1_all=$(ticks_of $k3s_pids $fh_pids $sys_pids)
hz=$(getconf CLK_TCK)
cpu=$(echo "scale=3; ($t1_all - $t0_all) / $hz / $SECS" | bc)

echo "机器：$(nproc) 核，内存 $(awk '/MemTotal/ {printf "%d MB", $2/1024}' /proc/meminfo)，$(. /etc/os-release; echo "$PRETTY_NAME")"
echo "k3s 服务端         PSS $(pss_of $server_pids) MiB（API、调度、kubelet、containerd）"
echo "容器 shim          PSS $(pss_of $shim_pids) MiB（$(echo $shim_pids | wc -w) 个，每个运行中的 Pod 一个）"
echo "kube-system 组件   PSS $(pss_of $sys_pids) MiB（CoreDNS、metrics-server、存储供给等）"
echo "符衡组件           PSS $(pss_of $fh_pids) MiB（内核、两个参考能力包、入口网关）"
total=$(pss_of $k3s_pids $fh_pids $sys_pids)
echo "平台合计           PSS ${total} MiB（目标 ≤ 1536 MiB）"
echo "平台 CPU           ${cpu} 核（${SECS} 秒平均，目标 ≤ 0.3 核）"
echo "整机已用内存       $(free -m | awk '/Mem:/ {print $3}') MiB（含页缓存以外的全部进程）"
