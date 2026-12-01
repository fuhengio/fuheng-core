#!/usr/bin/env bash
# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
#
# S6 摸底补测：资源公平。租户 ta 在配额内压满 6 个核，测租户 tb 的访问耗时变化。
# 计时在宿主机侧进行（容器里的 busybox 不支持纳秒计时）。用法：bash fairness.sh
set -uo pipefail
export KUBECONFIG=/etc/rancher/k3s/k3s.yaml
IMG=docker.io/library/nginx:1.27-alpine
N=200

for t in ta tb; do
  ns=f-$t-demo-prod
  kubectl delete namespace $ns --ignore-not-found --wait=true >/dev/null 2>&1
  kubectl create namespace $ns >/dev/null
  kubectl label namespace $ns fuheng.dev/tenant=$t >/dev/null
done
# 租户 ta：每个容器最多 1 核，合计最多 6 核
cat <<YAML | kubectl -n f-ta-demo-prod apply -f - >/dev/null
apiVersion: v1
kind: LimitRange
metadata: { name: defaults }
spec:
  limits: [ { type: Container, default: { cpu: "1", memory: 64Mi }, defaultRequest: { cpu: "100m", memory: 32Mi } } ]
---
apiVersion: v1
kind: ResourceQuota
metadata: { name: quota }
spec:
  hard: { limits.cpu: "6", pods: "10" }
YAML
# 对照组开关：TB_REQUEST=1 时给租户 tb 声明 CPU 请求量（保底份额）
if [ "${TB_REQUEST:-0}" = "1" ]; then
  cat <<YAML | kubectl -n f-tb-demo-prod apply -f - >/dev/null
apiVersion: v1
kind: LimitRange
metadata: { name: defaults }
spec:
  limits: [ { type: Container, default: { cpu: "1", memory: 64Mi }, defaultRequest: { cpu: "500m", memory: 32Mi } } ]
YAML
  echo "租户 tb：每个容器声明 0.5 核的 CPU 请求量"
else
  echo "租户 tb：未声明 CPU 请求量（尽力而为级别）"
fi
kubectl -n f-tb-demo-prod create deployment web --image=$IMG >/dev/null
kubectl -n f-tb-demo-prod expose deployment web --port=80 >/dev/null
kubectl -n f-tb-demo-prod run client --image=$IMG --restart=Never --command -- sleep 3600 >/dev/null
kubectl -n f-tb-demo-prod wait --for=condition=Available deploy/web --timeout=120s >/dev/null
kubectl -n f-tb-demo-prod wait --for=condition=Ready pod/client --timeout=120s >/dev/null

measure() {  # 返回 N 次访问的平均耗时（毫秒，保留两位小数）
  local s e
  s=$(date +%s%N)
  kubectl -n f-tb-demo-prod exec client -- sh -c "i=0; while [ \$i -lt $N ]; do wget -q -T 3 -O /dev/null http://web; i=\$((i+1)); done"
  e=$(date +%s%N)
  awk -v d=$((e - s)) -v n=$N 'BEGIN{printf "%.2f", d/n/1e6}'
}

measure >/dev/null   # 预热
b1=$(measure); b2=$(measure)
for i in $(seq 1 8); do
  kubectl -n f-ta-demo-prod run burn$i --image=$IMG --restart=Never --command -- sh -c 'while :; do :; done' >/dev/null 2>&1
done
sleep 20
running=$(kubectl -n f-ta-demo-prod get pods --no-headers | grep -c 'Running')
used=$(kubectl top pods -n f-ta-demo-prod --no-headers 2>/dev/null | awk '{gsub("m","",$2); s+=$2} END{print s+0}')
rejected=$(kubectl -n f-ta-demo-prod get events --no-headers 2>/dev/null | grep -c 'exceeded quota' || true)
a1=$(measure); a2=$(measure)

echo "宿主 CPU 核数: $(nproc)"
echo "租户 ta：申请 8 个压力进程，运行中 $running 个，合计占用 CPU ${used}m（配额 6 核）"
echo "租户 tb 每次访问的平均耗时（毫秒）：压力前 $b1、$b2；压力中 $a1、$a2"
awk -v b="$b1" -v b2="$b2" -v a="$a1" -v a2="$a2" 'BEGIN{bm=(b+b2)/2; am=(a+a2)/2; printf "增幅：%.0f%%\n", (am-bm)/bm*100}'
for t in ta tb; do kubectl delete namespace f-$t-demo-prod --wait=false >/dev/null; done
