# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
"""S3 摸底第二步：
1. 给 CRD 加上 CEL 校验规则（x-kubernetes-validations），把转换中丢失的条件约束和部分语义规则补回来；
2. 把契约的正例、反例映射成 K8s 的自定义资源，用于在 k3s 上实测哪些会被拒绝。

映射规则（契约描述 → K8s 资源）：
  metadata.name                      → metadata.name
  metadata.tenant / project / env    → 命名空间 f-<tenant>-<project>-<env>，并写成标签 fuheng.dev/tenant 等
  metadata.aliases / labels          → 标签与注解
  apiVersion fuheng.dev/v0           → 不变

用法：python map_examples.py <契约仓库目录> <输出目录>
"""
from __future__ import annotations

import pathlib
import sys

import yaml

CONTRACT = pathlib.Path(sys.argv[1])
OUT = pathlib.Path(sys.argv[2])
KINDS = {"App": "app", "Data": "data", "Route": "route", "Secret": "secret"}

enums = yaml.safe_load((CONTRACT / "registry" / "enums.yaml").read_text(encoding="utf-8"))
model_protocols = enums["model_protocols"]

# ---------- 1. CEL 规则 ----------
proto_map = "{" + ", ".join(f"'{m}': [{', '.join(repr(p) for p in ps)}]" for m, ps in model_protocols.items()) + "}"
CEL = {
    "data": [
        {"rule": f"self.protocol in {proto_map}[self.model]", "message": "R1：该数据模型不支持此协议"},
        {"rule": "!has(self.engine) || (has(self.instance) && self.instance == 'dedicated')",
         "message": "R5：指定了引擎版本的对象必须使用独立实例"},
    ],
    "route": [
        {"rule": "self.type == 'http' || has(self.port)", "message": "四层入口必须指定端口"},
        {"rule": "self.type == 'http' || (!has(self.http) && !has(self.canary))", "message": "四层入口不能带 HTTP 设置或灰度"},
    ],
    "app": [],
}
SOURCE_CEL = [
    {"rule": "self.type != 'repo' || has(self.repo)", "message": "代码仓库来源必须给出 repo"},
    {"rule": "self.type != 'image' || has(self.image)", "message": "镜像来源必须给出 image"},
    {"rule": "self.type != 'artifact' || (has(self.artifact) && has(self.runtime))", "message": "制品来源必须给出 artifact 和 runtime"},
]
TLS_CEL = [{"rule": "self.mode != 'custom' || has(self.certificate)", "message": "自带证书时必须引用证书"}]

for base in KINDS.values():
    p = OUT / f"crd-{base}.yaml"
    crd = yaml.safe_load(p.read_text(encoding="utf-8"))
    spec = crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]
    if CEL.get(base):
        spec["x-kubernetes-validations"] = CEL[base]
    if base == "app":
        spec["properties"]["source"]["x-kubernetes-validations"] = SOURCE_CEL
    if base == "route":
        spec["properties"]["http"]["properties"]["tls"]["x-kubernetes-validations"] = TLS_CEL
    (OUT / f"crd-{base}-cel.yaml").write_text(
        "# 由 spikes/s3-crd/map_examples.py 在 crd-*.yaml 基础上加 CEL 规则生成\n"
        + yaml.safe_dump(crd, allow_unicode=True, sort_keys=False), encoding="utf-8")

# ---------- 2. 示例映射 ----------
def to_cr(doc: dict) -> dict:
    md = doc["metadata"]
    ns = "-".join(["f", md["tenant"], md.get("project", "default"), md.get("env", "prod")])
    labels = {"fuheng.dev/tenant": md["tenant"], "fuheng.dev/project": md.get("project", "default"),
              "fuheng.dev/env": md.get("env", "prod")}
    labels.update(md.get("labels", {}))
    meta = {"name": md["name"], "namespace": ns[:63], "labels": labels}
    if md.get("aliases"):
        meta["annotations"] = {"fuheng.dev/aliases": ",".join(md["aliases"])}
    return {"apiVersion": doc["apiVersion"], "kind": doc["kind"], "metadata": meta, "spec": doc["spec"]}


namespaces = set()
for sub in ("valid", "invalid"):
    d = OUT / "cr" / sub
    d.mkdir(parents=True, exist_ok=True)
    for old in d.glob("*.yaml"):
        old.unlink()
    for path in sorted((CONTRACT / "examples" / sub).glob("*.yaml")):
        text = path.read_text(encoding="utf-8")
        doc = yaml.safe_load(text)
        if not isinstance(doc, dict) or doc.get("kind") not in KINDS or "tenant" not in doc.get("metadata", {}):
            continue
        expect = ""
        for line in text.splitlines():
            if line.startswith("# expect:"):
                expect = line.split(":", 1)[1].strip()
                break
        cr = to_cr(doc)
        namespaces.add(cr["metadata"]["namespace"])
        header = f"# 来源：examples/{sub}/{path.name}\n" + (f"# 契约预期：{expect}\n" if expect else "")
        (d / path.name).write_text(header + yaml.safe_dump(cr, allow_unicode=True, sort_keys=False), encoding="utf-8")

(OUT / "cr" / "namespaces.txt").write_text("\n".join(sorted(namespaces)) + "\n", encoding="utf-8")
print("正例", len(list((OUT / "cr" / "valid").glob("*.yaml"))), "个，反例", len(list((OUT / "cr" / "invalid").glob("*.yaml"))), "个；命名空间", len(namespaces), "个")
