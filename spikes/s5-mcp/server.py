# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
"""S5 摸底：统一接入层的最小 MCP 服务。

提供四个意图工具：catalog、plan、apply、status。要验证的是：
  1. 现成的 Harness 能通过 MCP 驱动平台完成"描述 → 计划 → 审批 → 执行 → 查状态"；
  2. 描述先经契约校验（直接复用契约仓库的 tools/validate.py），不合规的在计划阶段就被拒绝；
  3. 审批走平台自己的通道，Harness 无法自行批准（架构文档 10.4）。

审批通道在摸底里用命令行模拟：python approve.py <计划编号>。
计划存放在 STATE_DIR（默认 /tmp/fuheng-s5），正式版应存版本历史库（架构文档 5.2）。
"""
from __future__ import annotations

import hashlib
import json
import os
import pathlib
import subprocess
import sys
import time
import uuid

import yaml
from mcp.server.mcpserver import MCPServer  # mcp 2.x：FastMCP 已改名为 MCPServer

CONTRACT = pathlib.Path(os.environ.get("FUHENG_CONTRACT", "/mnt/e/APP_Store/AI_BaseData/oss/fuheng-contract"))
STATE = pathlib.Path(os.environ.get("STATE_DIR", "/tmp/fuheng-s5"))
STATE.mkdir(parents=True, exist_ok=True)
KUBECONFIG = os.environ.get("KUBECONFIG", "/etc/rancher/k3s/k3s.yaml")

# 直接复用契约的校验器（schema + 语义规则）
sys.path.insert(0, str(CONTRACT / "tools"))
import validate as contract  # noqa: E402

CHECKER = contract.Checker()
ACTIONS = CHECKER.actions
SUPPORTED_KINDS = {"App", "Data", "Route", "Secret"}

mcp = MCPServer("fuheng")


def kubectl(*args: str, stdin: str | None = None) -> subprocess.CompletedProcess:
    return subprocess.run(["kubectl", *args], input=stdin, capture_output=True, text=True,
                          env={**os.environ, "KUBECONFIG": KUBECONFIG})


def to_cr(doc: dict) -> dict:
    """契约描述 → K8s 资源（与 S3 的映射规则一致）。"""
    md = doc["metadata"]
    ns = "-".join(["f", md["tenant"], md.get("project", "default"), md.get("env", "prod")])[:63]
    labels = {"fuheng.dev/tenant": md["tenant"], "fuheng.dev/project": md.get("project", "default"),
              "fuheng.dev/env": md.get("env", "prod")}
    return {"apiVersion": doc["apiVersion"], "kind": doc["kind"],
            "metadata": {"name": md["name"], "namespace": ns, "labels": labels}, "spec": doc["spec"]}


def plan_path(plan_id: str) -> pathlib.Path:
    return STATE / f"{plan_id}.json"


@mcp.tool()
def catalog() -> dict:
    """列出平台能做什么：可以描述的对象种类、已登记的能力、各对象的必填字段。
    在不确定怎么描述一个应用时先调用它。"""
    kinds = {}
    for kind in sorted(SUPPORTED_KINDS):
        schema = CHECKER.schemas[contract.KIND_TO_SCHEMA[kind]]
        kinds[kind] = {"required_spec_fields": schema["properties"]["spec"].get("required", []),
                       "spec_fields": sorted(schema["properties"]["spec"].get("properties", {}))}
    return {
        "apiVersion": "fuheng.dev/v0",
        "kinds": kinds,
        "capabilities": sorted(CHECKER.capabilities),
        "data_classes": CHECKER.enums["data_class"],
        "notes": "描述必须带 metadata.tenant、project、env、name。所有变更先调用 plan，经人在平台审批后才能 apply。",
    }


