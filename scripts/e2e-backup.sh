#!/usr/bin/env bash
# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
#
# D-0003 端到端验收：PostgreSQL 与缓存的全量备份、恢复、验证（契约 K11、L12、L13、KN-19、BK-06..08）。
# 前提：已运行 scripts/build-kernel-image.sh；KUBECONFIG 指向测试集群
# （会删除并重建 f-acme-bk-dev、f-globex-bk-dev 命名空间，备份卷里 acme、globex 两个租户的备份会被清空）。
# 用法：bash scripts/e2e-backup.sh
set -uo pipefail
cd "$(dirname "$0")/.."
FH=dist/fuheng
NS=f-acme-bk-dev
GNS=f-globex-bk-dev
pass=0; fail=0
ok()   { pass=$((pass + 1)); echo "  通过：$1"; }
bad()  { fail=$((fail + 1)); echo "  失败：$1"; }
step() { echo; echo "== $1"; }
check() { if eval "$2"; then ok "$1"; else bad "$1"; fi; }
jp() { kubectl -n "$1" get "$2" "$3" -o jsonpath="$4" 2>/dev/null; }
data() { # 名称 项目 [restore 的备份编号] [租户]
  local t=${4:-acme}
  printf 'apiVersion: fuheng.dev/v0\nkind: Data\nmetadata: { name: %s, tenant: %s, project: bk, env: dev }\nspec:\n  model: %s\n  protocol: %s\n  data_class: internal\n%s' \
    "$1" "$t" "$( [ "$2" = kv ] && echo kv || echo relational)" "$( [ "$2" = kv ] && echo redis || echo postgres)" \
    "$( [ -n "${3:-}" ] && printf '  restore: { backup: %s }\n' "$3")"
}
apply() { $FH apply -f - --approve --wait --timeout 600; }
# 共用集群里这个 Data 的库：在集群 Pod 里以本地连接执行 SQL
sql() { # Data 名 SQL
  local db; db=$(jp $NS data "$1" '{.status.endpoint.database}')
  kubectl -n f-acme exec pg-shared-0 -c postgres -- psql -U postgres -d "$db" -tAc "$2" 2>&1 || true
}
digest() { sql "$1" "SELECT md5(string_agg(id::text || ':' || v, ',' ORDER BY id)) FROM t"; }
kv() { # Data 名 命令...
  local d=$1; shift
  local host pod u p
  host=$(jp $NS data "$d" '{.status.endpoint.host}'); pod=${host%%.*}-0
  u=$(kubectl -n $NS get secret "fuheng-data-$d" -o jsonpath='{.data.username}' | base64 -d)
  p=$(kubectl -n $NS get secret "fuheng-data-$d" -o jsonpath='{.data.password}' | base64 -d)
  kubectl -n $NS exec "$pod" -- env REDISCLI_AUTH="$p" valkey-cli --no-auth-warning --user "$u" "$@" 2>&1
}
# 在平台备份卷上执行命令（只为模拟损坏、核对文件）
vol() {
  kubectl -n fuheng-system delete pod bk-vol --ignore-not-found --wait=true >/dev/null 2>&1
  kubectl -n fuheng-system run bk-vol --restart=Never --image=docker.io/rancher/mirrored-library-busybox:1.37.0 \
    --overrides='{"spec":{"securityContext":{"runAsUser":65532,"runAsNonRoot":true},"volumes":[{"name":"b","persistentVolumeClaim":{"claimName":"fuheng-backups"}}],"containers":[{"name":"bk-vol","image":"docker.io/rancher/mirrored-library-busybox:1.37.0","command":["sh","-c","'"$1"'"],"volumeMounts":[{"name":"b","mountPath":"/backups"}],"securityContext":{"allowPrivilegeEscalation":false,"capabilities":{"drop":["ALL"]}}}]}}' >/dev/null
  kubectl -n fuheng-system wait --for=jsonpath='{.status.phase}'=Succeeded pod/bk-vol --timeout=60s >/dev/null 2>&1
  kubectl -n fuheng-system logs bk-vol 2>&1
  kubectl -n fuheng-system delete pod bk-vol --wait=false >/dev/null 2>&1
}
last_backup() { jp $NS data "$1" '{.status.backups[0].id}'; }

step "0. 清理上一次运行的残留"
for ns in $NS $GNS; do
  kubectl get data.fuheng.dev -n $ns -o name 2>/dev/null | xargs -r kubectl -n $ns patch --type=merge -p '{"metadata":{"finalizers":[]}}' >/dev/null 2>&1
done
kubectl delete ns $NS $GNS --ignore-not-found --wait=true >/dev/null 2>&1
$FH install >/dev/null || { bad "fuheng install"; exit 1; }
kubectl -n fuheng-system rollout restart deploy/fuheng-kernel deploy/pg-hosted deploy/kv-hosted >/dev/null
kubectl -n fuheng-system rollout status deploy/fuheng-kernel deploy/pg-hosted deploy/kv-hosted --timeout=180s >/dev/null
vol 'rm -rf /backups/acme /backups/globex; echo cleaned' >/dev/null
check "平台备份卷已就绪（fuheng-system/fuheng-backups）" "[ \"\$(jp fuheng-system pvc fuheng-backups '{.status.phase}')\" = Bound ]"

