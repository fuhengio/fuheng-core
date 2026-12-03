#!/usr/bin/env bash
# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
#
# H2 验证：契约让能力即插即用——不改内核代码，只换提供者包，就能把缓存从一个实现换成另一个实现，应用无感。
# 两个实现：kv-hosted（Valkey）与 kv-garnet（微软 Garnet，独立实现的 .NET 程序，只是协议兼容 Redis）。
# 同一份应用描述（examples/h2/guestbook.yaml，不提缓存由谁提供）先跑在 Valkey 上，换默认提供者后：
# 已有实例不受影响；新建的跑在 Garnet 上；把已有应用的缓存换到 Garnet 只需重建 Data，应用描述一个字不改。
# 前提：已运行 scripts/build-kernel-image.sh；KUBECONFIG 指向测试集群（会删除并重建 f-hooli* 命名空间）。
# 用法：bash scripts/e2e-h2.sh
set -uo pipefail
cd "$(dirname "$0")/.."
FH=dist/fuheng
pass=0; fail=0
ok()   { pass=$((pass + 1)); echo "  通过：$1"; }
bad()  { fail=$((fail + 1)); echo "  失败：$1"; }
step() { echo; echo "== $1"; }
check() { if eval "$2"; then ok "$1"; else bad "$1"; fi; }
jp() { kubectl -n "$1" get "$2" "$3" -o jsonpath="$4" 2>/dev/null; }
pod_of() { kubectl -n "$1" get pod -l "$2" --field-selector=status.phase=Running -o jsonpath='{.items[0].metadata.name}' 2>/dev/null; }
since() { printf '%.1f' "$(echo "$(date +%s.%N) - $1" | bc)"; }

IP=$(hostname -I | awk '{print $1}')
CA=$(mktemp)
ns_of() { echo "f-hooli-$1-dev"; }
host_of() { echo "guestbook-$1-dev.hooli.fuheng.local"; }
web() { local p=$1; shift; curl -sS --max-time 5 --cacert "$CA" --resolve "$(host_of "$p"):443:$IP" "$@"; }
visits() { web "$1" "https://$(host_of "$1")/" | sed -n 's/.*id="visits">\([^<]*\)<.*/\1/p'; }
# 等访问次数变成数字（应用滚动更新、缓存重启时短暂不可用）
visits_ready() { local v; for _ in $(seq 1 60); do v=$(visits "$1"); [[ "$v" =~ ^[0-9]+$ ]] && { echo "$v"; return; }; sleep 2; done; echo "$v"; }
render() { sed "s/PROJECT/$1/g; s/VERSION/${2:-1}/" examples/h2/guestbook.yaml; }
deploy_app() { render "$1" "${2:-1}" > "/tmp/h2-$1.yaml"; $FH apply -f "/tmp/h2-$1.yaml" --approve --wait --timeout 420 >/dev/null; }
provider_of() { jp "$(ns_of "$1")" data counter '{.status.provider}'; }
kv_name() { local h; h=$(jp "$(ns_of "$1")" data counter '{.status.endpoint.host}'); echo "${h%%.*}"; }
kv_image() { jp "$(ns_of "$1")" statefulset "$(kv_name "$1")" '{.spec.template.spec.containers[0].image}'; }
env_keys() { kubectl -n "$(ns_of "$1")" get secret guestbook-fuheng-env -o json | python3 -c 'import json,sys; print(" ".join(sorted(json.load(sys.stdin)["data"])))'; }
kernel_id() { kubectl -n fuheng-system get pod -l app.kubernetes.io/name=fuheng-kernel -o jsonpath='{.items[0].metadata.uid} {.items[0].status.containerStatuses[0].imageID}'; }
# 在命名空间里起一个客户端 Pod，用给定账号连缓存执行 PING（同命名空间的入站是放行的）
kvcli() {
  kubectl -n "$1" get pod h2-cli >/dev/null 2>&1 || {
    kubectl -n "$1" run h2-cli --restart=Never --image=docker.io/valkey/valkey:8-alpine --command -- sleep 600 >/dev/null
    kubectl -n "$1" wait --for=condition=Ready pod/h2-cli --timeout=60s >/dev/null
  }
  kubectl -n "$1" exec h2-cli -- valkey-cli -h "$2" --user "$3" --pass "$4" --no-auth-warning PING 2>&1 | head -1
}
# 等 Data 的状态满足条件（内核协调是异步的）
wait_for() { for _ in $(seq 1 "${2:-60}"); do eval "$1" && return 0; sleep 2; done; return 1; }

step "0. 清理上一次运行的残留，按默认（Valkey）安装"
for ns in $(kubectl get ns -o name | sed 's|namespace/||' | grep '^f-hooli'); do
  kubectl get data.fuheng.dev -n "$ns" -o name 2>/dev/null | xargs -r kubectl -n "$ns" patch --type=merge -p '{"metadata":{"finalizers":[]}}' >/dev/null 2>&1
  kubectl delete ns "$ns" --wait=true >/dev/null 2>&1
