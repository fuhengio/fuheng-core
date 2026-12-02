#!/usr/bin/env bash
# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
#
# 依次运行各迭代的端到端验收，只打印失败项、用时和每个迭代的汇总。
# 用法：bash scripts/e2e-all.sh [迭代编号...]，默认全部
set -uo pipefail
cd "$(dirname "$0")/.."
rc=0
for i in "${@:-1 2 3 4 5}"; do
  for n in $i; do
    echo "##### 迭代 $n"
    bash "scripts/e2e-iteration$n.sh" 2>&1 | grep -E "  失败|用时|PSS|通过 [0-9]+ 项"
    [ "${PIPESTATUS[0]}" -eq 0 ] || rc=1
  done
done
exit $rc
