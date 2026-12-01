#!/usr/bin/env bash
# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
#
# S4 摸底测试：启动 Redis 适配器，由模拟内核逐条检验契约生命周期语义。
# 用法：bash test.sh <构建目录，内含 adapter 和 probe>
set -uo pipefail
BIN="$1"
export KUBECONFIG=/etc/rancher/k3s/k3s.yaml
NS=f-acme-demo-dev
kubectl create namespace $NS --dry-run=client -o yaml | kubectl apply -f - >/dev/null
kubectl -n $NS delete deploy,svc redis-s4 --ignore-not-found >/dev/null 2>&1
k3s crictl pull docker.io/library/redis:7-alpine >/dev/null 2>&1 && echo "镜像已就绪" || echo "镜像拉取失败"

"$BIN/adapter" >/tmp/s4-adapter.log 2>&1 &
PID=$!
sleep 2
kill -0 $PID 2>/dev/null || { echo "适配器启动失败"; cat /tmp/s4-adapter.log; exit 1; }

"$BIN/probe"

echo "--- 适配器空闲内存"
awk '/^Pss:/{printf "  PSS %.1f MiB\n", $2/1024}' /proc/$PID/smaps_rollup
kill $PID; wait $PID 2>/dev/null
