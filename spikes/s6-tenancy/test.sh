#!/usr/bin/env bash
# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
#
# S6 摸底：k3s 上的租户隔离。两个租户 ta、tb，各一个命名空间与一个 nginx 服务。
# 检验：网络默认拒绝、租户内互通、资源配额、权限隔离、CPU 压力下的资源公平。
# 只用本地已有的 nginx:1.27-alpine 镜像。用法：bash test.sh
set -uo pipefail
export KUBECONFIG=/etc/rancher/k3s/k3s.yaml
IMG=docker.io/library/nginx:1.27-alpine
PASS=0; TOTAL=0
check() { TOTAL=$((TOTAL+1)); if [ "$2" = "0" ]; then PASS=$((PASS+1)); echo "[通过] $1${3:+  —— $3}"; else echo "[失败] $1${3:+  —— $3}"; fi; }

for t in ta tb; do
  ns=f-$t-demo-prod
  kubectl delete namespace $ns --ignore-not-found --wait=true >/dev/null 2>&1
  kubectl create namespace $ns >/dev/null
  kubectl label namespace $ns fuheng.dev/tenant=$t fuheng.dev/project=demo fuheng.dev/env=prod >/dev/null
  # 每个租户的默认资源限制与配额
  cat <<YAML | kubectl -n $ns apply -f - >/dev/null
apiVersion: v1
kind: LimitRange
metadata: { name: defaults }
spec:
  limits:
    - type: Container
      default: { cpu: "500m", memory: 128Mi }
      defaultRequest: { cpu: "100m", memory: 64Mi }
---
apiVersion: v1
kind: ResourceQuota
metadata: { name: quota }
spec:
  hard: { requests.cpu: "1", limits.cpu: "2", limits.memory: 1Gi, pods: "10" }
---
apiVersion: v1
kind: ServiceAccount
metadata: { name: tenant-admin }
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata: { name: tenant-admin }
roleRef: { apiGroup: rbac.authorization.k8s.io, kind: ClusterRole, name: admin }
subjects: [ { kind: ServiceAccount, name: tenant-admin, namespace: $ns } ]
YAML
  kubectl -n $ns create deployment web --image=$IMG --replicas=1 >/dev/null
  kubectl -n $ns expose deployment web --port=80 >/dev/null
  kubectl -n $ns run client --image=$IMG --restart=Never --command -- sleep 3600 >/dev/null
done
for t in ta tb; do
  kubectl -n f-$t-demo-prod wait --for=condition=Available deploy/web --timeout=120s >/dev/null
  kubectl -n f-$t-demo-prod wait --for=condition=Ready pod/client --timeout=120s >/dev/null
done

reach() {  # $1 来源租户  $2 目标租户；返回 0 表示能访问
  kubectl -n f-$1-demo-prod exec client -- wget -q -T 3 -O /dev/null "http://web.f-$2-demo-prod.svc" >/dev/null 2>&1
}

echo "== 网络 =="
reach ta tb; base=$?
check "未加策略前，跨租户可以访问（作为对照）" $([ $base -eq 0 ] && echo 0 || echo 1)

for t in ta tb; do
  cat <<YAML | kubectl -n f-$t-demo-prod apply -f - >/dev/null
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: { name: tenant-isolation }
spec:
  podSelector: {}
  policyTypes: [Ingress]
  ingress:
    - from:
        - namespaceSelector:
            matchLabels: { fuheng.dev/tenant: $t }
YAML
done
sleep 5
reach ta tb; r1=$?; reach tb ta; r2=$?; reach ta ta; r3=$?; reach tb tb; r4=$?
check "加策略后，租户 ta 访问不到租户 tb" $([ $r1 -ne 0 ] && echo 0 || echo 1)
check "加策略后，租户 tb 访问不到租户 ta" $([ $r2 -ne 0 ] && echo 0 || echo 1)
check "租户内部仍然互通" $([ $r3 -eq 0 ] && [ $r4 -eq 0 ] && echo 0 || echo 1)

echo "== 配额 =="
out=$(kubectl -n f-ta-demo-prod run big --image=$IMG --restart=Never --overrides='{"spec":{"containers":[{"name":"big","image":"'$IMG'","resources":{"limits":{"cpu":"3","memory":"64Mi"},"requests":{"cpu":"100m","memory":"64Mi"}}}]}}' 2>&1)
check "超出配额的 Pod 被拒绝" $(grep -q "exceeded quota" <<<"$out" && echo 0 || echo 1) "$(grep -o 'exceeded quota[^,]*' <<<"$out" | head -1)"

echo "== 权限 =="
SA=system:serviceaccount:f-ta-demo-prod:tenant-admin
a=$(kubectl auth can-i list pods -n f-ta-demo-prod --as=$SA); b=$(kubectl auth can-i list pods -n f-tb-demo-prod --as=$SA)
c=$(kubectl auth can-i get pods/log -n f-tb-demo-prod --as=$SA); d=$(kubectl auth can-i list namespaces --as=$SA)
check "租户 ta 的管理员能管理自己的命名空间" $([ "$a" = yes ] && echo 0 || echo 1)
check "租户 ta 的管理员看不到租户 tb 的 Pod 和日志" $([ "$b" = no ] && [ "$c" = no ] && echo 0 || echo 1)
check "租户 ta 的管理员不能列出所有命名空间" $([ "$d" = no ] && echo 0 || echo 1)

echo "== 资源公平 =="
lat() {  # tb 自己访问自己 20 次的平均耗时（毫秒）
  kubectl -n f-tb-demo-prod exec client -- sh -c 'i=0; s=$(date +%s%N); while [ $i -lt 20 ]; do wget -q -T 3 -O /dev/null http://web; i=$((i+1)); done; e=$(date +%s%N); echo $(( (e-s)/20000000 ))'
}
before=$(lat)
# 租户 ta 起 4 个满负荷的 CPU 消耗进程（每个受 500m 的默认限制）
for i in 1 2 3 4; do
  kubectl -n f-ta-demo-prod run burn$i --image=$IMG --restart=Never --command -- sh -c 'while :; do :; done' >/dev/null 2>&1
done
sleep 15
running=$(kubectl -n f-ta-demo-prod get pods --no-headers 2>/dev/null | grep -c '^burn.*Running')
used=$(kubectl top pods -n f-ta-demo-prod --no-headers 2>/dev/null | awk '/^burn/{gsub("m","",$2); s+=$2} END{print s+0}')
after=$(lat)
echo "  租户 ta 的压力进程：运行中 $running 个，合计占用 CPU ${used}m（配额上限 limits.cpu=2）"
echo "  租户 tb 的访问耗时：压力前 ${before} 毫秒，压力中 ${after} 毫秒"
check "租户 ta 的 CPU 被限制在配额之内" $([ "${used:-0}" -le 2100 ] && echo 0 || echo 1)
check "租户 ta 满负荷时，租户 tb 的访问耗时增加不超过 3 倍" $([ "$after" -le $(( before * 3 + 5 )) ] && echo 0 || echo 1)

echo
echo "合计 $PASS/$TOTAL 项通过"
for t in ta tb; do kubectl delete namespace f-$t-demo-prod --wait=false >/dev/null; done
