#!/usr/bin/env bash
# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
#
# H5 性能隔离测量（被测机）：两个租户各部署一个示例留言板（嘈杂租户设配额），导出平台根证书。
# 安静租户 acme 的留言板：guestbook-board-dev.acme.<基础域名>
# 嘈杂租户 globex 的留言板：guestbook-shop-dev.globex.<基础域名>
# 前提：已用 install.sh 装好符衡。用法：sudo bash scripts/h5-setup.sh [根证书输出路径，默认 ./fuheng-ca.pem]
set -euo pipefail
cd "$(dirname "$0")/.."
export KUBECONFIG=${KUBECONFIG:-/etc/rancher/k3s/k3s.yaml}
FH=$(command -v fuheng || echo dist/fuheng)
OUT="${1:-fuheng-ca.pem}"
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
cp examples/iteration5/guestbook.yaml "$TMP/quiet.yaml"
sed 's/tenant: acme, project: board/tenant: globex, project: shop/' examples/iteration5/guestbook.yaml > "$TMP/noisy.yaml"
# 嘈杂租户有配额（H5："对一个租户施压"指在它的配额内压满）
cat > "$TMP/quota.yaml" <<'YAML'
apiVersion: fuheng.dev/v0
kind: Policy
metadata: { name: quota, tenant: globex }
spec: { type: quota, limits: { cpu: "1", memory: 2Gi, storage: 10Gi } }
YAML
t0=$(date +%s)
$FH apply -f "$TMP/quota.yaml" --approve --wait --timeout 60 >/dev/null
$FH apply -f "$TMP/quiet.yaml" --approve --wait --timeout 600 >/dev/null
$FH apply -f "$TMP/noisy.yaml" --approve --wait --timeout 600 >/dev/null
echo "两个留言板就绪，用时 $(( $(date +%s) - t0 )) 秒"
$FH ca > "$OUT"
echo "平台根证书：$OUT"
