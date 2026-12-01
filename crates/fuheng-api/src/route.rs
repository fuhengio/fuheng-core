// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! Route：对外入口。字段见契约 schemas/route.schema.yaml 与 status.schema.yaml 的 route。

use kube::CustomResource;
use serde::{Deserialize, Serialize};

use crate::{app::CredentialRef, status::Phase};

#[derive(CustomResource, Deserialize, Serialize, Clone, Debug, PartialEq)]
#[kube(group = "fuheng.dev", version = "v0", kind = "Route", plural = "routes", namespaced, status = "RouteStatus", schema = "disabled")]
pub struct RouteSpec {
    #[serde(rename = "type")]
    pub kind: String,
    pub target: Target,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http: Option<Http>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canary: Option<serde_json::Value>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
pub struct Target {
    pub app: String,
    pub port: String,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Http {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls: Option<Tls>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limit: Option<RateLimit>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
pub struct Tls {
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub certificate: Option<CredentialRef>,
}

#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RateLimit {
    pub requests_per_second: u32,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
pub struct Backend {
    pub service: String,
    pub port: i64,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct TlsStatus {
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_after: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct RouteStatus {
    pub phase: Phase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<Backend>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls: Option<TlsStatus>,
}

impl RouteSpec {
    /// TLS 方式：没写时默认 auto
    pub fn tls_mode(&self) -> &str {
        self.http.as_ref().and_then(|h| h.tls.as_ref()).map(|t| t.mode.as_str()).unwrap_or("auto")
    }
}

/// 平台分配的子域名，规则见契约 registry/kinds.yaml 的 mapping.route_host
pub fn default_host(name: &str, project: &str, env: &str, tenant: &str, base_domain: &str) -> String {
    format!("{name}-{project}-{env}.{tenant}.{base_domain}")
}

/// 域名是否合法：每段 1～63 个字符，整体不超过 253
pub fn host_valid(host: &str) -> bool {
    host.len() <= 253
        && host.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_host_matches_contract() {
        let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../contract/registry/kinds.yaml")).unwrap();
        assert!(text.contains("route_host: \"{name}-{project}-{env}.{tenant}.{base_domain}\""));
        assert_eq!(default_host("web", "shop", "dev", "acme", "fuheng.local"), "web-shop-dev.acme.fuheng.local");
    }

    #[test]
    fn host_rules() {
        assert!(host_valid("web-shop-dev.acme.fuheng.local"));
        assert!(!host_valid(&format!("{}.acme.local", "a".repeat(64))));
        assert!(!host_valid("bad_host.local"));
        assert!(!host_valid("-x.local"));
    }

    #[test]
    fn tls_defaults_to_auto() {
        let r: RouteSpec = serde_yaml::from_str("type: http\ntarget: { app: web, port: http }\n").unwrap();
        assert_eq!(r.tls_mode(), "auto");
    }
}
