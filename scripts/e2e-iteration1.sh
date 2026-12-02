#!/usr/bin/env bash
# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
#
# M1 迭代 1 端到端验收：写一份 App 描述，命令行提交，内核把它跑起来。
# 迭代 3 起每次提交都生成计划；这里以测试者本人身份批准（--approve），计划的审批另见 e2e-iteration3.sh。
# 前提：已运行 scripts/build-kernel-image.sh；KUBECONFIG 指向测试集群（会创建并删除 f-acme-*、f-globex-* 命名空间）。
# 用法：bash scripts/e2e-iteration1.sh
set -uo pipefail
cd "$(dirname "$0")/.."
FH=dist/fuheng
EX=examples/iteration1
NS=f-acme-shop-dev
pass=0; fail=0
ok()   { pass=$((pass + 1)); echo "  通过：$1"; }
bad()  { fail=$((fail + 1)); echo "  失败：$1"; }
step() { echo; echo "== $1"; }
check() { if eval "$2"; then ok "$1"; else bad "$1"; fi; }

step "0. 清理上一次运行的残留"
kubectl delete ns f-acme-shop-dev f-globex-shop-dev --ignore-not-found --wait=true >/dev/null 2>&1
ok "已清理"

step "1. 安装 CRD 与内核"
$FH install || { bad "fuheng install"; exit 1; }
ok "fuheng install"
KPOD=$(kubectl -n fuheng-system get pod -l app.kubernetes.io/name=fuheng-kernel -o jsonpath='{.items[0].metadata.name}')

step "2. 提交 App 并等待就绪"
t0=$(date +%s.%N)
$FH apply -f $EX/web.yaml --approve --wait --timeout 120
rc=$?; t1=$(date +%s.%N)
check "App web 在 120 秒内就绪（用时 $(printf '%.1f' "$(echo "$t1 - $t0" | bc)") 秒）" "[ $rc -eq 0 ]"
check "命名空间带租户、项目、环境标签" \
  "[ \"\$(kubectl get ns $NS -o jsonpath='{.metadata.labels.fuheng\.dev/tenant}/{.metadata.labels.fuheng\.dev/project}/{.metadata.labels.fuheng\.dev/env}')\" = acme/shop/dev ]"
check "Deployment 与 Service 挂在 App 名下（属主引用）" \
  "[ \"\$(kubectl -n $NS get deploy web -o jsonpath='{.metadata.ownerReferences[0].kind}/{.metadata.ownerReferences[0].controller}')\" = App/true ] && [ \"\$(kubectl -n $NS get svc web -o jsonpath='{.metadata.ownerReferences[0].kind}')\" = App ]"
check "健康检查、资源、PORT 环境变量已按描述生成" \
  "kubectl -n $NS get deploy web -o json | python3 -c 'import json,sys; c=json.load(sys.stdin)[\"spec\"][\"template\"][\"spec\"][\"containers\"][0]; assert c[\"readinessProbe\"][\"httpGet\"][\"path\"]==\"/\"; assert c[\"startupProbe\"][\"failureThreshold\"]==12; assert c[\"resources\"][\"limits\"][\"memory\"]==\"32Mi\"; assert {\"name\":\"PORT\",\"value\":\"80\"} in c[\"env\"]'"
IP=$(kubectl -n $NS get svc web -o jsonpath='{.spec.clusterIP}')
check "通过 Service 访问应用返回 200" "[ \"\$(curl -s -o /dev/null -w '%{http_code}' --max-time 5 http://$IP/)\" = 200 ]"
$FH get apps -t acme -p shop -e dev
$FH status app web -t acme -p shop -e dev

step "3. 修改描述后重新提交（副本数 1 → 2）"
$FH apply -f $EX/web-scaled.yaml --approve --wait --timeout 120
check "滚动到 2 个副本并就绪" "[ \"\$(kubectl -n $NS get app web -o jsonpath='{.status.readyReplicas}/{.status.desiredReplicas}')\" = 2/2 ]"
check "状态里的 observedGeneration 跟上最新提交" \
  "[ \"\$(kubectl -n $NS get app web -o jsonpath='{.status.observedGeneration}')\" = \"\$(kubectl -n $NS get app web -o jsonpath='{.metadata.generation}')\" ]"

