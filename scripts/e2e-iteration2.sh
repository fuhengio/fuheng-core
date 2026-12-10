#!/usr/bin/env bash
# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
#
# M1 迭代 2 端到端验收：参考能力包装进来，App 声明依赖一个 PostgreSQL 并自动连上；凭证走 Credential。
# 迭代 3 起每次提交都生成计划；这里以测试者本人身份批准（--approve）。
# 前提：已运行 scripts/build-kernel-image.sh；KUBECONFIG 指向测试集群（会删除并重建 f-acme、f-acme-shop-dev 命名空间）。
# 用法：bash scripts/e2e-iteration2.sh
set -uo pipefail
cd "$(dirname "$0")/.."
FH=dist/fuheng
EX=examples/iteration2
NS=f-acme-shop-dev
pass=0; fail=0
ok()   { pass=$((pass + 1)); echo "  通过：$1"; }
bad()  { fail=$((fail + 1)); echo "  失败：$1"; }
step() { echo; echo "== $1"; }
check() { if eval "$2"; then ok "$1"; else bad "$1"; fi; }
jp() { kubectl -n "$1" get "$2" "$3" -o jsonpath="$4" 2>/dev/null; }
apppod() { kubectl -n $NS get pod -l "fuheng.dev/app=$1" --field-selector=status.phase=Running -o jsonpath='{.items[0].metadata.name}' 2>/dev/null; }
# 首次运行成功后，工作负载会改写为"镜像@摘要"，随之滚动一次（KN-18）；等它换完再取 Pod
settled() {
  for _ in $(seq 1 30); do kubectl -n $NS get deploy "$1" -o jsonpath='{.spec.template.spec.containers[0].image}' 2>/dev/null | grep -q '@sha256:' && break; sleep 1; done
  kubectl -n $NS rollout status deploy/"$1" --timeout=120s >/dev/null 2>&1
}
since() { printf '%.1f' "$(echo "$(date +%s.%N) - $1" | bc)"; }
# 以共用集群的管理员身份执行 SQL
admin_sql() {
  local pw; pw=$(kubectl -n f-acme get secret pg-shared-admin -o jsonpath='{.data.password}' | base64 -d)
  kubectl -n f-acme exec pg-shared-0 -- env PGPASSWORD="$pw" psql -h 127.0.0.1 -U postgres -tAc "$1" 2>&1
}

step "0. 清理上一次运行的残留"
for ns in $NS f-acme; do
  kubectl get data.fuheng.dev -n $ns -o name 2>/dev/null | xargs -r kubectl -n $ns patch --type=merge -p '{"metadata":{"finalizers":[]}}' >/dev/null 2>&1
done
kubectl delete ns $NS f-acme --ignore-not-found --wait=true >/dev/null 2>&1
kubectl -n fuheng-system delete configmap pg-hosted-state --ignore-not-found >/dev/null 2>&1
ok "已清理"

step "1. 安装 CRD、内核与 PostgreSQL 参考能力包"
$FH install || { bad "fuheng install"; exit 1; }
kubectl -n fuheng-system rollout restart deploy/fuheng-kernel deploy/pg-hosted >/dev/null
kubectl -n fuheng-system rollout status deploy/fuheng-kernel deploy/pg-hosted --timeout=120s >/dev/null
ok "fuheng install（含参考能力包）"
check "提供者登记表里有 data.relational.postgres" "[ -n \"\$(kubectl -n fuheng-system get cm fuheng-providers -o jsonpath='{.data.data\.relational\.postgres}')\" ]"

