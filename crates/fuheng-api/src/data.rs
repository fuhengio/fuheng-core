// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! Data 与 Credential。字段见契约 schemas/data.schema.yaml、credential.schema.yaml、status.schema.yaml。

use kube::CustomResource;
use serde::{Deserialize, Serialize};

use crate::app::{CredentialRef, Range, Resources};
use crate::status::Phase;

#[derive(CustomResource, Deserialize, Serialize, Clone, Debug, PartialEq)]
#[kube(group = "fuheng.dev", version = "v0", kind = "Data", plural = "data", namespaced, status = "DataStatus", schema = "disabled")]
pub struct DataSpec {
    pub model: String,
    pub protocol: String,
    pub data_class: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine: Option<Engine>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replicas: Option<Range>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resources: Option<Resources>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential: Option<CredentialRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub init: Vec<serde_json::Value>,
    /// 从备份恢复（契约 K11）：与上一版不同即恢复一次
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore: Option<RestoreSpec>,
    /// 其余字段（targets、scale、profile）原样交给提供者
    #[serde(flatten)]
    pub rest: serde_json::Map<String, serde_json::Value>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
pub struct RestoreSpec {
    /// 备份编号（以 b- 开头），取自同一租户某个 Data 状态里的 backups
    pub backup: String,
}

/// 一个备份（契约 status.schema 的 data.backups）
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct BackupRecord {
    pub id: String,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    /// unknown、passed、failed
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verified: Option<String>,
}

/// 最近一次按 restore.backup 完成的恢复
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
pub struct Restored {
    pub backup: String,
    pub at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
pub struct Engine {
    pub name: String,
    pub version: String,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
pub struct Endpoint {
    pub host: String,
    pub port: i64,
    pub database: String,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
pub struct OperationRef {
    pub id: String,
    pub method: String,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct DataStatus {
    pub phase: Phase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<Endpoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation: Option<OperationRef>,
    /// 备份，最近的在前，最多 20 条
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub backups: Vec<BackupRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restored: Option<Restored>,
}

#[derive(CustomResource, Deserialize, Serialize, Clone, Debug, PartialEq)]
#[kube(
    group = "fuheng.dev",
    version = "v0",
    kind = "Credential",
    plural = "credentials",
    namespaced,
    status = "CredentialStatus",
    schema = "disabled"
)]
pub struct CredentialSpec {
    #[serde(rename = "type")]
    pub kind: String,
    pub version: i64,
    #[serde(default)]
    pub keys: Vec<String>,
    #[serde(default)]
    pub generate: bool,
}

impl CredentialSpec {
    /// 凭证应含的键：写了 keys 用 keys，否则按类型取默认
    pub fn effective_keys(&self) -> Vec<String> {
        if !self.keys.is_empty() {
            return self.keys.clone();
        }
        match self.kind.as_str() {
            "password" => vec!["username".into(), "password".into()],
            "token" => vec!["token".into()],
            "certificate" => vec!["tls.crt".into(), "tls.key".into()],
            _ => vec!["value".into()],
        }
    }
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct CredentialStatus {
    pub phase: Phase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_keeps_unmodelled_fields_for_provider() {
        let spec: DataSpec = serde_yaml::from_str(
            "model: relational\nprotocol: postgres\ndata_class: internal\ntargets: { size: 10Gi }\nscale: auto\ncredential: { credential: db }\n",
        )
        .unwrap();
        assert_eq!(spec.rest["targets"]["size"], "10Gi");
        assert_eq!(spec.credential.as_ref().unwrap().credential, "db");
        // 交给提供者的 JSON 里不得出现值为 null 的字段：提供者会把"有这个字段"当成用户写了它
        let v = serde_json::to_value(&spec).unwrap();
        assert!(v.get("engine").is_none() && v.get("instance").is_none() && v.get("init").is_none(), "{v}");
    }

    #[test]
    fn credential_default_keys() {
        let c = |kind: &str, keys: &[&str]| CredentialSpec {
            kind: kind.into(),
            version: 1,
            keys: keys.iter().map(|s| s.to_string()).collect(),
            generate: true,
        };
        assert_eq!(c("password", &[]).effective_keys(), vec!["username", "password"]);
        assert_eq!(c("generic", &["a", "b"]).effective_keys(), vec!["a", "b"]);
    }
}