step "4. 多租户：另一个租户里的同名应用"
$FH apply -f $EX/other-tenant.yaml --approve --wait --timeout 120
check "globex 的 web 就绪，且与 acme 的 web 分处不同命名空间" \
  "[ \"\$(kubectl -n f-globex-shop-dev get app web -o jsonpath='{.status.phase}')\" = Running ] && [ \"\$(kubectl -n $NS get app web -o jsonpath='{.status.phase}')\" = Running ]"

step "5. 提交时拒绝错误描述"
out=$($FH apply -f $EX/bad-field.yaml 2>&1); rc=$?; echo "$out" | sed 's/^/    /'
check "写错的字段名被拒绝（严格字段校验）" "[ $rc -ne 0 ] && grep -q '契约未定义的字段 .spec.replica' <<<\"\$out\""
out=$($FH apply -f $EX/bad-rule.yaml 2>&1); rc=$?; echo "$out" | sed 's/^/    /'
check "违反 CEL 规则被拒绝，并给出中文原因" "[ $rc -ne 0 ] && grep -q '副本数下限不得大于上限' <<<\"\$out\""
check "被拒绝的描述没有在集群里留下对象" "! kubectl -n $NS get app typo inverted >/dev/null 2>&1"

step "6. 尚不支持的能力：如实报告，不假装成功"
out=$($FH apply -f $EX/unsupported.yaml --approve --wait --timeout 30 2>&1); rc=$?; echo "$out" | sed 's/^/    /'
check "生成计划时就被拒绝，命令以失败退出" "[ $rc -ne 0 ] && grep -q '内核未生成计划' <<<\"\$out\""
check "说明里列出缺少的全部能力" "grep -q 'source.type=repo' <<<\"\$out\" && grep -q scaleToZero <<<\"\$out\" && grep -q init <<<\"\$out\""
check "没有创建对象和工作负载" "! kubectl -n $NS get app payment >/dev/null 2>&1 && ! kubectl -n $NS get deploy payment >/dev/null 2>&1"

step "7. 部署失败：给出原因并自动回滚"
out=$($FH apply -f $EX/bad-image.yaml --approve --wait --timeout 120 2>&1); rc=$?; echo "$out" | sed 's/^/    /'
check "镜像名不合法：计划失败并说明原因" "[ $rc -ne 0 ] && grep -q '镜像名称无效' <<<\"\$out\""
check "自动回滚：新建的 App 被撤回" "grep -q '已回滚到执行前的状态' <<<\"\$out\" && ! kubectl -n $NS get app broken >/dev/null 2>&1"

step "8. 删除 App：工作负载级联清理"
$FH delete app web -t acme -p shop -e dev --approve --wait --timeout 120
for i in $(seq 1 60); do kubectl -n $NS get deploy web >/dev/null 2>&1 || break; sleep 1; done
check "Deployment 与 Service 随 App 删除" "! kubectl -n $NS get deploy web >/dev/null 2>&1 && ! kubectl -n $NS get svc web >/dev/null 2>&1"
check "内核没有因删除报错（无 NotFound 告警）" "! kubectl -n fuheng-system logs deploy/fuheng-kernel | grep -q -E 'WARN|ERROR'"
kubectl -n fuheng-system logs deploy/fuheng-kernel | grep -E 'WARN|ERROR' | sed 's/^/    内核告警：/' | head -10
check "另一个租户的应用不受影响" "[ \"\$(kubectl -n f-globex-shop-dev get app web -o jsonpath='{.status.phase}')\" = Running ]"

step "9. 内核资源占用"
KPID=$(pgrep -f '^/fuheng-kernel' | head -1)
if [ -n "$KPID" ]; then
  pss=$(awk '/^Pss:/ {print $2}' /proc/$KPID/smaps_rollup)
  echo "  内核进程 PSS $((pss / 1024)) MiB（$pss KiB）"
  check "内核内存占用低于 64 MiB" "[ $pss -lt 65536 ]"
else
  echo "  在本机找不到内核进程（集群不在本机），跳过内存测量"
fi
check "内核没有重启" "[ \"\$(kubectl -n fuheng-system get pod $KPOD -o jsonpath='{.status.containerStatuses[0].restartCount}')\" = 0 ]"

step "清理"
kubectl delete ns f-acme-shop-dev f-globex-shop-dev --wait=false >/dev/null 2>&1
echo
echo "通过 $pass 项，失败 $fail 项"
[ $fail -eq 0 ]
