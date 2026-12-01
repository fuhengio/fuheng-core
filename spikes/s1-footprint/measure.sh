#!/usr/bin/env bash
# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
#
# S1 摸底：测量 k3s 及其系统组件的内存与磁盘占用。
# 内存用 PSS（按比例分摊共享内存），避免共享库被重复计算。
# 用法：sudo bash measure.sh [采样次数，默认 6] [间隔秒数，默认 10]
set -euo pipefail

SAMPLES="${1:-6}"
INTERVAL="${2:-10}"
export KUBECONFIG=/etc/rancher/k3s/k3s.yaml

pss_kib() {  # 汇总一组进程的 PSS，单位 KiB
  local total=0 v
  for pid in "$@"; do
    v=$(awk '/^Pss:/{print $2}' "/proc/$pid/smaps_rollup" 2>/dev/null || echo 0)
    total=$((total + ${v:-0}))
  done
  echo "$total"
}

classify() {  # 按进程归属分组：k3s 主进程、containerd、容器内进程
  K3S=(); CTRD=(); PODS=()
  for p in /proc/[0-9]*; do
    pid=${p#/proc/}
    exe=$(readlink "$p/exe" 2>/dev/null || true)
    cg=$(cat "$p/cgroup" 2>/dev/null || true)
    case "$exe" in
      */k3s|*/k3s-server) K3S+=("$pid"); continue ;;
      *containerd-shim*|*/containerd) CTRD+=("$pid"); continue ;;
    esac
    if grep -q "kubepods" <<<"$cg"; then PODS+=("$pid"); fi
  done
}

echo "== 版本 =="
k3s --version | head -1
uname -r
echo "cgroup: $(stat -fc %T /sys/fs/cgroup)"
echo

echo "== 采样：每 ${INTERVAL} 秒一次，共 ${SAMPLES} 次（单位 MiB）=="
printf "%-6s %10s %12s %10s %10s\n" "次" "k3s主进程" "containerd" "容器进程" "合计"
sum_total=0; max_total=0
for i in $(seq 1 "$SAMPLES"); do
  classify
  a=$(( $(pss_kib "${K3S[@]}") / 1024 ))
  b=$(( $(pss_kib "${CTRD[@]}") / 1024 ))
  c=$(( $(pss_kib "${PODS[@]}") / 1024 ))
  t=$((a + b + c))
  sum_total=$((sum_total + t)); [ "$t" -gt "$max_total" ] && max_total=$t
  printf "%-6s %10s %12s %10s %10s\n" "$i" "$a" "$b" "$c" "$t"
  [ "$i" -lt "$SAMPLES" ] && sleep "$INTERVAL"
done
echo "平均合计: $((sum_total / SAMPLES)) MiB，最大: ${max_total} MiB"
echo

echo "== 各 Pod 的内存（来自 metrics-server，单位 Mi）=="
kubectl top pods -A --no-headers 2>/dev/null | awk '{printf "  %-45s %s\n", $1"/"$2, $4}' || echo "  metrics-server 未就绪"
echo

echo "== 磁盘 =="
du -sh /usr/local/bin/k3s 2>/dev/null | awk '{print "k3s 可执行文件: " $1}'
du -sh /var/lib/rancher/k3s 2>/dev/null | awk '{print "k3s 数据目录: " $1}'
du -sh /var/lib/rancher/k3s/agent/containerd 2>/dev/null | awk '{print "  其中镜像与容器: " $1}'
