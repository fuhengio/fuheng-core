#!/usr/bin/env bash
# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
#
# M1 迭代 3 端到端验收：计划—审批—执行。提交变更先出计划，批准后才执行；执行失败自动回滚。
# 前提：已运行 scripts/build-kernel-image.sh；KUBECONFIG 指向测试集群（会删除并重建 f-acme* 命名空间）。
# 用法：bash scripts/e2e-iteration3.sh
set -uo pipefail
cd "$(dirname "$0")/.."
FH=dist/fuheng
EX=examples/iteration3
PROD=f-acme-shop-prod
DEV=f-acme-shop-dev
pass=0; fail=0
ok()   { pass=$((pass + 1)); echo "  通过：$1"; }
bad()  { fail=$((fail + 1)); echo "  失败：$1"; }
step() { echo; echo "== $1"; }
check() { if eval "$2"; then ok "$1"; else bad "$1"; fi; }
pj() { kubectl -n f-acme get plan "$1" -o jsonpath="$2" 2>/dev/null; }
# 从命令输出里取计划编号（最后一个）
plan_id() { grep -oE 'plan-[0-9a-z]{12}' <<<"$1" | tail -1; }
first_plan_id() { grep -oE 'plan-[0-9a-z]{12}' <<<"$1" | head -1; }
image_of() { kubectl -n $PROD get app web -o jsonpath='{.spec.source.image}' 2>/dev/null; }
greeting_of() { kubectl -n $PROD get app web -o jsonpath='{.spec.env[0].value}' 2>/dev/null; }

step "0. 清理上一次运行的残留"
kubectl delete ns $PROD $DEV f-acme --ignore-not-found --wait=true >/dev/null 2>&1
ok "已清理"

step "1. 安装（含计划的 CRD 与准入策略）"
$FH install >/dev/null || { bad "fuheng install"; exit 1; }
kubectl -n fuheng-system rollout restart deploy/fuheng-kernel >/dev/null
kubectl -n fuheng-system rollout status deploy/fuheng-kernel --timeout=120s >/dev/null
check "计划的 CRD 与两条准入策略已安装" "kubectl get crd plans.fuheng.dev >/dev/null && kubectl get validatingadmissionpolicy fuheng-objects-via-plan fuheng-plan-identity >/dev/null"

step "2. 生产环境：提交后先出计划，未批准不执行"
out=$($FH apply -f $EX/web-prod.yaml 2>&1); rc=$?; echo "$out" | sed 's/^/    /'
P1=$(plan_id "$out")
check "命令正常结束并提示需要人确认" "[ $rc -eq 0 ] && grep -q '计划需要人确认' <<<\"\$out\""
check "计划状态为等待批准，审批方式为需人确认" "[ \"\$(pj $P1 '{.status.status}/{.status.approval.mode}')\" = pending_approval/human ]"
check "计划带有变更、动作类别、风险、回滚方式、前提和哈希" \
  "[ \"\$(pj $P1 '{.status.steps[0].actionClass}/{.status.risk.level}/{.status.rollback.method}/{.status.preconditions[0].expected}')\" = app.deploy/mid/reverse_plan/absent ] && pj $P1 '{.status.hash}' | grep -qE '^sha256:[0-9a-f]{64}$'"
check "提交者是当前身份，类型为人" "[ \"\$(pj $P1 '{.status.createdBy.type}/{.status.createdBy.id}')\" = human/system:admin ]"
sleep 2
check "未批准时对象没有被创建" "! kubectl -n $PROD get app web >/dev/null 2>&1"

step "3. 驳回"
$FH plan reject $P1 --comment "先不发" >/dev/null
for i in $(seq 1 20); do [ "$(pj $P1 '{.status.status}')" = rejected ] && break; sleep 0.5; done
check "计划被驳回，说明里记下驳回人和原因" "[ \"\$(pj $P1 '{.status.status}')\" = rejected ] && pj $P1 '{.status.message}' | grep -q 'system:admin 驳回：先不发'"
check "驳回后对象仍未创建" "! kubectl -n $PROD get app web >/dev/null 2>&1"

step "4. 重新提交并批准"
out=$($FH apply -f $EX/web-prod.yaml 2>&1); P2=$(plan_id "$out")
t0=$(date +%s.%N)
$FH plan approve $P2 --wait --timeout 180 | tail -3
check "批准后执行成功（用时 $(printf '%.1f' "$(echo "$(date +%s.%N) - $t0" | bc)") 秒）" "[ \"\$(pj $P2 '{.status.status}')\" = succeeded ] && [ \"\$(kubectl -n $PROD get app web -o jsonpath='{.status.phase}')\" = Running ]"
check "批准记录绑定计划哈希，批准人为人" "[ \"\$(pj $P2 '{.status.approval.approvedHash}')\" = \"\$(pj $P2 '{.status.hash}')\" ] && [ \"\$(pj $P2 '{.status.approval.approvedBy.type}')\" = human ]"
check "对象带有来自哪个计划哪一步的注解" "[ \"\$(kubectl -n $PROD get app web -o jsonpath='{.metadata.annotations.fuheng\.dev/plan-step}')\" = $P2/s1 ]"

