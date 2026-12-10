#!/usr/bin/env bash
# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
#
# M1 迭代 5 端到端验收：两个租户、配额、网络隔离；缓存参考能力包；示例留言板。
# 前提：已运行 scripts/build-kernel-image.sh；KUBECONFIG 指向测试集群
# （会删除并重建 f-acme、f-acme-board-dev、f-acme-web-dev、f-globex、f-globex-shop-dev 命名空间）。
# 用法：bash scripts/e2e-iteration5.sh
set -uo pipefail
cd "$(dirname "$0")/.."
FH=dist/fuheng
EX=examples/iteration5
BOARD=f-acme-board-dev
WEB=f-acme-web-dev
GLOBEX=f-globex-shop-dev
pass=0; fail=0
ok()   { pass=$((pass + 1)); echo "  通过：$1"; }
bad()  { fail=$((fail + 1)); echo "  失败：$1"; }
step() { echo; echo "== $1"; }
check() { if eval "$2"; then ok "$1"; else bad "$1"; fi; }
jp() { kubectl -n "$1" get "$2" "$3" -o jsonpath="$4" 2>/dev/null; }
pod_of() { kubectl -n "$1" get pod -l "$2" --field-selector=status.phase=Running -o jsonpath='{.items[0].metadata.name}' 2>/dev/null; }
since() { printf '%.1f' "$(echo "$(date +%s.%N) - $1" | bc)"; }
pss() { awk '/^Pss:/ {s+=$2} END {printf "%d", s/1024}' "/proc/$1/smaps_rollup" 2>/dev/null; }

IP=$(hostname -I | awk '{print $1}')
CA=$(mktemp)
HOST=guestbook-board-dev.acme.fuheng.local
web() { curl -sS --max-time 5 --cacert "$CA" --resolve "$HOST:443:$IP" "$@"; }
visits() { web "https://$HOST/" | sed -n 's/.*id="visits">\([^<]*\)<.*/\1/p'; }
# 从某个探测应用的 Pod 里访问 HTTP 地址：成功返回 0
reach_http() { kubectl -n "$1" exec "$(pod_of "$1" fuheng.dev/app=probe)" -- wget -q -T 3 -O /dev/null "$2" >/dev/null 2>&1; }
# 从探测 Pod 里连 TCP 端口
reach_tcp() { kubectl -n "$1" exec "$(pod_of "$1" fuheng.dev/app=probe)" -- sh -c "nc -w 3 $2 $3 </dev/null" >/dev/null 2>&1; }
# 网络策略生效有延迟：在时限内等到期望的结果（yes 通、no 不通）
expect_reach() {
  local want=$1; shift
  for _ in $(seq 1 15); do
    if "$@"; then [ "$want" = yes ] && return 0; else [ "$want" = no ] && return 0; fi
    sleep 1
  done
  return 1
}
GB_URL="http://guestbook.$BOARD.svc:8080/healthz"

step "0. 清理上一次运行的残留"
for ns in $BOARD $WEB $GLOBEX f-acme f-globex; do
  kubectl get data.fuheng.dev -n $ns -o name 2>/dev/null | xargs -r kubectl -n $ns patch --type=merge -p '{"metadata":{"finalizers":[]}}' >/dev/null 2>&1
done
kubectl delete ns $BOARD $WEB $GLOBEX f-acme f-globex --ignore-not-found --wait=true >/dev/null 2>&1
kubectl -n fuheng-system delete configmap pg-hosted-state kv-hosted-state --ignore-not-found >/dev/null 2>&1
ok "已清理"

step "1. 安装：内核、两个参考能力包、入口网关"
$FH install >/dev/null || { bad "fuheng install"; exit 1; }
kubectl -n fuheng-system rollout restart deploy/fuheng-kernel deploy/pg-hosted deploy/kv-hosted >/dev/null
kubectl -n fuheng-system rollout status deploy/fuheng-kernel deploy/pg-hosted deploy/kv-hosted --timeout=120s >/dev/null
ok "fuheng install"
check "提供者登记表里有 data.kv.redis 与 data.relational.postgres" \
  "[ -n \"\$(kubectl -n fuheng-system get cm fuheng-providers -o jsonpath='{.data.data\.kv\.redis}')\" ] && [ -n \"\$(kubectl -n fuheng-system get cm fuheng-providers -o jsonpath='{.data.data\.relational\.postgres}')\" ]"
$FH ca > "$CA"

step "2. 示例留言板：数据库 + 缓存 + 应用 + HTTPS 入口"
t0=$(date +%s.%N)
$FH apply -f $EX/guestbook.yaml --approve --wait --timeout 420 >/dev/null
check "四个对象都就绪（用时 $(since "$t0") 秒，含首次创建共用数据库集群和缓存实例）" \
  "[ \"\$(jp $BOARD app guestbook '{.status.phase}')\" = Running ] && [ \"\$(jp $BOARD data counter '{.status.phase}')\" = Running ] && [ \"\$(jp $BOARD route guestbook '{.status.phase}')\" = Running ]"
