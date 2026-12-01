#!/usr/bin/env bash
# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
#
# S3 摸底第三步：在 k3s 上实测 CRD 与示例。
# 对每个正例、反例分别用三种方式提交（只做服务端试运行，不真正写入）：
#   plain   不带 CEL 的 CRD，默认字段校验（未声明字段只告警、静默删除）
#   strict  不带 CEL 的 CRD，严格字段校验（未声明字段直接拒绝）
#   cel     带 CEL 的 CRD，严格字段校验
# 用法：bash test_on_k3s.sh <s3-crd 目录>
set -uo pipefail
DIR="$1"
export KUBECONFIG=/etc/rancher/k3s/k3s.yaml

while read -r ns; do ns=${ns%$'\r'}; [ -n "$ns" ] && kubectl create namespace "$ns" --dry-run=client -o yaml | kubectl apply -f - >/dev/null; done < "$DIR/out/cr/namespaces.txt"

apply_crds() {  # $1 = 后缀（空或 -cel）
  for f in "$DIR"/out/crd-app$1.yaml "$DIR"/out/crd-data$1.yaml "$DIR"/out/crd-route$1.yaml "$DIR"/out/crd-secret$1.yaml; do
    kubectl apply -f "$f" >/dev/null || { echo "CRD 安装失败: $f"; kubectl apply -f "$f"; exit 1; }
  done
  for c in apps datas routes secrets; do kubectl wait --for=condition=Established crd/$c.fuheng.dev --timeout=60s >/dev/null; done
}

run() {  # $1 = 模式名, $2 = 字段校验方式
  local mode=$1 fv=$2
  for sub in valid invalid; do
    for f in "$DIR"/out/cr/$sub/*.yaml; do
      out=$(kubectl apply --dry-run=server --validate="$fv" -f "$f" 2>&1)
      if [ $? -eq 0 ]; then
        warn=$(grep -c -i "warning" <<<"$out")
        res="接受"; [ "$warn" -gt 0 ] && res="接受但告警"
      else
        res="拒绝"
      fi
      reason=$(tr '\n' ' ' <<<"$out" | grep -oE '(spec[^:]*: )?(Invalid value|Unsupported value|Required value|unknown field)[^*]{0,90}|[A-Z][0-9]+：[^,\"]{0,30}|四层[^,\"]{0,20}|制品[^,\"]{0,20}|not found[^,]{0,40}' | head -1)
      echo "$mode|$sub|$(basename "$f")|$res|$reason"
    done
  done
}

echo "== 安装不带 CEL 的 CRD =="
apply_crds ""
run plain warn
run strict strict
echo "== 安装带 CEL 的 CRD =="
apply_crds "-cel"
run cel strict
