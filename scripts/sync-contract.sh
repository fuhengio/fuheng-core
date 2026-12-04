#!/usr/bin/env bash
# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
#
# 把内核依赖的契约文件从 fuheng-contract 复制到 contract/，并记下契约的提交号。
# 用法：bash scripts/sync-contract.sh [契约仓库目录，默认 ../fuheng-contract]
set -euo pipefail
cd "$(dirname "$0")/.."
SRC="${1:-../fuheng-contract}"

[ -f "$SRC/registry/kinds.yaml" ] || { echo "找不到契约仓库：$SRC"; exit 1; }
if [ -n "$(git -C "$SRC" status --porcelain)" ]; then
  echo "契约仓库有未提交的改动，请先提交再同步"; exit 1
fi
PY=python3; $PY -c "" 2>/dev/null || PY=python
(cd "$SRC" && $PY tools/gen_crd.py --check)

rm -rf contract/crds contract/registry contract/lifecycle
mkdir -p contract/crds contract/registry contract/lifecycle
cp "$SRC"/crds/*.yaml contract/crds/
cp "$SRC"/registry/kinds.yaml "$SRC"/registry/action-classes.yaml "$SRC"/registry/routing-matrix.yaml "$SRC"/registry/enums.yaml contract/registry/
cp "$SRC"/lifecycle/lifecycle.proto contract/lifecycle/
git -C "$SRC" rev-parse HEAD > contract/CONTRACT_REF
echo "已同步契约 $(cut -c1-7 contract/CONTRACT_REF)"