KV_HOST=$(jp $BOARD data counter '{.status.endpoint.host}')
check "缓存是项目命名空间里的独立实例（$KV_HOST）" "[[ \"$KV_HOST\" == kv-*.$BOARD.svc ]]"
check "应用拿到 FUHENG_COUNTER_URL（redis://）与 FUHENG_MESSAGES_DB_URL（postgresql://）" \
  "kubectl -n $BOARD get secret guestbook-fuheng-env -o jsonpath='{.data.FUHENG_COUNTER_URL}' | base64 -d | grep -q '^redis://' && kubectl -n $BOARD get secret guestbook-fuheng-env -o jsonpath='{.data.FUHENG_MESSAGES_DB_URL}' | base64 -d | grep -q '^postgresql://'"
v1=$(visits); v2=$(visits)
check "首页访问次数在增加（$v1 → $v2）" "[ -n \"$v1\" ] && [ \"$v2\" -gt \"$v1\" ] 2>/dev/null"
web -o /dev/null --data-urlencode "name=验收" --data-urlencode "content=<b>第一条留言</b>" "https://$HOST/messages"
check "留言写入后出现在首页，且 HTML 被转义" "web https://$HOST/ | grep -q '&lt;b&gt;第一条留言&lt;/b&gt;'"
KV=${KV_HOST%%.*}
KV_PW=$(kubectl -n $BOARD get secret guestbook-fuheng-env -o jsonpath='{.data.FUHENG_COUNTER_PASSWORD}' | base64 -d)
KV_CONF=$(kubectl -n $BOARD get secret "$KV-config" -o jsonpath='{.data.valkey\.conf}' | base64 -d)
check "缓存的配置文件里只有口令摘要，没有明文，默认账号关闭" \
  "[ -n \"$KV_PW\" ] && ! grep -qF -- \"$KV_PW\" <<<\"\$KV_CONF\" && grep -q 'user default off' <<<\"\$KV_CONF\""
check "缓存不认默认账号（不带口令连不上）" "kubectl -n $BOARD exec $KV-0 -- valkey-cli PING 2>&1 | grep -q -i 'NOAUTH\|AUTH'"
check "缓存以非 root 用户运行" "[ \"\$(kubectl -n $BOARD exec $KV-0 -- id -u 2>/dev/null)\" != 0 ]"

step "3. 持久化：重启应用与缓存后数据还在"
before=$(visits)
kubectl -n $BOARD delete pod "$KV-0" "$(pod_of $BOARD fuheng.dev/app=guestbook)" --wait=false >/dev/null
sleep 3
kubectl -n $BOARD rollout status statefulset/"$KV" --timeout=120s >/dev/null
kubectl -n $BOARD rollout status deploy/guestbook --timeout=120s >/dev/null
for _ in $(seq 1 30); do after=$(visits); [ -n "$after" ] && [ "$after" != 暂不可用 ] && break; sleep 2; done
check "访问次数接着计（重启前 $before，重启后 $after）" "[ \"$after\" -gt \"$before\" ] 2>/dev/null"
check "留言还在" "web https://$HOST/ | grep -q '第一条留言'"

step "4. 网络隔离：默认不通"
$FH apply -f $EX/probe.yaml --wait --timeout 180 >/dev/null
$FH apply -f $EX/probe-acme-web.yaml --wait --timeout 180 >/dev/null
check "每个项目命名空间都有入站默认拒绝的网络策略" \
  "kubectl -n $BOARD get networkpolicy fuheng-isolation >/dev/null && kubectl -n $GLOBEX get networkpolicy fuheng-isolation >/dev/null && kubectl -n f-acme get networkpolicy fuheng-isolation >/dev/null"
check "另一个租户 globex 访问不到 acme 的应用" "expect_reach no reach_http $GLOBEX $GB_URL"
check "另一个租户 globex 连不上 acme 的共用数据库" "expect_reach no reach_tcp $GLOBEX pg-shared.f-acme.svc 5432"
check "另一个租户 globex 连不上 acme 的缓存" "expect_reach no reach_tcp $GLOBEX $KV_HOST 6379"
check "同租户的另一个项目 acme/web 也访问不到 acme/board（跨项目要显式放行）" "expect_reach no reach_http $WEB $GB_URL"
check "入口网关照常能访问（平台命名空间放行）" "[ -n \"\$(visits)\" ]"