done
kubectl delete credential.fuheng.dev -l fuheng.dev/tenant=hooli -A --ignore-not-found >/dev/null 2>&1
$FH install >/dev/null || { bad "fuheng install"; exit 1; }
# 本机重新构建的镜像标签不变：重启一次，确保跑的是新构建的版本（之后内核不再重启）
kubectl -n fuheng-system rollout restart deploy/fuheng-kernel deploy/pg-hosted deploy/kv-hosted >/dev/null
kubectl -n fuheng-system get deploy kv-garnet >/dev/null 2>&1 && kubectl -n fuheng-system rollout restart deploy/kv-garnet >/dev/null
kubectl -n fuheng-system rollout status deploy/fuheng-kernel deploy/pg-hosted deploy/kv-hosted --timeout=120s >/dev/null
check "新建缓存默认用 kv-hosted（Valkey）" \
  "[ \"\$(kubectl -n fuheng-system get cm fuheng-providers -o jsonpath='{.data.data\.kv\.redis}')\" = kv-hosted ]"
$FH ca > "$CA"

step "1. 留言板跑在 Valkey 上（项目 before）"
t0=$(date +%s.%N)
deploy_app before
check "就绪（用时 $(since "$t0") 秒）" "[ \"\$(jp $(ns_of before) app guestbook '{.status.phase}')\" = Running ]"
check "缓存由 kv-hosted 创建，引擎是 Valkey（$(kv_image before)）" "[ \"\$(provider_of before)\" = kv-hosted ] && [[ \"\$(kv_image before)\" == *valkey* ]]"
v1=$(visits_ready before); v2=$(visits before)
check "访问次数在增加（$v1 → $v2）" "[ \"$v2\" -gt \"$v1\" ] 2>/dev/null"
web before -o /dev/null --data-urlencode "name=H2" --data-urlencode "content=换引擎之前的留言" "https://$(host_of before)/messages"
KEYS_VALKEY=$(env_keys before)

step "2. 换默认提供者：安装 kv-garnet，新建的缓存改用它（内核不动）"
K0=$(kernel_id)
$FH install --kv-provider kv-garnet >/dev/null || bad "fuheng install --kv-provider kv-garnet"
check "kv-garnet 已就绪，登记表默认值改为 kv-garnet" \
  "kubectl -n fuheng-system rollout status deploy/kv-garnet --timeout=120s >/dev/null && [ \"\$(kubectl -n fuheng-system get cm fuheng-providers -o jsonpath='{.data.data\.kv\.redis}')\" = kv-garnet ]"
check "kv-hosted 仍在运行（它建的实例还归它管）" "kubectl -n fuheng-system rollout status deploy/kv-hosted --timeout=60s >/dev/null"
check "内核没有换镜像、没有重启" "[ \"\$(kernel_id)\" = \"$K0\" ]"

step "3. 已有应用不受影响"
# 触发一次协调（等同于定期的健康检查），看实例是否仍找创建它的能力包
kubectl -n "$(ns_of before)" annotate data counter fuheng.dev/h2-touch="$(date +%s)" --overwrite >/dev/null
sleep 5
check "before 的缓存仍由 kv-hosted 管理、状态正常" \
  "wait_for '[ \"\$(provider_of before)\" = kv-hosted ] && [ \"\$(jp $(ns_of before) data counter \"{.status.phase}\")\" = Running ]' 15"
v3=$(visits_ready before)
check "访问次数接着计（$v2 → $v3）" "[ \"$v3\" -gt \"$v2\" ] 2>/dev/null"

step "4. 同一份应用描述新建一个（项目 after）：跑在 Garnet 上"
t0=$(date +%s.%N)
deploy_app after
check "就绪（用时 $(since "$t0") 秒，含拉取 Garnet 镜像）" "[ \"\$(jp $(ns_of after) app guestbook '{.status.phase}')\" = Running ]"
check "缓存由 kv-garnet 创建，引擎是 Garnet（$(kv_image after)）" "[ \"\$(provider_of after)\" = kv-garnet ] && [[ \"\$(kv_image after)\" == *garnet* ]]"
check "应用拿到的环境变量与 Valkey 时完全相同（只是值不同）" "[ \"\$(env_keys after)\" = \"$KEYS_VALKEY\" ]"
a1=$(visits_ready after); a2=$(visits after); a3=$(visits after)
check "访问次数在增加（$a1 → $a2 → $a3）" "[ \"$a3\" -gt \"$a2\" ] && [ \"$a2\" -gt \"$a1\" ] 2>/dev/null"
web after -o /dev/null --data-urlencode "name=H2" --data-urlencode "content=Garnet 上的留言" "https://$(host_of after)/messages"
check "留言照常写入" "web after https://$(host_of after)/ | grep -q 'Garnet 上的留言'"
KV=$(kv_name after); NS=$(ns_of after)
ACL=$(kubectl -n "$NS" get secret "$KV-config" -o jsonpath='{.data.users\.acl}' | base64 -d)
PW=$(kubectl -n "$NS" get secret guestbook-fuheng-env -o jsonpath='{.data.FUHENG_COUNTER_PASSWORD}' | base64 -d)
check "Garnet 的账号文件里只有口令摘要，默认账号关闭" "[ -n \"$PW\" ] && ! grep -qF -- \"$PW\" <<<\"\$ACL\" && grep -q 'user default off' <<<\"\$ACL\""
check "Garnet 以非 root 用户运行" "[ \"\$(kubectl -n $NS get pod $KV-0 -o jsonpath='{.spec.securityContext.runAsUser}')\" != 0 ]"