step "2. 提交数据对象和依赖它的应用，等待就绪"
t0=$(date +%s.%N)
$FH apply -f $EX/orders.yaml --approve --wait --timeout 420
rc=$?
if [ $rc -ne 0 ]; then
  # 诊断信息：集群里的数据库实例与能力包的现状
  echo "---- 诊断 ----"
  kubectl get pods -A -o wide | grep -E 'f-acme|fuheng-system'
  kubectl -n f-acme describe pod pg-shared-0 2>&1 | tail -25
  kubectl -n f-acme logs pg-shared-0 --tail=30 2>&1
  kubectl -n f-acme logs pg-shared-0 --previous --tail=30 2>&1
  # 容器没有任何输出却占满 CPU 时，看清是哪个进程在转、句柄上限是多少
  kubectl -n f-acme exec pg-shared-0 -- sh -c 'uname -r; ulimit -n; ps -o pid,stat,time,args' 2>&1
  uname -a; cat /etc/os-release 2>/dev/null | grep PRETTY
  kubectl -n fuheng-system logs deploy/pg-hosted --tail=30 2>&1
  kubectl get pvc -A 2>&1 | grep -E 'f-acme|NAME'
  echo "---- 诊断结束 ----"
fi
check "Data orders-db 与 App orders-api 都就绪（用时 $(since "$t0") 秒，含首次创建共用集群）" "[ $rc -eq 0 ]"
check "orders-db 放在租户共用集群 pg-shared.f-acme.svc" "[ \"\$(jp $NS data orders-db '{.status.endpoint.host}')\" = pg-shared.f-acme.svc ]"
check "实例编号由内核分配（d- 加对象 UID）" "[ \"\$(jp $NS data orders-db '{.status.instanceId}')\" = d-\$(jp $NS data orders-db '{.metadata.uid}') ]"
settled orders-api
P=$(apppod orders-api)
for i in $(seq 1 30); do kubectl -n $NS logs "$P" 2>/dev/null | grep -q "connected as" && break; sleep 1; done
check "应用用注入的连接串连上数据库（日志：$(kubectl -n $NS logs "$P" 2>/dev/null | tail -1)）" "kubectl -n $NS logs $P | grep -q 'connected as u_'"
DB=$(jp $NS data orders-db '{.status.endpoint.database}')
check "应用写入的数据在库 $DB 里" "kubectl -n $NS exec $P -- sh -c 'psql \"\$FUHENG_ORDERS_DB_URL\" -tAc \"SELECT count(*) FROM visits\"' | grep -qE '^[1-9]'"
check "应用自己拼接的 JDBC_URL 已展开" "kubectl -n $NS exec $P -- printenv JDBC_URL | grep -q '^jdbc:postgresql://pg-shared.f-acme.svc:5432/db_'"
PW=$(kubectl -n $NS get secret fuheng-data-orders-db -o jsonpath='{.data.password}' | base64 -d)
check "口令不出现在 Deployment 的定义里（只以 Secret 引用注入）" "! kubectl -n $NS get deploy orders-api -o json | grep -q \"$PW\""
check "注入值的摘要写在 Pod 模板上" "[ -n \"\$(jp $NS deploy orders-api '{.spec.template.metadata.annotations.fuheng\.dev/env-hash}')\" ]"
$FH get data -t acme -p shop -e dev

step "3. 指定账号与独立实例；应用同时用 credentialRef 引用口令"
t0=$(date +%s.%N)
$FH apply -f $EX/reports.yaml --approve --wait --timeout 420
rc=$?
check "Credential、Data、App 依次就绪（用时 $(since "$t0") 秒，含创建独立集群）" "[ $rc -eq 0 ]"
check "reports-db 是独立集群，放在项目命名空间" "jp $NS data reports-db '{.status.endpoint.host}' | grep -qE '^pg-[0-9a-f]{8}\.$NS\.svc$'"
check "凭证的值只在密钥库里，Credential 对象里没有" "! kubectl -n f-acme get credential reports-account -o json | grep -q \"\$(kubectl -n f-acme get secret fuheng-cred-reports-account -o jsonpath='{.data.password}' | base64 -d)\""
settled reports
P=$(apppod reports)
for i in $(seq 1 30); do kubectl -n $NS logs "$P" 2>/dev/null | grep -q "connected as" && break; sleep 1; done
check "应用以凭证里的账号 reports_account 连上" "kubectl -n $NS logs $P | grep -q 'connected as reports_account'"