step "5. 计划提交后不可篡改"
out=$(kubectl -n f-acme patch plan $P2 --type=merge -p '{"spec":{"desired":[]}}' 2>&1); echo "    $out" | head -1
check "改请求内容被拒绝" "grep -q 'desired 提交后不可修改' <<<\"\$out\""
out=$(kubectl -n f-acme patch plan $P2 --type=merge -p '{"spec":{"approval":{"decision":"reject","hash":"sha256:0000000000000000000000000000000000000000000000000000000000000000","by":"system:admin"}}}' 2>&1); echo "    $out" | head -1
check "改批准记录被拒绝" "grep -q '批准或驳回一经写入不可更改' <<<\"\$out\""

step "6. 批准前对象被别的计划改过：旧计划作废"
out=$($FH apply -f $EX/web-prod-v2.yaml 2>&1); PA=$(plan_id "$out")
$FH apply -f $EX/web-prod-v3.yaml --approve --wait --timeout 180 >/dev/null
check "后提交的 v3 先批准并生效" "[ \"\$(greeting_of)\" = v3 ]"
$FH plan approve $PA >/dev/null
for i in $(seq 1 20); do [ "$(pj $PA '{.status.status}')" = superseded ] && break; sleep 0.5; done
check "再批准 v2 的旧计划：执行前核对发现对象已变，计划作废（KN-13）" "[ \"\$(pj $PA '{.status.status}')\" = superseded ] && pj $PA '{.status.message}' | grep -q '计划生成后被改动'"
check "对象保持 v3，没有被旧计划覆盖" "[ \"\$(greeting_of)\" = v3 ]"

step "7. 执行失败自动回滚"
t0=$(date +%s.%N)
out=$($FH apply -f $EX/web-prod-broken.yaml --approve --wait --timeout 300 2>&1); rc=$?; echo "$out" | tail -4 | sed 's/^/    /'
PB=$(first_plan_id "$out")
RB=$(pj $PB '{.status.rollbackPlan}'); RB=${RB:-none}
check "计划失败，命令以失败退出（用时 $(printf '%.1f' "$(echo "$(date +%s.%N) - $t0" | bc)") 秒）" "[ $rc -ne 0 ] && grep -q '镜像名称无效' <<<\"\$out\""
check "原计划状态为已回滚" "[ \"\$(pj $PB '{.status.status}')\" = rolled_back ]"
check "回滚计划由内核生成、指回原计划、自动放行并执行成功" \
  "[ \"\$(pj $RB '{.status.rollbackOf}/{.status.approval.approvedBy.id}/{.status.status}')\" = $PB/rollback/succeeded ] && [ \"\$(pj $RB '{.spec.requestedBy}')\" = system:serviceaccount:fuheng-system:fuheng-kernel ]"
for i in $(seq 1 60); do [ "$(kubectl -n $PROD get app web -o jsonpath='{.status.phase}')" = Running ] && break; sleep 1; done
check "应用恢复到上一版（v3、原镜像）并正常运行" "[ \"\$(greeting_of)\" = v3 ] && [ \"\$(image_of)\" = docker.io/library/nginx:1.27-alpine ] && [ \"\$(kubectl -n $PROD get app web -o jsonpath='{.status.phase}')\" = Running ]"

