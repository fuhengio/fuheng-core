// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 契约描述到 K8s 资源的转换，规则见契约 registry/kinds.yaml 的 mapping。纯函数，不访问集群。

use std::collections::BTreeMap;

use crate::{
    API_VERSION, KindInfo, Scope, kinds, labels,
    naming::{PLATFORM_NAMESPACE, project_namespace, tenant_namespace},
};
use serde_json::{Value, json};

#[derive(thiserror::Error, Debug, PartialEq)]
pub enum DescribeError {
    #[error("描述必须是一个对象")]
    NotObject,
    #[error("apiVersion 应为 {API_VERSION}，实际是 {0}")]
    ApiVersion(String),
    #[error("未知的对象种类 {0}{1}")]
    UnknownKind(String, &'static str),
    #[error("{0} 缺少 metadata.{1}")]
    MissingField(String, &'static str),
    #[error("{0} 的 metadata 里有未知字段 {1}")]
    UnknownMetadata(String, String),
    #[error("{0} 的顶层有未知字段 {1}")]
    UnknownTopLevel(String, String),
    #[error("{0} 的 metadata.{1} 应为字符串")]
    NotString(String, &'static str),
    #[error("{0} 有契约未定义的字段 {1}（描述里不能写密钥值；凭证的值请由人用 fuheng credential set 录入）")]
    UndeclaredFields(String, String),
}

/// 一份描述转换后的结果
#[derive(Debug)]
pub struct Target {
    pub kind: &'static KindInfo,
    pub name: String,
    pub namespace: String,
    /// 命名空间应带的标签；平台命名空间为空
    pub namespace_labels: BTreeMap<String, String>,
    /// 要写入集群的资源
    pub object: Value,
}

impl Target {
    pub fn display(&self) -> String {
        format!("{} {}", self.kind.kind, self.name)
    }
}

fn str_field(md: &serde_json::Map<String, Value>, kind: &str, key: &'static str) -> Result<Option<String>, DescribeError> {
    match md.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(DescribeError::NotString(kind.into(), key)),
    }
}

pub fn to_target(doc: &Value) -> Result<Target, DescribeError> {
    let obj = doc.as_object().ok_or(DescribeError::NotObject)?;
    let api = obj.get("apiVersion").and_then(Value::as_str).unwrap_or("");
    if api != API_VERSION {
        return Err(DescribeError::ApiVersion(api.into()));
    }
    let kind_name = obj.get("kind").and_then(Value::as_str).unwrap_or("");
    let kind = kinds::KINDS.iter().find(|k| k.kind == kind_name).ok_or_else(|| {
        let hint = if kind_name == "Secret" { "（契约 v0.2 起改名为 Credential）" } else { "" };
        DescribeError::UnknownKind(kind_name.into(), hint)
    })?;
    for k in obj.keys() {
        if !["apiVersion", "kind", "metadata", "spec"].contains(&k.as_str()) {
            return Err(DescribeError::UnknownTopLevel(kind.kind.into(), k.clone()));
        }
    }
    let empty = serde_json::Map::new();
    let md = obj.get("metadata").and_then(Value::as_object).unwrap_or(&empty);
    for k in md.keys() {
        if !["name", "tenant", "project", "env", "labels", "aliases", "scope"].contains(&k.as_str()) {
            return Err(DescribeError::UnknownMetadata(kind.kind.into(), k.clone()));
        }
    }
    let name = str_field(md, kind.kind, "name")?.ok_or(DescribeError::MissingField(kind.kind.into(), "name"))?;
    let platform = str_field(md, kind.kind, "scope")?.as_deref() == Some("platform");

    let mut obj_labels: BTreeMap<String, String> = BTreeMap::new();
    let (namespace, ns_labels) = if platform {
        (PLATFORM_NAMESPACE.to_string(), BTreeMap::new())
    } else {
        let tenant = str_field(md, kind.kind, "tenant")?.ok_or(DescribeError::MissingField(kind.kind.into(), "tenant"))?;
        let mut l = BTreeMap::from([(labels::TENANT.to_string(), tenant.clone())]);
        let ns = match kind.scope {
            Scope::Project => {
                let project = str_field(md, kind.kind, "project")?.ok_or(DescribeError::MissingField(kind.kind.into(), "project"))?;
                let env = str_field(md, kind.kind, "env")?.ok_or(DescribeError::MissingField(kind.kind.into(), "env"))?;
                let ns = project_namespace(&tenant, &project, &env);
                l.insert(labels::PROJECT.into(), project);
                l.insert(labels::ENV.into(), env);
                ns
            }
            Scope::Tenant => {
                // 租户级对象也可以注明项目和环境（如某项目专用的凭证），只作标签，不改变命名空间
                if let Some(p) = str_field(md, kind.kind, "project")? {
                    obj_labels.insert(labels::PROJECT.into(), p);
                }
                if let Some(e) = str_field(md, kind.kind, "env")? {
                    obj_labels.insert(labels::ENV.into(), e);
                }
                tenant_namespace(&tenant)
            }
        };
        obj_labels.extend(l.clone());
        (ns, l)
    };
    if let Some(Value::Object(user)) = md.get("labels") {
        for (k, v) in user {
            if let Some(s) = v.as_str() {
                obj_labels.entry(k.clone()).or_insert_with(|| s.to_string());
            }
        }
    }
    let mut meta = json!({ "name": name, "namespace": namespace, "labels": obj_labels });
    if let Some(Value::Array(aliases)) = md.get("aliases") {
        let joined: Vec<&str> = aliases.iter().filter_map(Value::as_str).collect();
        meta["annotations"] = json!({ labels::ALIASES: joined.join(",") });
    }
    let spec = obj.get("spec").cloned().unwrap_or(Value::Null);
    let extra = crate::schema::undeclared_fields(kind.kind, &spec);
    if !extra.is_empty() {
        return Err(DescribeError::UndeclaredFields(format!("{} {name}", kind.kind), extra.join("、")));
    }
    let object = json!({
        "apiVersion": API_VERSION,
        "kind": kind.kind,
        "metadata": meta,
        "spec": obj.get("spec").cloned().unwrap_or(Value::Null),
    });
    Ok(Target { kind, name, namespace, namespace_labels: ns_labels, object })
}

/// 由集群里的对象还原出契约描述（用于计划的快照与回滚）。只保留用户可写的部分
pub fn to_description(obj: &Value) -> Value {
    let md = &obj["metadata"];
    let l = md["labels"].as_object().cloned().unwrap_or_default();
    let mut meta = serde_json::Map::new();
    meta.insert("name".into(), md["name"].clone());
    match l.get(labels::TENANT) {
        Some(t) => {
            meta.insert("tenant".into(), t.clone());
            for (k, field) in [(labels::PROJECT, "project"), (labels::ENV, "env")] {
                if let Some(v) = l.get(k) {
                    meta.insert(field.into(), v.clone());
                }
            }
        }
        None => {
            meta.insert("scope".into(), "platform".into());
        }
    }
    let user: serde_json::Map<String, Value> = l.into_iter().filter(|(k, _)| !k.starts_with("fuheng.dev/")).collect();
    if !user.is_empty() {
        meta.insert("labels".into(), Value::Object(user));
    }
    if let Some(a) = md["annotations"][labels::ALIASES].as_str().filter(|a| !a.is_empty()) {
        meta.insert("aliases".into(), json!(a.split(',').collect::<Vec<_>>()));
    }
    json!({ "apiVersion": API_VERSION, "kind": obj["kind"], "metadata": meta, "spec": obj["spec"] })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(y: &str) -> Value {
        serde_yaml::from_str(y).unwrap()
    }

    #[test]
    fn project_object() {
        let t = to_target(&doc(
            "apiVersion: fuheng.dev/v0\nkind: App\nmetadata: { name: payment, tenant: tenant-jeepay, project: jeepay, env: prod, labels: { team: pay }, aliases: [pay-gw, gw] }\nspec: { source: { type: image, image: x } }\n",
        ))
        .unwrap();
        assert_eq!(t.namespace, "f-tenant-jeepay-jeepay-prod");
        assert_eq!(t.object["metadata"]["labels"]["fuheng.dev/env"], "prod");
        assert_eq!(t.object["metadata"]["labels"]["team"], "pay");
        assert_eq!(t.object["metadata"]["annotations"]["fuheng.dev/aliases"], "pay-gw,gw");
        assert_eq!(t.namespace_labels.len(), 3);
        assert!(t.object["metadata"].get("tenant").is_none(), "契约专有的 metadata 字段不得写进 K8s");
    }

    #[test]
    fn user_labels_cannot_override_ownership() {
        let t = to_target(&doc(
            "apiVersion: fuheng.dev/v0\nkind: App\nmetadata: { name: a, tenant: acme, project: p, env: dev, labels: { fuheng.dev/tenant: other } }\nspec: {}\n",
        ))
        .unwrap();
        assert_eq!(t.object["metadata"]["labels"]["fuheng.dev/tenant"], "acme");
    }

    #[test]
    fn tenant_and_platform_scope() {
        let t = to_target(&doc("apiVersion: fuheng.dev/v0\nkind: Credential\nmetadata: { name: db, tenant: acme }\nspec: {}\n")).unwrap();
        assert_eq!(t.namespace, "f-acme");
        let t = to_target(&doc("apiVersion: fuheng.dev/v0\nkind: Agent\nmetadata: { name: ops, scope: platform }\nspec: {}\n")).unwrap();
        assert_eq!(t.namespace, "fuheng-system");
        assert!(t.namespace_labels.is_empty());
    }

    #[test]
    fn description_roundtrip() {
        let d = doc("apiVersion: fuheng.dev/v0
kind: App
metadata: { name: web, tenant: acme, project: shop, env: dev, labels: { team: a }, aliases: [x, y] }
spec: { source: { type: image, image: n } }
");
        let t = to_target(&d).unwrap();
        assert_eq!(to_description(&t.object), d);
        let p = doc("apiVersion: fuheng.dev/v0
kind: Agent
metadata: { name: ops, scope: platform }
spec: {}
");
        assert_eq!(to_description(&to_target(&p).unwrap().object), p);
    }

    #[test]
    fn errors() {
        let e = |y: &str| to_target(&doc(y)).unwrap_err();
        assert!(matches!(e("apiVersion: v1\nkind: App\n"), DescribeError::ApiVersion(_)));
        assert_eq!(
            e("apiVersion: fuheng.dev/v0\nkind: Secret\nmetadata: { name: x, tenant: a }\n").to_string(),
            "未知的对象种类 Secret（契约 v0.2 起改名为 Credential）"
        );
        assert_eq!(
            e("apiVersion: fuheng.dev/v0\nkind: App\nmetadata: { name: x, tenant: a, project: p }\n"),
            DescribeError::MissingField("App".into(), "env")
        );
        assert!(matches!(
            e("apiVersion: fuheng.dev/v0\nkind: App\nmetadata: { name: x, namespace: y }\n"),
            DescribeError::UnknownMetadata(..)
        ));
        assert!(matches!(
            e("apiVersion: fuheng.dev/v0\nkind: App\nmetadata: { name: x }\nstatus: {}\n"),
            DescribeError::UnknownTopLevel(..)
        ));
    }
}
