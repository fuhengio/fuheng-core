# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
"""S3 摸底：把契约的 JSON Schema 转成 K8s CRD，并统计转换中丢失的约束。

用法：python convert.py <契约仓库目录> <输出目录>

K8s 的 CRD 要求"结构化 schema"，与 JSON Schema 2020-12 有以下差别，本脚本逐项处理并记录：
  - 不支持 $ref / $defs        → 内联展开
  - 不支持 const               → 改为只有一个值的 enum
  - 不认识 x-enum-ref 等自定义键 → 删除
  - 不支持 if/then、dependentRequired、allOf 条件、oneOf/anyOf 里带结构 → 删除，记为"需由准入校验实现"
  - additionalProperties: false → 删除（K8s 默认会裁掉未声明字段，但不会报错，记为"语义变化"）
  - uniqueItems                → 标量数组改为 x-kubernetes-list-type: set
  - 契约的 metadata（tenant/project/env/name）与 K8s 的 ObjectMeta 不同 → 从 schema 中去掉，改由映射层处理
"""
from __future__ import annotations

import copy
import json
import pathlib
import sys
from collections import Counter

import yaml

CONTRACT = pathlib.Path(sys.argv[1])
OUT = pathlib.Path(sys.argv[2])
OUT.mkdir(parents=True, exist_ok=True)

GROUP = "fuheng.dev"
VERSION = "v0"
# MVP 范围内的对象
TARGETS = {"App": "app", "Data": "data", "Route": "route", "Secret": "secret"}

SCHEMAS = {}
for p in (CONTRACT / "schemas").glob("*.schema.yaml"):
    d = yaml.safe_load(p.read_text(encoding="utf-8"))
    SCHEMAS[p.name] = d

lost = Counter()          # 丢失的约束种类及次数
lost_where = {}           # 种类 → 示例位置


def note(kind: str, where: str) -> None:
    lost[kind] += 1
    lost_where.setdefault(kind, where)


def resolve(ref: str, current_file: str) -> tuple[dict, str]:
    file_part, _, frag = ref.partition("#")
    fname = file_part or current_file
    node = SCHEMAS[fname]
    for part in [x for x in frag.split("/") if x]:
        node = node[part]
    return node, fname


def convert(node, current_file: str, where: str, depth: int = 0):
    if depth > 40:
        raise RecursionError(where)
    if isinstance(node, list):
        return [convert(x, current_file, f"{where}[]", depth + 1) for x in node]
    if not isinstance(node, dict):
        return node

    if "$ref" in node:
        target, fname = resolve(node["$ref"], current_file)
        merged = copy.deepcopy(target)
        for k, v in node.items():
            if k != "$ref":
                merged[k] = v
        return convert(merged, fname, where, depth + 1)

    out = {}
    for k, v in node.items():
        if k in ("$schema", "$id", "$defs", "title"):
            continue
        if k.startswith("x-") and not k.startswith("x-kubernetes-"):
            continue
        if k == "const":
            out["enum"] = [v]
            continue
        if k in ("if", "then", "else", "dependentRequired", "allOf", "not"):
            note(f"条件约束 {k}", where)
            continue
        if k in ("oneOf", "anyOf"):
            # 只带 required 的 oneOf/anyOf 在结构化 schema 中是允许的；带结构的不行
            if all(isinstance(x, dict) and set(x) <= {"required"} for x in v):
                out[k] = copy.deepcopy(v)
            else:
                note(f"带结构的 {k}", where)
            continue
        if k == "additionalProperties":
            if v is False:
                note("禁止未声明字段（additionalProperties: false）", where)
                continue
            out[k] = convert(v, current_file, f"{where}.*", depth + 1)
            continue
        if k == "uniqueItems":
            if v:
                out["x-kubernetes-list-type"] = "set"
            continue
        if k == "properties":
            out[k] = {pk: convert(pv, current_file, f"{where}.{pk}", depth + 1) for pk, pv in v.items()}
            continue
        if k == "items":
            out[k] = convert(v, current_file, f"{where}[]", depth + 1)
            continue
        out[k] = v

    # 结构化 schema 要求每个节点都声明 type
    if "type" not in out:
        if "properties" in out:
            out["type"] = "object"
        elif "enum" in out:
            vals = out["enum"]
            out["type"] = "integer" if all(isinstance(x, int) for x in vals) else "string"
        elif "items" in out:
            out["type"] = "array"
    if out.get("type") == "object" and "properties" not in out and "additionalProperties" not in out:
        out["x-kubernetes-preserve-unknown-fields"] = True
        note("自由格式对象（保留未知字段）", where)
    # x-kubernetes-list-type: set 只允许用于标量数组
    if out.get("x-kubernetes-list-type") == "set" and out.get("items", {}).get("type") == "object":
        out["x-kubernetes-list-type"] = "atomic"
        note("对象数组的唯一性", where)
    return out


def crd_for(kind: str, base: str) -> dict:
    fname = f"{base}.schema.yaml"
    src = SCHEMAS[fname]
    spec = convert(src["properties"]["spec"], fname, f"{kind}.spec")
    # 顶层的 allOf（如 Model、Route 里按类型决定必填项）
    for k in ("allOf", "if", "then"):
        if k in src:
            note(f"条件约束 {k}", f"{kind}（顶层）")
    plural = base + ("es" if base.endswith("s") else "s")
    return {
        "apiVersion": "apiextensions.k8s.io/v1",
        "kind": "CustomResourceDefinition",
        "metadata": {"name": f"{plural}.{GROUP}"},
        "spec": {
            "group": GROUP,
            "names": {"kind": kind, "plural": plural, "singular": base, "listKind": f"{kind}List"},
            "scope": "Namespaced",
            "versions": [{
                "name": VERSION, "served": True, "storage": True,
                "subresources": {"status": {}},
                "schema": {"openAPIV3Schema": {
                    "type": "object",
                    "properties": {
                        "apiVersion": {"type": "string"},
                        "kind": {"type": "string"},
                        "metadata": {"type": "object"},
                        "spec": spec,
                        "status": {"type": "object", "x-kubernetes-preserve-unknown-fields": True},
                    },
                    "required": ["spec"],
                }},
            }],
        },
    }


for kind, base in TARGETS.items():
    crd = crd_for(kind, base)
    (OUT / f"crd-{base}.yaml").write_text(
        "# 由 spikes/s3-crd/convert.py 从契约生成，请勿手改\n" + yaml.safe_dump(crd, allow_unicode=True, sort_keys=False),
        encoding="utf-8")

report = {"lost": dict(lost), "examples": lost_where}
(OUT / "lost.json").write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
print("生成:", ", ".join(f"crd-{b}.yaml" for b in TARGETS.values()))
print("转换中丢失或改变的约束：")
for k, n in lost.most_common():
    print(f"  {n:3d} 处  {k}   例：{lost_where[k]}")
