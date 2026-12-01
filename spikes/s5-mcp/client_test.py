# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
"""S5 摸底测试：用标准的 MCP 客户端（与 Harness 走同一协议）按顺序调用四个工具，检验端到端流程与审批边界。

前提：S3 的 CRD 已安装；S2 的控制器可执行文件存在（由本脚本启动和停止）。
用法：python client_test.py <S2 控制器可执行文件>
"""
import asyncio
import json
import os
import subprocess
import sys
import time

from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client

HERE = os.path.dirname(os.path.abspath(__file__))
CONTROLLER = sys.argv[1]

APP_PROD = """
apiVersion: fuheng.dev/v0
kind: App
metadata: { name: hello, tenant: acme, project: demo, env: prod }
spec:
  source: { type: image, image: "docker.io/library/nginx:1.27-alpine" }
  ports: [ { name: http, port: 80 } ]
  replicas: { min: 1, max: 2 }
"""
APP_DEV = APP_PROD.replace("env: prod", "env: dev").replace("name: hello", "name: hello-dev")
DATA_BAD = """
apiVersion: fuheng.dev/v0
kind: Data
metadata: { name: orders, tenant: acme, project: demo, env: prod }
spec: { model: relational, protocol: mongodb }
"""

results = []


def check(name, cond, detail=""):
    results.append((name, bool(cond)))
    print(f"[{'通过' if cond else '失败'}] {name}" + (f"  —— {detail}" if detail else ""))


async def call(session, tool, **args):
    t = time.perf_counter()
    res = await session.call_tool(tool, args)
    ms = (time.perf_counter() - t) * 1000
    data = json.loads(res.content[0].text) if res.content else {}
    return data, ms


async def main():
    env = {**os.environ, "KUBECONFIG": "/etc/rancher/k3s/k3s.yaml"}
    ctrl = subprocess.Popen([CONTROLLER], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)
    for ns in ("f-acme-demo-prod", "f-acme-demo-dev"):
        subprocess.run(f"kubectl create namespace {ns} --dry-run=client -o yaml | kubectl apply -f -", shell=True,
                       capture_output=True, env=env)
        subprocess.run(["kubectl", "-n", ns, "delete", "apps.fuheng.dev", "--all", "--wait=true"], capture_output=True, env=env)
    try:
        params = StdioServerParameters(command=sys.executable, args=[os.path.join(HERE, "server.py")], env=env)
        async with stdio_client(params) as (r, w), ClientSession(r, w) as session:
            await session.initialize()
            tools = sorted(t.name for t in (await session.list_tools()).tools)
            check("列出工具", tools == ["apply", "catalog", "plan", "status"], str(tools))

            cat, ms = await call(session, "catalog")
            check("catalog 返回对象种类与能力", "App" in cat.get("kinds", {}) and len(cat.get("capabilities", [])) > 10, f"{ms:.0f} 毫秒")

            bad, ms = await call(session, "plan", description_yaml=DATA_BAD)
            check("不合规的描述在计划阶段被拒绝", not bad["ok"] and bad["stage"] == "契约校验",
                  "; ".join(bad.get("errors", []))[:120])

            p, ms = await call(session, "plan", description_yaml=APP_PROD)
            check("生产环境的应用生成计划且需要人批准", p["ok"] and "批准" in p["approval"], f"{p.get('summary')}，{ms:.0f} 毫秒")

            a1, _ = await call(session, "apply", plan_id=p["plan_id"])
            check("未批准时 apply 被拒绝", not a1["ok"], a1.get("error", ""))

            got = subprocess.run([sys.executable, os.path.join(HERE, "approve.py"), p["plan_id"]], capture_output=True, text=True)
            check("在平台审批通道批准", "approved" in got.stdout, got.stdout.strip())

            t0 = time.perf_counter()
            a2, _ = await call(session, "apply", plan_id=p["plan_id"])
            check("批准后 apply 成功", a2["ok"], a2.get("output", ""))

            phase = ""
            for _ in range(150):
                st, _ = await call(session, "status", tenant="acme", project="demo", env="prod", name="hello")
                phase = st.get("status", {}).get("phase", "")
                if phase == "Running":
                    break
                await asyncio.sleep(0.2)
            check("status 查到应用已运行", phase == "Running", f"执行到运行 {time.perf_counter() - t0:.2f} 秒")

            d, _ = await call(session, "plan", description_yaml=APP_DEV)
            a3, _ = await call(session, "apply", plan_id=d["plan_id"])
            check("开发环境的同类变更无需审批，可直接执行", d["ok"] and "无需审批" in d["approval"] and a3["ok"])

            replay, _ = await call(session, "apply", plan_id=p["plan_id"])
            check("已执行的计划不能重复执行", not replay["ok"], replay.get("error", ""))
    finally:
        ctrl.terminate()
    passed = sum(ok for _, ok in results)
    print(f"\n合计 {passed}/{len(results)} 项通过")


asyncio.run(main())
