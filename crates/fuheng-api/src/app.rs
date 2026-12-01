// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! App：长期运行的服务。字段见契约 schemas/app.schema.yaml。

use kube::CustomResource;
use serde::{Deserialize, Serialize};

/// CRD 由契约生成（contract/crds），这里关闭 schema 生成，只用于读写。
#[derive(CustomResource, Deserialize, Serialize, Clone, Debug, PartialEq)]
#[kube(group = "fuheng.dev", version = "v0", kind = "App", plural = "apps", namespaced, status = "AppStatus", schema = "disabled")]
#[serde(rename_all = "camelCase")]
pub struct AppSpec {
    pub source: Source,
    #[serde(default)]
    pub ports: Vec<Port>,
    pub health: Option<Health>,
    pub replicas: Option<Range>,
    #[serde(default)]
    pub scale_to_zero: bool,
    pub resources: Option<Resources>,
    #[serde(default)]
    pub env: Vec<EnvVar>,
    #[serde(default)]
    pub depends_on: Vec<ObjectRef>,
    #[serde(default)]
    pub init: Vec<serde_json::Value>,
    #[serde(default)]
    pub egress: Vec<serde_json::Value>,
    pub graceful_shutdown: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Source {
    #[serde(rename = "type")]
    pub kind: SourceType,
    pub image: Option<String>,
    pub repo: Option<String>,
    pub artifact: Option<String>,
    pub runtime: Option<String>,
    pub pull_secret: Option<CredentialRef>,
    #[serde(default)]
    pub command: Vec<String>,
}

#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SourceType {
    Repo,
    Image,
    Artifact,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
pub struct Port {
    pub name: String,
    pub port: i32,
    #[serde(default)]
    pub protocol: PortProtocol,
}

#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum PortProtocol {
    #[default]
    Http,
    Tcp,
    Udp,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Health {
    pub path: Option<String>,
    pub port: Option<String>,
    #[serde(default)]
    pub tcp: bool,
    pub startup_timeout: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub min: i32,
    pub max: i32,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
pub struct Resources {
    pub cpu: Option<String>,
    pub memory: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EnvVar {
    pub name: String,
    pub value: Option<String>,
    pub credential_ref: Option<CredentialRef>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
pub struct CredentialRef {
    pub credential: String,
    pub key: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
pub struct ObjectRef {
    pub kind: String,
    pub name: String,
    pub project: Option<String>,
}

/// App 的运行阶段。契约尚未定义对象状态，这是内核迭代 1 的约定
#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum AppPhase {
    /// 已接收，尚未处理
    #[default]
    Pending,
    /// 正在创建或滚动更新
    Progressing,
    /// 期望的副本全部就绪
    Running,
    /// 部署失败（如超过进度期限、镜像拉取失败、反复崩溃）
    Failed,
    /// 描述合法，但用到了内核当前版本尚不支持的能力
    Unsupported,
}

impl AppPhase {
    /// 不会再自行变化、需要人处理的阶段
    pub fn is_terminal(self) -> bool {
        matches!(self, AppPhase::Failed | AppPhase::Unsupported)
    }
}

impl std::fmt::Display for AppPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct AppStatus {
    pub phase: AppPhase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default)]
    pub ready_replicas: i32,
    #[serde(default)]
    pub desired_replicas: i32,
    /// 集群内访问地址，如 web.f-acme-demo-prod.svc:80
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub endpoints: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_contract_example() {
        let text = r#"
source: { type: repo, repo: "git://repo.internal/jeepay/jeepay.git", ref: main, stack: java-spring-boot }
ports:
  - { name: http, port: 9216 }
health: { path: /actuator/health, startupTimeout: 120s }
replicas: { min: 1, max: 3 }
resources: { cpu: "1", memory: 1Gi }
env:
  - { name: SPRING_PROFILES_ACTIVE, value: prod }
  - { name: DB_PASSWORD, credentialRef: { credential: jeepay-db, key: password } }
dependsOn:
  - { kind: Data, name: jeepay-mysql }
egress:
  - { host: api.mch.weixin.qq.com, ports: [443] }
gracefulShutdown: 30s
"#;
        let spec: AppSpec = serde_yaml::from_str(text).unwrap();
        assert_eq!(spec.source.kind, SourceType::Repo);
        assert_eq!(spec.ports[0].protocol, PortProtocol::Http);
        assert_eq!(spec.env[1].credential_ref.as_ref().unwrap().credential, "jeepay-db");
        assert_eq!(spec.replicas, Some(Range { min: 1, max: 3 }));
    }

    #[test]
    fn status_roundtrip() {
        let st = AppStatus { phase: AppPhase::Running, ready_replicas: 2, desired_replicas: 2, ..Default::default() };
        let v = serde_json::to_value(&st).unwrap();
        assert_eq!(v["phase"], "Running");
        assert!(v.get("message").is_none());
        assert_eq!(serde_json::from_value::<AppStatus>(v).unwrap(), st);
    }
}
