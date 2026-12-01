# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
"""S5 摸底：模拟平台自己的审批通道。批准时绑定计划的哈希值。

用法：python approve.py <计划编号> [--reject]
"""
import json
import os
import pathlib
import sys
import time

STATE = pathlib.Path(os.environ.get("STATE_DIR", "/tmp/fuheng-s5"))
plan_id = sys.argv[1]
p = STATE / f"{plan_id}.json"
rec = json.loads(p.read_text(encoding="utf-8"))
if "--reject" in sys.argv:
    rec["status"] = "rejected"
else:
    rec["status"] = "approved"
    rec["approved_hash"] = rec["hash"]
    rec["approved_at"] = time.time()
    rec["approved_by"] = {"type": "human", "channel": "console"}
p.write_text(json.dumps(rec, ensure_ascii=False, indent=2), encoding="utf-8")
print(f"{plan_id}: {rec['status']}")