step "8. Agent（服务账号）绕不过计划，也不能批准"
kubectl -n f-acme create serviceaccount harness >/dev/null 2>&1
kubectl create clusterrole fuheng-e2e-harness --verb=get,list,watch,create,patch,update --resource=plans.fuheng.dev,apps.fuheng.dev >/dev/null 2>&1
kubectl create clusterrolebinding fuheng-e2e-harness --clusterrole=fuheng-e2e-harness --serviceaccount=f-acme:harness >/dev/null 2>&1
kubectl create clusterrolebinding fuheng-e2e-harness-review --clusterrole=system:basic-user --serviceaccount=f-acme:harness >/dev/null 2>&1
TOK=$(kubectl -n f-acme create token harness --duration=10m)
# 只用服务账号令牌连接：kubeconfig 里的管理员证书会优先生效，所以不能沿用
CAF=$(mktemp); kubectl config view --raw -o jsonpath='{.clusters[0].cluster.certificate-authority-data}' | base64 -d > "$CAF"
AG="kubectl --kubeconfig=/dev/null --server=$(kubectl config view --raw -o jsonpath='{.clusters[0].cluster.server}') --certificate-authority=$CAF --token=$TOK"
out=$($AG -n $PROD apply -f - 2>&1 <<'YAML'
apiVersion: fuheng.dev/v0
kind: App
metadata: { name: sneaky, labels: { fuheng.dev/tenant: acme } }
spec: { source: { type: image, image: "docker.io/library/nginx:1.27-alpine" } }
YAML
); echo "    $out" | head -1
check "直接写对象被准入策略拒绝（RBAC 允许，但只能经计划）" "grep -q '只能经计划变更' <<<\"\$out\""
plan_yaml() { cat <<YAML
apiVersion: fuheng.dev/v0
kind: Plan
metadata: { name: $1, namespace: f-acme, labels: { fuheng.dev/tenant: acme } }
spec:
  requestedBy: $2
  desired:
    - apiVersion: fuheng.dev/v0
      kind: App
      metadata: { name: web, tenant: acme, project: shop, env: prod }
      spec:
        source: { type: image, image: "docker.io/library/nginx:1.27-alpine" }
        ports: [ { name: http, port: 80 } ]
        health: { path: /, startupTimeout: 60s }
        resources: { cpu: 50m, memory: 32Mi }
        env: [ { name: GREETING, value: from-agent } ]
        gracefulShutdown: 1s
YAML
}
out=$(plan_yaml plan-agentforged1 system:admin | $AG create -f - 2>&1); echo "    $out" | head -1
check "冒用他人身份提交计划被拒绝" "grep -q 'requestedBy 必须是提交者本人' <<<\"\$out\""
plan_yaml plan-agentrequest1 system:serviceaccount:f-acme:harness | $AG create -f - >/dev/null
for i in $(seq 1 30); do [ "$(pj plan-agentrequest1 '{.status.status}')" = pending_approval ] && break; sleep 0.5; done
check "Agent 以本人身份提交计划可以，记为 agent，等待人批准" "[ \"\$(pj plan-agentrequest1 '{.status.status}/{.status.createdBy.type}')\" = pending_approval/agent ]"
H=$(pj plan-agentrequest1 '{.status.hash}')
out=$($AG -n f-acme patch plan plan-agentrequest1 --type=merge -p "{\"spec\":{\"approval\":{\"decision\":\"approve\",\"hash\":\"$H\",\"by\":\"system:serviceaccount:f-acme:harness\"}}}" 2>&1); echo "    $out" | head -1
check "Agent 批准计划被拒绝" "grep -q 'Agent 与服务账号不能批准' <<<\"\$out\""
out=$($AG -n f-acme patch plan plan-agentrequest1 --type=merge -p "{\"spec\":{\"approval\":{\"decision\":\"approve\",\"hash\":\"$H\",\"by\":\"system:admin\"}}}" 2>&1); echo "    $out" | head -1
check "Agent 冒用人的身份批准也被拒绝" "grep -q '只能由人以本人身份批准' <<<\"\$out\""
$FH plan approve plan-agentrequest1 --wait --timeout 180 >/dev/null
check "人批准 Agent 提交的计划后执行" "[ \"\$(pj plan-agentrequest1 '{.status.status}')\" = succeeded ] && [ \"\$(greeting_of)\" = from-agent ]"
kubectl delete clusterrolebinding fuheng-e2e-harness fuheng-e2e-harness-review >/dev/null 2>&1; kubectl delete clusterrole fuheng-e2e-harness >/dev/null 2>&1

step "9. 累计分值：开发环境的新建不计入；一次修改太多，开发环境也要人确认"
out=$($FH apply -f $EX/dev-batch.yaml --wait --timeout 300 2>&1); PB=$(plan_id "$out")
check "开发环境一次新建 4 个应用：新建不计入累计，由策略放行，4 个应用都上线" \
  "[ \"\$(pj $PB '{.status.risk.cumulativeScore}/{.status.risk.escalated}/{.status.approval.approvedBy.id}/{.status.status}')\" = 0/false/policy/succeeded ] && [ \$(kubectl -n $DEV get apps -o name | wc -l) -eq 4 ]"
BATCH2=$(mktemp --suffix=.yaml)
sed 's/^spec:$/spec:\n  env: [ { name: V, value: "2" } ]/' $EX/dev-batch.yaml > "$BATCH2"
out=$($FH apply -f "$BATCH2" 2>&1); PC=$(plan_id "$out"); rm -f "$BATCH2"
check "一次修改 4 个应用：累计 12 分，达到阈值 10，升级为需人确认（KN-08）" \
  "[ \"\$(pj $PC '{.status.risk.cumulativeScore}/{.status.risk.escalated}/{.status.status}')\" = 12/true/pending_approval ]"