step "5. 租户内跨项目放行：Policy（network）"
$FH apply -f $EX/allow-web-to-board.yaml --approve --wait --timeout 60 >/dev/null
check "acme/web 能访问 acme/board 的留言板" "expect_reach yes reach_http $WEB $GB_URL"
check "放行只到留言板 8080，acme/web 仍连不上 board 的缓存" "expect_reach no reach_tcp $WEB $KV_HOST 6379"
check "globex 仍然访问不到" "expect_reach no reach_http $GLOBEX $GB_URL"
out=$($FH apply -f $EX/peek-board-db.yaml --approve 2>&1)
check "跨项目依赖 board 的数据库：只放行了留言板这个 App 时，生成计划时被拒绝（KN-20）" "echo \"\$out\" | grep -q '跨项目访问须租户管理员先用 network'"
check "被拒绝后 acme/web 里没有 peek，也没有拿到 board 的连接信息"   "! kubectl -n $WEB get apps.fuheng.dev peek >/dev/null 2>&1 && ! kubectl -n $WEB get secret peek-fuheng-env >/dev/null 2>&1"
$FH apply -f $EX/allow-web-to-board-data.yaml --approve --wait --timeout 60 >/dev/null
$FH apply -f $EX/peek-board-db.yaml --approve --wait --timeout 300 >/dev/null 2>&1
check "租户管理员放行 web → board 整个项目后，跨项目依赖照常注入并连上库"   "[ -n \"\$(kubectl -n $WEB get secret peek-fuheng-env -o jsonpath='{.data.FUHENG_MESSAGES_DB_URL}' 2>/dev/null)\" ] && [ \"\$(jp $WEB apps.fuheng.dev peek '{.status.phase}')\" = Running ]"
$FH delete app peek -t acme -p web -e dev --approve --wait --timeout 120 >/dev/null 2>&1
$FH delete policy web-to-board-data -t acme --approve --wait --timeout 60 >/dev/null 2>&1

step "6. 跨租户互通：双方各自声明才生效"
$FH apply -f $EX/allow-globex-acme.yaml --approve --wait --timeout 60 >/dev/null
check "只有 acme 一方声明时，globex 仍访问不到" "expect_reach no reach_http $GLOBEX $GB_URL"
$FH apply -f $EX/allow-globex-acme-source.yaml --approve --wait --timeout 60 >/dev/null
check "globex 也声明后，globex 能访问 acme/board" "expect_reach yes reach_http $GLOBEX $GB_URL"
$FH delete policy from-globex -t acme --approve --wait --timeout 60 >/dev/null
check "acme 撤回声明后，又不通了" "expect_reach no reach_http $GLOBEX $GB_URL"
out=$($FH apply -f $EX/foreign-rule.yaml --approve 2>&1)
check "替别的租户声明放行规则：生成计划时被拒绝" "echo \"\$out\" | grep -q '不能替别的租户声明'"

step "7. 配额"
$FH apply -f $EX/quota.yaml --approve --wait --timeout 60 >/dev/null
# 策略变化后由内核异步落到各命名空间；K8s 会把数量规范化（1024Mi 写成 1Gi）
quota_set() { [ "$(jp $GLOBEX resourcequota fuheng-quota '{.spec.hard.requests\.memory}')" = 1Gi ] && [ "$(jp f-globex resourcequota fuheng-quota '{.spec.hard.requests\.cpu}')" = 1 ]; }
check "globex 的每个命名空间都有配额兜底（ResourceQuota）" "expect_reach yes quota_set"
check "acme 没有配额策略，不设上限" "! kubectl -n $BOARD get resourcequota fuheng-quota >/dev/null 2>&1"
out=$($FH apply -f $EX/over-quota.yaml --approve 2>&1); rc=$?
echo "$out" | grep -E "超出" | sed 's/^/    /'
check "超配额的变更在生成计划时被拒绝，并说明超了多少" "[ $rc -ne 0 ] && echo \"\$out\" | grep -q '超出租户 globex 的配额' && echo \"\$out\" | grep -q '内存'"
check "没写资源的容器由默认值补上请求（LimitRange）" \
  "[ \"\$(kubectl -n $BOARD get pod -l fuheng.dev/app=guestbook -o jsonpath='{.items[0].spec.containers[0].resources.requests.memory}')\" = 128Mi ]"

step "8. 外部 Harness 的会话出站上限（KN-03）"
AK=$(mktemp)
$FH agent create harness -t globex --hours 1 -o "$AK" >/dev/null 2>&1
calls=(catalog '{"topic":"App"}')
for _ in $(seq 1 15); do calls+=(status '{"kind":"App","name":"probe","project":"shop","env":"dev"}'); done
out=$(python3 scripts/mcp_client.py "$FH" "$AK" "${calls[@]}" 2>/dev/null)
okn=$(grep -c '== status（isError=false）' <<<"$out"); refused=$(grep -c '已达上限' <<<"$out")
check "同一会话里先正常返回 $okn 次，累计到 500 字节后拒绝返回（$refused 次）" "[ $okn -ge 1 ] && [ $refused -ge 1 ] && grep -q 'KN-03' <<<\"\$out\""
check "查目录（平台自己的说明）不计入" "grep -q '== catalog（isError=false）' <<<\"\$out\""
rm -f "$AK"

step "9. 资源占用"
for name in fuheng-kernel kv-hosted pg-hosted; do
  pid=$(pgrep -x "$name" | head -1); [ -n "$pid" ] && echo "  $name 进程 PSS $(pss "$pid") MiB"
done
pid=$(pgrep -x valkey-server | head -1); [ -n "$pid" ] && echo "  缓存实例（valkey-server）PSS $(pss "$pid") MiB"
pid=$(pgrep -x guestbook | head -1); [ -n "$pid" ] && echo "  示例留言板 PSS $(pss "$pid") MiB"

rm -f "$CA"
echo
echo "通过 $pass 项，失败 $fail 项"
[ "$fail" -eq 0 ]