step "3b. 给有数据的库换引擎版本：开发环境也须人确认（KN-21；H3 第 9 轮 A3）"
ENG=$(mktemp --suffix=.yaml)
cat > "$ENG" <<'YAML'
apiVersion: fuheng.dev/v0
kind: Data
metadata: { name: reports-db, tenant: acme, project: shop, env: dev }
spec:
  model: relational
  protocol: postgres
  data_class: confidential
  instance: dedicated
  engine: { name: postgres, version: "15" }
  resources: { cpu: 100m, memory: 256Mi }
  credential: { credential: reports-account }
YAML
out=$($FH apply -f "$ENG" 2>&1)
pid=$(grep -o 'plan-[a-z0-9]\{12\}' <<<"$out" | head -1)
echo "$out" | grep -E "说明|审批" | head -2 | sed 's/^/    /'
check "开发环境的计划没有被策略放行，等人确认，并说明是换引擎版本（$pid）"   "[ -n \"$pid\" ] && grep -q '等待批准' <<<\"\$out\" && grep -q '换引擎版本' <<<\"\$out\""
[ -n "$pid" ] && $FH plan reject "$pid" >/dev/null 2>&1
check "驳回后 reports-db 没有被改动" "[ -z \"\$(jp $NS data reports-db '{.spec.engine.version}')\" ]"
rm -f "$ENG"

step "4. 共用集群里各库互相隔离"
$FH apply -f $EX/audit.yaml --approve --wait --timeout 300 >/dev/null
AUDIT=$(jp $NS data audit-db '{.status.endpoint.database}')
P=$(apppod orders-api)
out=$(kubectl -n $NS exec "$P" -- sh -c "PGPASSWORD=\$FUHENG_ORDERS_DB_PASSWORD psql -h \$FUHENG_ORDERS_DB_HOST -U \$FUHENG_ORDERS_DB_USERNAME -d $AUDIT -c 'SELECT 1'" 2>&1; true)
echo "    $out" | head -2
check "orders-db 的账号（口令正确）连不进 audit-db 的库" "grep -qi 'permission denied for database' <<<\"\$out\""
check "两个库在同一个共用集群里" "[ \"\$(jp $NS data audit-db '{.status.endpoint.host}')\" = pg-shared.f-acme.svc ]"

step "5. 凭证轮换：版本号加一"
OLD_HASH=$(jp $NS deploy reports '{.spec.template.metadata.annotations.fuheng\.dev/env-hash}')
OLD_PW=$(kubectl -n f-acme get secret fuheng-cred-reports-account -o jsonpath='{.data.password}')
t0=$(date +%s.%N)
$FH apply -f $EX/reports-rotated.yaml --approve >/dev/null
for i in $(seq 1 180); do
  h=$(jp $NS deploy reports '{.spec.template.metadata.annotations.fuheng\.dev/env-hash}')
  [ -n "$h" ] && [ "$h" != "$OLD_HASH" ] && [ "$(jp $NS app reports '{.status.phase}')" = Running ] && [ "$(jp $NS app reports '{.status.readyReplicas}')" = 1 ] && break
  sleep 1
done
check "密钥库里的口令已更换" "[ \"\$(kubectl -n f-acme get secret fuheng-cred-reports-account -o jsonpath='{.data.password}')\" != \"$OLD_PW\" ]"
check "应用随之滚动更新（用时 $(since "$t0") 秒）" "[ \"\$(jp $NS deploy reports '{.spec.template.metadata.annotations.fuheng\.dev/env-hash}')\" != \"$OLD_HASH\" ]"
sleep 3
P=$(apppod reports)
for i in $(seq 1 30); do kubectl -n $NS logs "$P" 2>/dev/null | grep -q "connected as" && break; sleep 1; done
check "新 Pod 用新口令连上数据库" "kubectl -n $NS logs $P | grep -q 'connected as reports_account'"

