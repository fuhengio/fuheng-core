#!/usr/bin/env bash
# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
#
# 公网域名自动申请证书（ACME）的端到端验收，用 Pebble（Let's Encrypt 提供的测试用证书机构）在本机进行。
# 不在 e2e-all.sh 里：要从 ghcr.io 拉取 Pebble 的两个镜像。
# 前提：已运行 scripts/build-kernel-image.sh；KUBECONFIG 指向测试集群；本机有 openssl、curl。
# 会创建并删除命名空间 acme-test、f-acme-shop-dev；结束时关闭 ACME 设置。
# 用法：bash scripts/e2e-acme-pebble.sh
set -uo pipefail
cd "$(dirname "$0")/.."
FH=dist/fuheng
NS=f-acme-shop-dev
# 每次用不同的域名：内核对申请失败的域名 15 分钟内不重试，上一次运行的失败不影响本次
RUN=$(date +%s)
HOST=acme-e2e-$RUN.fuheng-e2e.example
FAIL_HOST=fail-e2e-$RUN.fuheng-e2e.example
PEBBLE_IMAGE=${PEBBLE_IMAGE:-ghcr.io/letsencrypt/pebble:latest}
CHALL_IMAGE=${CHALL_IMAGE:-ghcr.io/letsencrypt/pebble-challtestsrv:latest}
WORK=$(mktemp -d)
pass=0; fail=0
ok()   { pass=$((pass + 1)); echo "  通过：$1"; }
bad()  { fail=$((fail + 1)); echo "  失败：$1"; }
step() { echo; echo "== $1"; }
check() { if eval "$2"; then ok "$1"; else bad "$1"; fi; }
jp() { kubectl -n "$1" get "$2" "$3" -o jsonpath="$4" 2>/dev/null; }
cleanup() {
  $FH install --acme-directory off >/dev/null 2>&1
  kubectl delete ns acme-test $NS --ignore-not-found --wait=false >/dev/null 2>&1
  rm -rf "$WORK"
}
trap cleanup EXIT

step "0. 清理上一次运行的残留"
kubectl delete ns acme-test $NS --ignore-not-found --wait=true >/dev/null 2>&1
ok "已清理"

step "1. 部署 Pebble 与它的测试 DNS"
# Pebble 的 HTTPS 证书：自签一个根证书，签发 pebble.acme-test.svc；内核用这个根证书校验 Pebble
openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=e2e-pebble-root -keyout "$WORK/ca.key" -out "$WORK/ca.pem" 2>/dev/null
openssl req -newkey rsa:2048 -nodes -subj /CN=pebble.acme-test.svc -keyout "$WORK/tls.key" -out "$WORK/tls.csr" 2>/dev/null
printf 'subjectAltName=DNS:pebble.acme-test.svc\n' >"$WORK/ext"
openssl x509 -req -in "$WORK/tls.csr" -CA "$WORK/ca.pem" -CAkey "$WORK/ca.key" -CAcreateserial -days 1 -extfile "$WORK/ext" -out "$WORK/tls.crt" 2>/dev/null
cat >"$WORK/pebble-config.json" <<'EOF'
{ "pebble": { "listenAddress": "0.0.0.0:14000", "managementListenAddress": "0.0.0.0:15000",
  "certificate": "/certs/tls.crt", "privateKey": "/certs/tls.key",
  "httpPort": 80, "tlsPort": 443, "ocspResponderURL": "", "externalAccountBindingRequired": false } }
EOF
NODE_IP=$(kubectl get node -o jsonpath='{.items[0].status.addresses[?(@.type=="InternalIP")].address}')
kubectl create ns acme-test >/dev/null
kubectl -n acme-test create secret tls pebble-tls --cert="$WORK/tls.crt" --key="$WORK/tls.key" >/dev/null
kubectl -n acme-test create configmap pebble-config --from-file="$WORK/pebble-config.json" >/dev/null
kubectl -n acme-test apply -f - >/dev/null <<EOF
apiVersion: v1
kind: Service
metadata: { name: challtestsrv }
spec:
  selector: { app: challtestsrv }
  ports: [ { name: dns-udp, port: 8053, protocol: UDP }, { name: dns-tcp, port: 8053, protocol: TCP }, { name: mgmt, port: 8055 } ]
---
apiVersion: apps/v1
kind: Deployment
metadata: { name: challtestsrv }
spec:
  selector: { matchLabels: { app: challtestsrv } }
  template:
    metadata: { labels: { app: challtestsrv } }
    spec:
      containers:
        - name: challtestsrv
          image: $CHALL_IMAGE
          # 所有域名都解析到节点：入口网关用 hostPort 占用节点的 80 端口
          args: [ -defaultIPv4, "$NODE_IP", -defaultIPv6, "", -dnsserver, ":8053", -http01, "", -https01, "", -tlsalpn01, "", -doh, "" ]
---
apiVersion: v1
kind: Service
metadata: { name: pebble }
spec:
  selector: { app: pebble }
  ports: [ { name: acme, port: 14000 }, { name: mgmt, port: 15000 } ]
EOF
for i in $(seq 1 60); do DNS_IP=$(jp acme-test svc challtestsrv '{.spec.clusterIP}'); [ -n "$DNS_IP" ] && break; sleep 1; done
kubectl -n acme-test apply -f - >/dev/null <<EOF
apiVersion: apps/v1
kind: Deployment
metadata: { name: pebble }
spec:
  selector: { matchLabels: { app: pebble } }
  template:
    metadata: { labels: { app: pebble } }
    spec:
      containers:
        - name: pebble
          image: $PEBBLE_IMAGE
          args: [ -config, /config/pebble-config.json, -dnsserver, "$DNS_IP:8053" ]
          env: [ { name: PEBBLE_VA_NOSLEEP, value: "1" }, { name: PEBBLE_WFE_NONCEREJECT, value: "0" } ]
          volumeMounts: [ { name: config, mountPath: /config }, { name: certs, mountPath: /certs } ]
      volumes:
        - { name: config, configMap: { name: pebble-config } }
        - { name: certs, secret: { secretName: pebble-tls } }
