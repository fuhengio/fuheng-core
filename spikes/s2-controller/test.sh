#!/usr/bin/env bash
# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
#
# S2 摸底测试：启动控制器，提交一个 App，测量从提交到就绪的耗时、控制器内存，以及删除后的级联清理。
# 前提：已安装 S3 生成的 App CRD。用法：bash test.sh <控制器可执行文件> [镜像]
set -uo pipefail
BIN="$1"
IMAGE="${2:-docker.io/library/nginx:1.27-alpine}"
NS=f-acme-demo-prod
export KUBECONFIG=/etc/rancher/k3s/k3s.yaml

kubectl create namespace $NS --dry-run=client -o yaml | kubectl apply -f - >/dev/null
kubectl -n $NS delete app web --ignore-not-found --wait=true >/dev/null 2>&1

# 先把镜像拉到本地，排除首次下载镜像的耗时
k3s crictl pull "$IMAGE" >/dev/null 2>&1 && echo "镜像已就绪: $IMAGE" || echo "镜像拉取失败: $IMAGE"

"$BIN" >/tmp/s2-controller.log 2>&1 &
PID=$!
sleep 3
kill -0 $PID 2>/dev/null || { echo "控制器启动失败"; cat /tmp/s2-controller.log; exit 1; }

start=$(date +%s.%N)
cat <<YAML | kubectl apply --validate=strict -f - >/dev/null
apiVersion: fuheng.dev/v0
kind: App
metadata:
  name: web
  namespace: $NS
spec:
  source: { type: image, image: "$IMAGE" }
  ports:
    - { name: http, port: 80 }
  replicas: { min: 2, max: 3 }
  env:
    - { name: GREETING, value: hello }
YAML
t_deploy=""; t_ready=""
for i in $(seq 1 600); do
  [ -z "$t_deploy" ] && kubectl -n $NS get deploy web >/dev/null 2>&1 && t_deploy=$(date +%s.%N)
  phase=$(kubectl -n $NS get app web -o jsonpath='{.status.phase}' 2>/dev/null)
  [ "$phase" = "Running" ] && { t_ready=$(date +%s.%N); break; }
  sleep 0.2
done
awk -v s="$start" -v d="$t_deploy" -v r="$t_ready" 'BEGIN{
  printf "提交到 Deployment 创建: %.2f 秒\n", d-s;
  if (r != "") printf "提交到应用就绪（2 个副本运行，状态写回 App）: %.2f 秒\n", r-s; else print "120 秒内未就绪" }'

echo "--- 控制器创建的资源"
kubectl -n $NS get deploy,svc,pods -l app.kubernetes.io/managed-by=fuheng-kernel --no-headers 2>/dev/null | awk '{print "  " $1, $2, $3}'
kubectl -n $NS get app web -o jsonpath='{"  App 状态: "}{.status.phase}{"，就绪副本 "}{.status.readyReplicas}{"\n"}'

sleep 20
echo "--- 控制器空闲内存"
awk '/^Pss:/{printf "  PSS %.1f MiB\n", $2/1024} /^Rss:/{printf "  RSS %.1f MiB\n", $2/1024}' /proc/$PID/smaps_rollup

echo "--- 改副本数（2 → 3），测量协调耗时"
s2=$(date +%s.%N)
kubectl -n $NS patch app web --type=merge -p '{"spec":{"replicas":{"min":3,"max":3}}}' >/dev/null
for i in $(seq 1 300); do
  [ "$(kubectl -n $NS get deploy web -o jsonpath='{.spec.replicas}')" = "3" ] && break; sleep 0.1
done
awk -v s="$s2" -v e="$(date +%s.%N)" 'BEGIN{printf "  修改到 Deployment 更新: %.2f 秒\n", e-s}'

echo "--- 删除 App，检查级联清理"
kubectl -n $NS delete app web --wait=true >/dev/null
sleep 5
left=$(kubectl -n $NS get deploy,svc -l app.kubernetes.io/managed-by=fuheng-kernel --no-headers 2>/dev/null | wc -l)
echo "  删除后残留的 Deployment 与 Service: $left 个"

kill $PID; wait $PID 2>/dev/null
echo "--- 控制器日志（末尾）"; tail -5 /tmp/s2-controller.log | sed 's/^/  /'