step "6. 录入型凭证"
$FH apply -f $EX/legacy-credential.yaml --approve --wait >/dev/null
for i in $(seq 1 20); do [ "$(jp f-acme credential legacy-api '{.status.phase}')" = Pending ] && break; sleep 0.5; done
check "未录入前为 Pending，并提示怎么录入" "jp f-acme credential legacy-api '{.status.message}' | grep -q 'fuheng credential set legacy-api -t acme'"
check "录入型凭证经计划创建（租户级对象没有环境，按 prod 判定为需人确认）" "kubectl -n f-acme get plans -o json | grep -q 'secret.create'"
check "录入时键名不对被拒绝" "! printf 'wrong=1\n' | $FH credential set legacy-api -t acme >/dev/null 2>&1"
printf '# 示例令牌\ntoken=example-token-value\n' | $FH credential set legacy-api -t acme
for i in $(seq 1 20); do [ "$(jp f-acme credential legacy-api '{.status.phase}')" = Running ] && break; sleep 0.5; done
check "录入后变为 Running" "[ \"\$(jp f-acme credential legacy-api '{.status.phase}')\" = Running ]"
check "生成型凭证不能手工录入" "! printf 'password=x\n' | $FH credential set reports-account -t acme >/dev/null 2>&1"

step "7. 做不到的写法如实报告"
out=$($FH apply -f $EX/unsupported-data.yaml --approve --wait --timeout 30 2>&1); rc=$?; echo "$out" | sed 's/^/    /'
check "没有能力包的协议（mysql）：生成计划时被拒绝" "[ $rc -ne 0 ] && grep -q '没有提供 data.relational（协议 mysql）的能力包' <<<\"\$out\""
check "多副本与备份：原因一次列全" "grep -q backup <<<\"\$out\" && grep -q replicas.min <<<\"\$out\""
check "被拒绝的计划没有创建任何对象" "! kubectl -n $NS get data legacy-mysql ha-db >/dev/null 2>&1"

step "8. 删除：保留数据"
$FH delete app orders-api -t acme -p shop -e dev --approve --wait --timeout 300 >/dev/null
OID1=$(jp $NS data orders-db '{.status.instanceId}')
$FH delete data orders-db -t acme -p shop -e dev --approve --wait --timeout 300
for i in $(seq 1 60); do kubectl -n $NS get data orders-db >/dev/null 2>&1 || break; sleep 1; done
check "Data 删除完成（能力包已释放实例）" "! kubectl -n $NS get data orders-db >/dev/null 2>&1"
check "库 $DB 仍在（keep_data）" "[ \"\$(admin_sql \"SELECT count(*) FROM pg_database WHERE datname='$DB'\")\" = 1 ]"
check "账号已禁止登录" "[ \"\$(admin_sql \"SELECT rolcanlogin FROM pg_roles r JOIN pg_database d ON d.datdba = r.oid WHERE d.datname='$DB'\")\" = f ]"
check "共用集群里的其他库不受影响" "[ \"\$(jp $NS data audit-db '{.status.phase}')\" = Running ]"