$FH plan approve $PC --wait --timeout 300 >/dev/null
check "批准后 4 个应用按修改后的描述运行" "[ \"\$(pj $PC '{.status.status}')\" = succeeded ]"
out=$($FH apply -f $EX/dev-change.yaml --wait --timeout 180 2>&1); PD=$(plan_id "$out")
check "开发环境的单个改动按策略自动放行（人批准过的不计入累计分值）" "[ \"\$(pj $PD '{.status.approval.mode}/{.status.approval.approvedBy.id}/{.status.status}')\" = policy/policy/succeeded ]"

step "10. 租户用 Policy 收紧审批"
out=$($FH apply -f $EX/policy-dev-human.yaml --approve --wait --timeout 60 2>&1); echo "$out" | grep -E '审批|已完成' | sed 's/^/    /'
check "Policy 是租户级对象（没有环境），按生产环境判定为需人确认" "grep -q '审批：需人确认' <<<\"\$out\""
out=$($FH apply -f $EX/dev-change-2.yaml 2>&1); PE=$(plan_id "$out")
check "收紧后，开发环境发布应用也需人确认（KN-06）" "[ \"\$(pj $PE '{.status.status}/{.status.approval.mode}')\" = pending_approval/human ]"

step "11. 内核重启不丢计划：从断点继续"
$FH plan approve $PE >/dev/null
kubectl -n fuheng-system rollout restart deploy/fuheng-kernel >/dev/null
kubectl -n fuheng-system rollout status deploy/fuheng-kernel --timeout=120s >/dev/null
$FH plan wait $PE --timeout 180 >/dev/null
check "批准后立即重启内核，计划仍执行成功" "[ \"\$(pj $PE '{.status.status}')\" = succeeded ]"

step "11b. 审计记录持久保存，内核重启后接续（G-04）"
out=$($FH audit -t acme --limit 1000 --verify 2>&1); rc=$?; echo "$out" | tail -4 | sed 's/^/    /'
check "fuheng audit 核对哈希链通过" "[ $rc -eq 0 ] && grep -q '哈希链完整' <<<\"\$out\""
check "记下了驳回人：$P1 由 system:admin 驳回" "grep plan.reject <<<\"\$out\" | grep $P1 | grep -q 'human:admin'"
check "记下了批准人与执行结果：$P2" "grep plan.approve <<<\"\$out\" | grep $P2 | grep -q 'human:admin' && grep plan.execute <<<\"\$out\" | grep $P2 | grep -q succeeded"
check "内核重启后接着记：$PE 的执行结果在重启后写入，链未断" "grep plan.execute <<<\"\$out\" | grep $PE | grep -q succeeded"
check "审计存在 fuheng-system 的 ConfigMap 分卷里，不随内核 Pod 消失" "kubectl -n fuheng-system get cm -l fuheng.dev/audit-segment=t.acme -o name | grep -q fuheng-audit-t-acme-"

step "12. 计划列表与日志"
$FH plan list -t acme | head -20
KPOD=$(kubectl -n fuheng-system get pod -l app.kubernetes.io/name=fuheng-kernel -o jsonpath='{.items[0].metadata.name}')
check "内核日志无告警" "! kubectl -n fuheng-system logs $KPOD | grep -E 'WARN|ERROR'"
pid=$(pgrep -f '^/fuheng-kernel' | head -1)
[ -n "$pid" ] && echo "  内核进程 PSS $(( $(awk '/^Pss:/ {print $2}' /proc/$pid/smaps_rollup) / 1024 )) MiB"

step "13. 应急写入：集群管理员绕过计划直接改对象，记审计并告警（G-04、KN-16）"
kubectl -n $PROD annotate app web e2e.fuheng.dev/touch="$(date +%s)" --overwrite >/dev/null
for i in $(seq 1 30); do $FH audit -t acme --limit 20 | grep emergency.write | grep -q 'App web' && break; sleep 1; done
out=$($FH audit -t acme --limit 20 --verify 2>&1)
check "审计里有这次应急写入，写入者为 system:admin" "grep emergency.write <<<\"\$out\" | grep 'App web' | grep -q 'human:admin'"
check "对象上有告警事件 EmergencyWrite" "kubectl -n $PROD get events --field-selector reason=EmergencyWrite,type=Warning -o name | grep -q ."
check "内核记完后去掉了标记注解" "[ -z \"\$(kubectl -n $PROD get app web -o jsonpath='{.metadata.annotations.fuheng\.dev/emergency-write}')\" ]"
check "内核日志里有应急写入告警" "kubectl -n fuheng-system logs $KPOD | grep -q '应急写入'"
check "加记之后哈希链仍完整" "grep -q '哈希链完整' <<<\"\$out\""

step "清理"
kubectl delete ns $PROD $DEV --wait=false >/dev/null 2>&1
echo
echo "通过 $pass 项，失败 $fail 项"
[ $fail -eq 0 ]