@mcp.tool()
def plan(description_yaml: str) -> dict:
    """为一份对象描述（YAML，契约格式）生成变更计划，不做任何改动。
    返回计划编号、变更摘要、风险与审批要求；描述不合规时返回具体错误。"""
    try:
        doc = yaml.safe_load(description_yaml)
    except yaml.YAMLError as e:
        return {"ok": False, "stage": "解析", "errors": [str(e)]}
    if not isinstance(doc, dict) or doc.get("kind") not in SUPPORTED_KINDS:
        return {"ok": False, "stage": "范围", "errors": [f"摸底版只支持 {sorted(SUPPORTED_KINDS)}"]}

    errors = CHECKER.schema_errors(doc)
    if not errors:
        errors = [f"[{code}] {msg}" for code, msg in CHECKER.semantic_errors(doc)]
    if errors:
        return {"ok": False, "stage": "契约校验", "errors": errors}

    cr = to_cr(doc)
    current = kubectl("-n", cr["metadata"]["namespace"], "get", doc["kind"].lower() + ".fuheng.dev",
                      cr["metadata"]["name"], "-o", "json")
    op = "update" if current.returncode == 0 else "create"
    dry = kubectl("apply", "--dry-run=server", "--validate=strict", "-f", "-", stdin=json.dumps(cr))
    if dry.returncode != 0:
        return {"ok": False, "stage": "集群试运行", "errors": [dry.stderr.strip()]}

    action = "app.deploy" if doc["kind"] == "App" else "config.update"
    cls = ACTIONS[action]
    env = doc["metadata"].get("env", "prod")
    need_human = cls["approval"] == "human" or (cls["approval"] == "policy" and
                                               CHECKER.actions_doc["policy_default"][env] == "human")
    plan_id = "plan-" + uuid.uuid4().hex[:10]
    body = {"cr": cr, "op": op, "action": action}
    digest = "sha256:" + hashlib.sha256(json.dumps(body, sort_keys=True).encode()).hexdigest()
    record = {**body, "id": plan_id, "hash": digest, "risk": cls["risk_level"],
              "approval": "human" if need_human else "auto",
              "status": "pending_approval" if need_human else "approved",
              "created": time.time(), "expires": time.time() + 3600}
    plan_path(plan_id).write_text(json.dumps(record, ensure_ascii=False, indent=2), encoding="utf-8")
    verb = "新建" if op == "create" else "更新"
    return {
        "ok": True, "plan_id": plan_id, "hash": digest,
        "summary": f"{verb} {doc['kind']} {doc['metadata']['name']}（租户 {doc['metadata']['tenant']}，环境 {env}）",
        "risk": cls["risk_level"], "reversible": cls["reversibility"] == "reversible",
        "approval": "需要人在平台上批准后才能执行" if need_human else "无需审批，可直接 apply",
    }


@mcp.tool()
def apply(plan_id: str) -> dict:
    """执行一个已批准的计划。未批准、已过期或不存在的计划会被拒绝。
    Harness 不能批准计划，批准只能由人在平台的审批通道完成。"""
    p = plan_path(plan_id)
    if not p.exists():
        return {"ok": False, "error": "计划不存在"}
    rec = json.loads(p.read_text(encoding="utf-8"))
    if time.time() > rec["expires"]:
        return {"ok": False, "error": "计划已过期，请重新生成"}
    if rec["status"] != "approved":
        return {"ok": False, "error": f"计划状态为 {rec['status']}，需要人在平台上批准后才能执行", "plan_id": plan_id}
    if rec.get("approved_hash", rec["hash"]) != rec["hash"]:
        return {"ok": False, "error": "批准的内容与计划不一致"}
    res = kubectl("apply", "--validate=strict", "-f", "-", stdin=json.dumps(rec["cr"]))
    rec["status"] = "succeeded" if res.returncode == 0 else "failed"
    p.write_text(json.dumps(rec, ensure_ascii=False, indent=2), encoding="utf-8")
    return {"ok": res.returncode == 0, "output": (res.stdout or res.stderr).strip()}


@mcp.tool()
def status(tenant: str, project: str, env: str, name: str, kind: str = "App") -> dict:
    """查询一个对象的运行状态。"""
    ns = "-".join(["f", tenant, project, env])[:63]
    res = kubectl("-n", ns, "get", kind.lower() + ".fuheng.dev", name, "-o", "json")
    if res.returncode != 0:
        return {"ok": False, "error": res.stderr.strip()}
    obj = json.loads(res.stdout)
    return {"ok": True, "status": obj.get("status", {})}


if __name__ == "__main__":
    mcp.run()