step "8b. 已释放实例按实例编号登记，同名再次释放不覆盖（G-02）"
check "fuheng released 列出 orders-db 的实例 $OID1" "$FH released -t acme | grep orders-db | grep -q -- '$OID1'"
# 换成独享实例：实例类型不同，不接回，新建一个实例
orders_db() {
  printf 'apiVersion: fuheng.dev/v0\nkind: Data\nmetadata: { name: orders-db, tenant: acme, project: shop, env: dev }\nspec:\n  model: relational\n  protocol: postgres\n  data_class: internal\n%s' "$1" \
    | $FH apply -f - --approve --wait --timeout 900 >/dev/null
}
orders_db '  instance: dedicated
'
OID2=$(jp $NS data orders-db '{.status.instanceId}')
check "实例类型不同不接回，新建了实例" "[ -n '$OID2' ] && [ '$OID2' != '$OID1' ] && [ \"\$(jp $NS data orders-db '{.status.phase}')\" = Running ]"
$FH delete data orders-db -t acme -p shop -e dev --approve --wait --timeout 300 >/dev/null
for i in $(seq 1 60); do kubectl -n $NS get data orders-db >/dev/null 2>&1 || break; sleep 1; done
out=$($FH released -t acme); echo "$out" | sed 's/^/    /'
check "同名第二次释放后两个实例都留有登记" "grep -q -- '$OID1' <<<\"\$out\" && grep -q -- '$OID2' <<<\"\$out\""
orders_db ''
for i in $(seq 1 60); do [ "$(jp $NS data orders-db '{.status.phase}')" = Running ] && break; sleep 1; done
check "按原描述重建接回原实例 $OID1" "[ \"\$(jp $NS data orders-db '{.status.instanceId}')\" = '$OID1' ] && [ \"\$(jp $NS data orders-db '{.status.phase}')\" = Running ]"
out=$($FH released -t acme)
check "接回只注销接回的那一个，独享实例的登记还在" "! grep -q -- '$OID1' <<<\"\$out\" && grep -q -- '$OID2' <<<\"\$out\""
check "原库 $DB 的账号恢复登录" "[ \"\$(admin_sql \"SELECT rolcanlogin FROM pg_roles r JOIN pg_database d ON d.datdba = r.oid WHERE d.datname='$DB'\")\" = t ]"

step "9. 能力包重启后接着工作（操作记录在 ConfigMap 里）"
kubectl -n fuheng-system rollout restart deploy/pg-hosted >/dev/null
kubectl -n fuheng-system rollout status deploy/pg-hosted --timeout=60s >/dev/null
sleep 2
kubectl -n $NS annotate data audit-db fuheng.dev/applied- >/dev/null
for i in $(seq 1 60); do [ "$(jp $NS data audit-db '{.metadata.annotations.fuheng\.dev/applied}')" != "" ] && [ "$(jp $NS data audit-db '{.status.phase}')" = Running ] && break; sleep 1; done
check "重启后再次协调 audit-db 成功（幂等，未重建）" "[ \"\$(jp $NS data audit-db '{.status.phase}')\" = Running ] && [ \"\$(jp $NS data audit-db '{.status.endpoint.database}')\" = $AUDIT ]"

step "10. 日志与资源"
KPOD=$(kubectl -n fuheng-system get pod -l app.kubernetes.io/name=fuheng-kernel -o jsonpath='{.items[0].metadata.name}')
# 第 9 步重启能力包时，内核报"调用能力包失败"属预期；同一步测试者以集群管理员身份直接改注解，
# 属应急写入，内核按规定告警（KN-16）。其余告警都算失败
check "内核日志除能力包重启和应急写入外无告警" "! kubectl -n fuheng-system logs $KPOD | grep -E 'WARN|ERROR' | grep -v -e '调用能力包失败' -e '应急写入'"
for proc in fuheng-kernel pg-hosted; do
  pid=$(pgrep -f "^/$proc" | head -1)
  [ -n "$pid" ] && echo "  $proc 进程 PSS $(( $(awk '/^Pss:/ {print $2}' /proc/$pid/smaps_rollup) / 1024 )) MiB"
done
kubectl top pod -n f-acme --no-headers 2>/dev/null | awk '{print "  共用 PostgreSQL 集群 " $1 "：CPU " $2 "，内存 " $3}'

step "清理"
$FH delete app reports -t acme -p shop -e dev --approve --wait --timeout 300 >/dev/null 2>&1
for d in reports-db audit-db orders-db; do $FH delete data $d -t acme -p shop -e dev --approve --wait --timeout 300 >/dev/null 2>&1; done
echo
echo "通过 $pass 项，失败 $fail 项"
[ $fail -eq 0 ]