step "1. 建库、写入数据"
{ data ledger pg; echo ---; data cache kv; } | apply >/dev/null
check "数据库与缓存就绪" "[ \"\$(jp $NS data ledger '{.status.phase}')\" = Running ] && [ \"\$(jp $NS data cache '{.status.phase}')\" = Running ]"
sql ledger "CREATE TABLE t (id int PRIMARY KEY, v text); INSERT INTO t SELECT g, md5(g::text) FROM generate_series(1, 5000) g; CREATE TABLE note (s text); INSERT INTO note VALUES ('原始')" >/dev/null
D0=$(digest ledger)
check "写入 5000 行（摘要 $D0）" "[ \${#D0} -eq 32 ]"
kv cache SET k1 v1 >/dev/null; kv cache SET k2 "中文值" >/dev/null; kv cache SET ttl1 x EX 3600 >/dev/null; kv cache RPUSH l a b c >/dev/null
check "缓存写入 4 个键" "[ \"\$(kv cache DBSIZE)\" = 4 ]"

step "2. 备份（backup.create，经请求表、由内核发起）"
$FH backup ledger -t acme -p bk -e dev --wait --timeout 300 > /tmp/bk1.txt 2>&1; rc=$?
sed 's/^/    /' /tmp/bk1.txt | tail -2
B1=$(last_backup ledger)
check "备份完成并记入状态 backups（$B1）" "[ $rc -eq 0 ] && [[ \"$B1\" =~ ^b-[0-9]{8}-[0-9]{6}-[0-9a-f]{8}$ ]]"
SHA=$(jp $NS data ledger '{.status.backups[0].sha256}')
SIZE=$(jp $NS data ledger '{.status.backups[0].sizeBytes}')
ON_VOL=$(vol "sha256sum /backups/acme/$B1.bin; ls /backups/acme")
check "备份文件在租户 acme 的位置，sha256 与状态一致（$SIZE 字节）" "grep -q \"^$SHA \" <<<\"\$ON_VOL\" && grep -q \"$B1.json\" <<<\"\$ON_VOL\""
check "请求已被取走" "[ -z \"\$(jp $NS cm fuheng-requests '{.data.backup\.ledger}')\" ]"
for i in $(seq 1 10); do $FH audit -t acme --limit 30 2>/dev/null | grep -q "backup.create.*$B1" && break; sleep 1; done
check "审计里有 backup.create（$B1）" "$FH audit -t acme --limit 30 2>/dev/null | grep -q 'backup.create.*$B1'"

step "3. 删表、改数据后从备份恢复（data.restore 经计划、人确认）"
sql ledger "DROP TABLE t; UPDATE note SET s = '被改了'" >/dev/null
check "表已删除" "sql ledger 'SELECT count(*) FROM t' | grep -q 'does not exist'"
OID=$(jp $NS data ledger '{.status.instanceId}')
data ledger pg "$B1" | $FH apply -f - --wait --timeout 60 > /tmp/rs1.txt 2>&1
P=$(grep -o 'plan-[a-z0-9]*' /tmp/rs1.txt | head -1)
check "恢复的计划归入 data.restore，须人确认（$P）" "[ -n \"$P\" ] && grep -q '需要人确认' /tmp/rs1.txt && kubectl -n f-acme get plan $P -o yaml | grep -q 'actionClass: data.restore'"
$FH plan approve "$P" --wait --timeout 600 >/dev/null 2>&1
for i in $(seq 1 60); do [ "$(jp $NS data ledger '{.status.restored.backup}')" = "$B1" ] && break; sleep 3; done
D1=$(digest ledger)
check "恢复后数据摘要与备份前一致（$D1）" "[ \"$D1\" = \"$D0\" ]"
check "被改的数据也回到备份时的样子" "[ \"\$(sql ledger 'SELECT s FROM note')\" = 原始 ]"
check "状态 restored 记下了恢复的备份，实例未变" "[ \"\$(jp $NS data ledger '{.status.restored.backup}')\" = $B1 ] && [ \"\$(jp $NS data ledger '{.status.instanceId}')\" = $OID ] && [ \"\$(jp $NS data ledger '{.status.phase}')\" = Running ]"
ROP=$(jp $NS data ledger '{.status.restored.operation}')
sql ledger "INSERT INTO note VALUES ('恢复之后写的')" >/dev/null
data ledger pg "$B1" | apply >/dev/null 2>&1
sleep 10
check "同一个值不再恢复：恢复之后写的数据还在" "[ \"\$(jp $NS data ledger '{.status.restored.operation}')\" = \"$ROP\" ] && sql ledger 'SELECT s FROM note' | grep -q 恢复之后写的"