EOF
kubectl -n acme-test rollout status deploy/challtestsrv deploy/pebble --timeout=300s >/dev/null 2>&1
check "Pebble 与测试 DNS 就绪" "kubectl -n acme-test rollout status deploy/pebble --timeout=5s >/dev/null 2>&1 && kubectl -n acme-test rollout status deploy/challtestsrv --timeout=5s >/dev/null 2>&1"

step "2. 配置 ACME，提交带自有域名的入口"
$FH install --acme-directory https://pebble.acme-test.svc:14000/dir --acme-email e2e@fuheng-e2e.example --acme-ca-file "$WORK/ca.pem" | grep -E 'ACME|证书' | sed 's/^/    /'
check "fuheng-config 里记下 ACME 目录与根证书" \
  "[ \"\$(jp fuheng-system cm fuheng-config '{.data.acmeDirectory}')\" = https://pebble.acme-test.svc:14000/dir ] && jp fuheng-system cm fuheng-config '{.data.acmeCaCert}' | grep -q 'BEGIN CERTIFICATE'"
cat >"$WORK/site.yaml" <<EOF
apiVersion: fuheng.dev/v0
kind: App
metadata: { name: site, tenant: acme, project: shop, env: dev }
spec:
  source: { type: image, image: "docker.io/library/nginx:1.27-alpine" }
  ports: [ { name: http, port: 80 } ]
  health: { path: / }
  resources: { cpu: 50m, memory: 32Mi }
---
apiVersion: fuheng.dev/v0
kind: Route
metadata: { name: site, tenant: acme, project: shop, env: dev }
spec:
  type: http
  target: { app: site, port: http }
  http: { host: $HOST, tls: { mode: auto } }
EOF
t0=$(date +%s)
$FH apply -f "$WORK/site.yaml" --approve --wait --timeout 180 >/dev/null 2>&1
for i in $(seq 1 90); do [ "$(jp $NS route site '{.status.tls.issuer}')" = acme ] && break; sleep 2; done
check "证书由 ACME 证书机构签发（用时 $(( $(date +%s) - t0 )) 秒；说明：$(jp $NS route site '{.status.message}')）" \
  "[ \"\$(jp $NS route site '{.status.tls.issuer}')\" = acme ]"
check "验证令牌用完即删" "[ -z \"\$(jp fuheng-system cm fuheng-acme-challenges '{.data}' | tr -d '{}')\" ]"
check "ACME 账户存在密钥库里" "kubectl -n fuheng-system get secret fuheng-acme-account >/dev/null 2>&1"

step "3. 用 Pebble 的根证书校验入口的证书"
PEBBLE_IP=$(kubectl -n acme-test get pod -l app=pebble -o jsonpath='{.items[0].status.podIP}')
curl -sk "https://$PEBBLE_IP:15000/roots/0" >"$WORK/pebble-root.pem"
code=$(curl -s -o /dev/null -w '%{http_code}' --max-time 10 --cacert "$WORK/pebble-root.pem" --resolve "$HOST:443:127.0.0.1" "https://$HOST/")
check "HTTPS 访问返回 200，证书经 Pebble 根证书校验通过（$code）" "[ \"$code\" = 200 ]"
check "平台根证书校验不通过（确认不是平台签发的）" \
  "! curl -s -o /dev/null --max-time 10 --cacert <($FH ca) --resolve '$HOST:443:127.0.0.1' 'https://$HOST/'"

step "4. 内网域名仍由平台根证书签发"
sed -i "s/host: $HOST/host: site.shop.internal/" "$WORK/site.yaml"
$FH apply -f "$WORK/site.yaml" --approve --wait --timeout 120 >/dev/null 2>&1
for i in $(seq 1 30); do [ "$(jp $NS route site '{.status.tls.issuer}')" = platform-ca ] && break; sleep 2; done
check "site.shop.internal 的证书来自平台根证书（$(jp $NS route site '{.status.tls.issuer}')）" \
  "[ \"\$(jp $NS route site '{.status.tls.issuer}')\" = platform-ca ]"

step "5. 申请失败：先用平台证书顶上，说明里写明重试时间"
sed -i "s/host: site.shop.internal/host: $FAIL_HOST/" "$WORK/site.yaml"
# 让 Pebble 的验证落空：测试 DNS 把这个域名解析到一个不存在的地址
kubectl -n acme-test port-forward svc/challtestsrv 18055:8055 >/dev/null 2>&1 &
PF=$!
sleep 2
curl -s -X POST -d '{"host":"'"$FAIL_HOST"'","addresses":["192.0.2.1"]}' http://127.0.0.1:18055/add-a >/dev/null
kill $PF 2>/dev/null
$FH apply -f "$WORK/site.yaml" --approve --wait --timeout 120 >/dev/null 2>&1
for i in $(seq 1 90); do jp $NS route site '{.status.message}' | grep -q 重试 && break; sleep 2; done
check "失败时入口仍可用 HTTPS（平台证书顶上），说明里写明原因和重试时间（$(jp $NS route site '{.status.message}')）" \
  "[ \"\$(jp $NS route site '{.status.tls.issuer}')\" = platform-ca ] && jp $NS route site '{.status.message}' | grep -q 重试"

echo
echo "通过 $pass 项，失败 $fail 项"
[ $fail -eq 0 ]
