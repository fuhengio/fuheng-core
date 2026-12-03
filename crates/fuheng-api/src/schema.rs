// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 按契约 CRD 的结构检查描述里有没有未定义的字段。
//!
//! 在提交端（命令行、MCP）生成计划之前做：未定义的字段可能是把密钥值写进了描述，
//! 这样的描述不能先存进计划对象再被内核拒绝，否则值已经留在了计划存储里。

use std::sync::OnceLock;

use serde_json::Value;

const CRDS: &[(&str, &str)] = &[
    ("App", include_str!("../../../contract/crds/apps.fuheng.dev.yaml")),
    ("Data", include_str!("../../../contract/crds/data.fuheng.dev.yaml")),
    ("Model", include_str!("../../../contract/crds/models.fuheng.dev.yaml")),
    ("Job", include_str!("../../../contract/crds/jobs.fuheng.dev.yaml")),
    ("Route", include_str!("../../../contract/crds/routes.fuheng.dev.yaml")),
    ("Policy", include_str!("../../../contract/crds/policies.fuheng.dev.yaml")),
    ("Agent", include_str!("../../../contract/crds/agents.fuheng.dev.yaml")),
    ("Credential", include_str!("../../../contract/crds/credentials.fuheng.dev.yaml")),
];

fn spec_schemas() -> &'static Vec<(&'static str, Value)> {
    static S: OnceLock<Vec<(&'static str, Value)>> = OnceLock::new();
    S.get_or_init(|| {
        CRDS.iter()
            .filter_map(|(k, y)| {
                let crd: Value = serde_yaml::from_str(y).ok()?;
                let spec = crd.pointer("/spec/versions/0/schema/openAPIV3Schema/properties/spec")?.clone();
                Some((*k, spec))
            })
            .collect()
    })
}

/// spec 里契约没有定义的字段（路径形如 .spec.value）
pub fn undeclared_fields(kind: &str, spec: &Value) -> Vec<String> {
    let Some((_, schema)) = spec_schemas().iter().find(|(k, _)| *k == kind) else { return Vec::new() };
    let mut out = Vec::new();
    walk(schema, spec, ".spec", &mut out);
    out
}

fn walk(schema: &Value, v: &Value, path: &str, out: &mut Vec<String>) {
    if schema.get("x-kubernetes-preserve-unknown-fields") == Some(&Value::Bool(true)) {
        return;
    }
    match v {
        Value::Object(o) => {
            let props = schema.get("properties").and_then(Value::as_object);
            let extra = schema.get("additionalProperties");
            for (k, val) in o {
                let p = format!("{path}.{k}");
                match (props.and_then(|ps| ps.get(k)), extra) {
                    (Some(s), _) => walk(s, val, &p, out),
                    (None, Some(s @ Value::Object(_))) => walk(s, val, &p, out),
                    (None, Some(Value::Bool(true))) => {}
                    // 没有 properties 也没有 additionalProperties 的对象，结构由别处约束，不在这里判断
                    (None, None) if props.is_none() => {}
                    _ => out.push(p),
                }
            }
        }
        Value::Array(a) => {
            if let Some(items) = schema.get("items") {
                for (i, x) in a.iter().enumerate() {
                    walk(items, x, &format!("{path}[{i}]"), out);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn finds_undeclared() {
        let s = json!({ "type": "password", "version": 1, "keys": ["password"], "value": "x" });
        assert_eq!(undeclared_fields("Credential", &s), vec![".spec.value"]);
        let a = json!({ "source": { "type": "image", "image": "nginx" }, "securityContext": { "privileged": true },
                        "env": [ { "name": "A", "value": "1", "secret": "x" } ] });
        assert_eq!(undeclared_fields("App", &a), vec![".spec.env[0].secret", ".spec.securityContext"]);
        let ok = json!({ "source": { "type": "image", "image": "nginx" }, "ports": [ { "name": "http", "port": 80 } ] });
        assert!(undeclared_fields("App", &ok).is_empty());
    }
}