step "4. 恢复到新实例（新建 Data 时写 restore.backup）"
data ledger-copy pg "$B1" | apply >/dev/null 2>&1
check "新实例就绪且数据与备份一致" "[ \"\$(jp $NS data ledger-copy '{.status.phase}')\" = Running ] && [ \"\$(digest ledger-copy)\" = \"$D0\" ] && [ \"\$(jp $NS data ledger-copy '{.status.restored.backup}')\" = $B1 ]"
check "两个对象是不同的实例" "[ \"\$(jp $NS data ledger-copy '{.status.instanceId}')\" != $OID ]"

step "5. 恢复来源的检查"
data ledger pg "b-20991231-000000-deadbeef" | $FH apply -f - --approve --wait --timeout 120 > /tmp/rs2.txt 2>&1; rc=$?
check "不存在的备份编号：计划被拒绝，说明原因" "[ $rc -ne 0 ] && grep -q '没有备份 b-20991231-000000-deadbeef' /tmp/rs2.txt"
data stolen pg "$B1" globex | $FH apply -f - --approve --wait --timeout 120 > /tmp/rs3.txt 2>&1; rc=$?
check "另一租户用 acme 的备份编号：计划被拒绝（BK-07 的内核一侧）" "[ $rc -ne 0 ] && grep -q \"没有备份 $B1\" /tmp/rs3.txt"
data ledger pg "$B1" | apply >/dev/null 2>&1

step "6. 验证备份（VerifyBackup）与损坏检测"
$FH backup ledger --verify "$B1" -t acme -p bk -e dev --wait --timeout 300 > /tmp/vf1.txt 2>&1; rc=$?
sed 's/^/    /' /tmp/vf1.txt | tail -1
check "验证通过，状态里标为 passed" "[ $rc -eq 0 ] && [ \"\$(jp $NS data ledger \"{.status.backups[?(@.id=='$B1')].verified}\")\" = passed ]"
$FH backup ledger -t acme -p bk -e dev --wait --timeout 300 >/dev/null 2>&1
B2=$(last_backup ledger)
check "第二次备份（$B2）" "[ -n \"$B2\" ] && [ \"$B2\" != \"$B1\" ]"
vol "head -c 2000 /backups/acme/$B2.bin > /backups/acme/x && cat /backups/acme/x > /backups/acme/$B2.bin && rm /backups/acme/x && echo cut" >/dev/null
$FH backup ledger --verify "$B2" -t acme -p bk -e dev --wait --timeout 300 > /tmp/vf2.txt 2>&1; rc=$?
sed 's/^/    /' /tmp/vf2.txt | tail -1
check "截断的备份验证不通过，标为 failed" "[ $rc -ne 0 ] && [ \"\$(jp $NS data ledger \"{.status.backups[?(@.id=='$B2')].verified}\")\" = failed ]"
data ledger pg "$B2" | $FH apply -f - --approve --wait --timeout 120 > /tmp/rs4.txt 2>&1; rc=$?
check "验证未通过的备份不能用于恢复" "[ $rc -ne 0 ] && grep -q '验证未通过' /tmp/rs4.txt"
check "原数据未受影响" "sql ledger 'SELECT s FROM note' | grep -q 恢复之后写的"

step "7. 频率上限（每个对象每小时最多 2 次）"
$FH backup ledger -t acme -p bk -e dev --wait --timeout 120 > /tmp/bk3.txt 2>&1; rc=$?
sed 's/^/    /' /tmp/bk3.txt | tail -1
check "第三次备份被拒绝并说明原因" "[ $rc -ne 0 ] && grep -q '每小时最多备份 2 次' /tmp/bk3.txt"

step "8. 缓存：备份、清空后恢复"
$FH backup cache -t acme -p bk -e dev --wait --timeout 300 >/dev/null 2>&1
K1=$(last_backup cache)
check "缓存备份完成（$K1）" "[ -n \"$K1\" ]"
kv cache FLUSHALL >/dev/null; kv cache SET junk 1 >/dev/null
data cache kv "$K1" | apply >/dev/null 2>&1
for i in $(seq 1 40); do [ "$(jp $NS data cache '{.status.restored.backup}')" = "$K1" ] && break; sleep 3; done
check "恢复后 4 个键都在、多出的键没了" "[ \"\$(kv cache DBSIZE)\" = 4 ] && [ \"\$(kv cache EXISTS junk)\" = 0 ]"
check "值、列表与过期时间都恢复了" "[ \"\$(kv cache GET k2)\" = 中文值 ] && [ \"\$(kv cache LRANGE l 0 -1 | tr '\n' ,)\" = a,b,c, ] && t=\$(kv cache TTL ttl1) && [ \"\$t\" -gt 3000 ] && [ \"\$t\" -le 3600 ]"
check "恢复用的临时库已清空（db1）" "[ \"\$(kv cache -n 1 DBSIZE)\" = 0 ]"

step "9. 清理"
$FH delete data ledger-copy -t acme -p bk -e dev --approve --wait --timeout 300 >/dev/null 2>&1
check "删除恢复出的新实例" "! kubectl -n $NS get data ledger-copy >/dev/null 2>&1"

echo
echo "通过 $pass 项，失败 $fail 项"
[ "$fail" -eq 0 ]
