# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
"""最小的 MCP 客户端：像 Harness 一样经标准输入输出驱动 fuheng mcp，用于端到端验收。

用法：python3 scripts/mcp_client.py <fuheng 可执行文件> <Agent 的 kubeconfig> <工具名> '<JSON 参数>' [<工具名> '<JSON 参数>' ...]
JSON 参数里可以写 descriptions_file 指向描述文件。
每次工具调用的结果打印为一段，开头是 "== 工具名（isError=...）"。工具名写 tools/list 时列出工具。
"""
from __future__ import annotations

import json
import subprocess
import sys


def main() -> int:
    exe, kubeconfig, *calls = sys.argv[1:]
    proc = subprocess.Popen([exe, "mcp", "--kubeconfig", kubeconfig], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            stderr=sys.stderr, text=True, encoding="utf-8", bufsize=1)
    seq = 0

    def rpc(method: str, params: dict | None = None) -> dict:
        nonlocal seq
        seq += 1
        proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": seq, "method": method, "params": params or {}}) + "\n")
        proc.stdin.flush()
        line = proc.stdout.readline()
        if not line:
            raise SystemExit(f"fuheng mcp 没有响应（{method}）")
        return json.loads(line)

    init = rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "e2e", "version": "0"}})
    if "error" in init:
        print("== initialize 出错：", init["error"])
        return 1
    print(f"== initialize：协议 {init['result']['protocolVersion']}，服务 {init['result']['serverInfo']['name']}")
    proc.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
    proc.stdin.flush()
    while calls:
        name = calls.pop(0)
        if name == "tools/list":
            r = rpc("tools/list")
            print("== tools/list：" + "、".join(t["name"] for t in r["result"]["tools"]))
            continue
        args = json.loads(calls.pop(0))
        # 便于测试：descriptions_file 指向描述文件，读出内容作为 descriptions
        if "descriptions_file" in args:
            with open(args.pop("descriptions_file"), encoding="utf-8") as f:
                args["descriptions"] = f.read()
        r = rpc("tools/call", {"name": name, "arguments": args})
        res = r.get("result", {})
        print(f"== {name}（isError={str(res.get('isError')).lower()}）")
        for c in res.get("content", []):
            print(c.get("text", ""))
        if "error" in r:
            print("协议错误：", r["error"])
    proc.stdin.close()
    proc.wait(timeout=10)
    return 0


if __name__ == "__main__":
    sys.exit(main())