step "5. Garnet 上的生命周期：重启后数据还在、凭证轮换"
before_restart=$(visits after)
kubectl -n "$NS" delete pod "$KV-0" --wait=true >/dev/null
kubectl -n "$NS" rollout status statefulset/"$KV" --timeout=120s >/dev/null
after_restart=$(visits_ready after)
check "缓存重启后访问次数接着计（$before_restart → $after_restart）" "[ \"$after_restart\" -gt \"$before_restart\" ] 2>/dev/null"
OLD_HASH=$(jp "$NS" deploy guestbook '{.spec.template.metadata.annotations.fuheng\.dev/env-hash}')
t0=$(date +%s.%N)
render after 2 > /tmp/h2-after.yaml
$FH apply -f /tmp/h2-after.yaml --approve >/dev/null
rotated() { local h; h=$(jp "$NS" deploy guestbook '{.spec.template.metadata.annotations.fuheng\.dev/env-hash}'); [ -n "$h" ] && [ "$h" != "$OLD_HASH" ] && [ "$(jp "$NS" app guestbook '{.status.readyReplicas}')" = 1 ]; }
wait_for rotated 90
check "口令轮换后应用滚动更新（用时 $(since "$t0") 秒）" "rotated"
NEW_PW=$(kubectl -n "$NS" get secret guestbook-fuheng-env -o jsonpath='{.data.FUHENG_COUNTER_PASSWORD}' | base64 -d)
r1=$(visits_ready after)
check "新口令生效，访问次数接着计（$after_restart → $r1）" "[ \"$NEW_PW\" != \"$PW\" ] && [ \"$r1\" -gt \"$after_restart\" ] 2>/dev/null"
KV_USER=$(kubectl -n "$NS" get secret guestbook-fuheng-env -o jsonpath='{.data.FUHENG_COUNTER_USERNAME}' | base64 -d)
with_new=$(kvcli "$NS" "$KV.$NS.svc" "$KV_USER" "$NEW_PW"); with_old=$(kvcli "$NS" "$KV.$NS.svc" "$KV_USER" "$PW")
check "新口令能登录（$with_new），旧口令被拒绝（$with_old）" "[ \"\$with_new\" = PONG ] && grep -qi 'WRONGPASS\|invalid' <<<\"\$with_old\""

step "6. 把已有应用的缓存换到 Garnet：重建 Data，应用描述不改"
NSB=$(ns_of before); OLD_KV=$(kv_name before)
$FH delete data counter -t hooli -p before -e dev --approve --wait --timeout 300 >/dev/null 2>&1
check "旧缓存由 kv-hosted 释放（Valkey 实例已删除）" "wait_for '! kubectl -n $NSB get statefulset $OLD_KV >/dev/null 2>&1' 30"
t0=$(date +%s.%N)
$FH apply -f /tmp/h2-before.yaml --approve --wait --timeout 420 >/dev/null
check "同一份描述重新提交后，缓存由 kv-garnet 创建（用时 $(since "$t0") 秒）" "[ \"\$(provider_of before)\" = kv-garnet ] && [[ \"\$(kv_image before)\" == *garnet* ]]"
b1=$(visits_ready before); b2=$(visits before)
check "应用照常工作，访问次数在增加（缓存从头计：$b1 → $b2）" "[ \"$b2\" -gt \"$b1\" ] 2>/dev/null"
check "数据库里的留言不受影响" "web before https://$(host_of before)/ | grep -q '换引擎之前的留言'"

step "7. 删除交给创建它的能力包"
KVA=$(kv_name after)
$FH delete -f /tmp/h2-after.yaml --approve --wait --timeout 300 >/dev/null 2>&1
check "after 的 Garnet 实例由 kv-garnet 释放" "wait_for '! kubectl -n $NS get statefulset $KVA >/dev/null 2>&1' 30"

step "8. 恢复默认（Valkey）"
$FH install >/dev/null
check "新建缓存的默认值回到 kv-hosted；before 的缓存仍由 kv-garnet 管理" \
  "[ \"\$(kubectl -n fuheng-system get cm fuheng-providers -o jsonpath='{.data.data\.kv\.redis}')\" = kv-hosted ] && [ \"\$(provider_of before)\" = kv-garnet ]"

echo
echo "H2 验证：通过 $pass 项，失败 $fail 项"
rm -f "$CA"
[ "$fail" -eq 0 ]
