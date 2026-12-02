// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 密钥库与依赖注入的命名约定。
//!
//! MVP 的密钥库是带标签的 K8s Secret：用户声明的 Credential 放在租户命名空间，
//! 平台为 Data 自动生成的账号放在 Data 所在的命名空间。提供者只通过 SecretMount 的引用
//! （"<命名空间>/<名称>"）取值（契约 lifecycle/semantics.md L8）。

use crate::naming::tenant_namespace;

/// 密钥库里的 Secret 都带这个标签
pub const KEYSTORE_LABEL: &str = "fuheng.dev/keystore";
/// 记录已写入的凭证版本
pub const VERSION_ANNOTATION: &str = "fuheng.dev/credential-version";

/// 用户声明的 Credential 在密钥库里的位置：(命名空间, Secret 名称)
pub fn credential_secret(tenant: &str, credential: &str) -> (String, String) {
    (tenant_namespace(tenant), format!("fuheng-cred-{credential}"))
}

/// 平台为 Data 自动生成的账号的 Secret 名称（与 Data 同命名空间）
pub fn data_secret(data: &str) -> String {
    format!("fuheng-data-{data}")
}

/// SecretMount 的引用写法
pub fn secret_ref(namespace: &str, name: &str) -> String {
    format!("{namespace}/{name}")
}

pub fn parse_secret_ref(r: &str) -> Option<(&str, &str)> {
    r.split_once('/').filter(|(ns, n)| !ns.is_empty() && !n.is_empty())
}

/// 依赖注入的环境变量前缀，规则见契约 registry/kinds.yaml 的 mapping.dependency_env
pub fn env_prefix(data_name: &str) -> String {
    format!("FUHENG_{}_", data_name.to_ascii_uppercase().replace('-', "_"))
}

/// postgres 协议注入的键
pub const POSTGRES_KEYS: [&str; 6] = ["HOST", "PORT", "DATABASE", "USERNAME", "PASSWORD", "URL"];
/// redis 协议注入的键（缓存没有"库"）
pub const REDIS_KEYS: [&str; 5] = ["HOST", "PORT", "USERNAME", "PASSWORD", "URL"];

/// 生成连接串。口令按 URL 编码
pub fn postgres_url(user: &str, password: &str, host: &str, port: i64, database: &str) -> String {
    format!("postgresql://{}:{}@{host}:{port}/{database}", url_encode(user), url_encode(password))
}

pub fn redis_url(user: &str, password: &str, host: &str, port: i64) -> String {
    format!("redis://{}:{}@{host}:{port}/0", url_encode(user), url_encode(password))
}

/// 连接信息
pub struct Endpoint<'a> {
    pub host: &'a str,
    pub port: i64,
    pub database: &'a str,
    pub username: &'a str,
    pub password: &'a str,
}

/// 按协议给出要注入的键和值（不含前缀，按契约 kinds.yaml 的 dependency_env）；不支持的协议返回 None
pub fn dependency_env(protocol: &str, e: &Endpoint) -> Option<Vec<(&'static str, String)>> {
    let vals: Vec<String> = match protocol {
        "postgres" => vec![
            e.host.into(),
            e.port.to_string(),
            e.database.into(),
            e.username.into(),
            e.password.into(),
            postgres_url(e.username, e.password, e.host, e.port, e.database),
        ],
        "redis" => {
            vec![e.host.into(), e.port.to_string(), e.username.into(), e.password.into(), redis_url(e.username, e.password, e.host, e.port)]
        }
        _ => return None,
    };
    let keys: &[&'static str] = if protocol == "postgres" { &POSTGRES_KEYS } else { &REDIS_KEYS };
    Some(keys.iter().copied().zip(vals).collect())
}

fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(credential_secret("acme", "db"), ("f-acme".into(), "fuheng-cred-db".into()));
        assert_eq!(env_prefix("orders-db"), "FUHENG_ORDERS_DB_");
        assert_eq!(parse_secret_ref("f-acme/fuheng-cred-db"), Some(("f-acme", "fuheng-cred-db")));
        assert_eq!(parse_secret_ref("nope"), None);
        assert_eq!(postgres_url("u", "p@ss/w", "h", 5432, "d"), "postgresql://u:p%40ss%2Fw@h:5432/d");
    }

    #[test]
    fn matches_contract_dependency_env() {
        let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../contract/registry/kinds.yaml")).unwrap();
        let v: serde_yaml::Value = serde_yaml::from_str(&text).unwrap();
        let dep = &v["mapping"]["dependency_env"];
        assert_eq!(dep["prefix"].as_str(), Some("FUHENG_{NAME}_"));
        let keys: Vec<&str> = dep["by_protocol"]["postgres"]["keys"].as_sequence().unwrap().iter().filter_map(|k| k.as_str()).collect();
        assert_eq!(keys, POSTGRES_KEYS);
        assert_eq!(dep["by_protocol"]["postgres"]["url"].as_str(), Some("postgresql://{USERNAME}:{PASSWORD}@{HOST}:{PORT}/{DATABASE}"));
        let keys: Vec<&str> = dep["by_protocol"]["redis"]["keys"].as_sequence().unwrap().iter().filter_map(|k| k.as_str()).collect();
        assert_eq!(keys, REDIS_KEYS);
        assert_eq!(dep["by_protocol"]["redis"]["url"].as_str(), Some("redis://{USERNAME}:{PASSWORD}@{HOST}:{PORT}/0"));
    }

    #[test]
    fn env_by_protocol() {
        let e = Endpoint { host: "h", port: 6379, database: "", username: "u", password: "p w" };
        let r = dependency_env("redis", &e).unwrap();
        assert_eq!(r.len(), 5);
        assert_eq!(r[4], ("URL", "redis://u:p%20w@h:6379/0".to_string()));
        assert_eq!(dependency_env("postgres", &e).unwrap().len(), 6);
        assert!(dependency_env("mysql", &e).is_none());
    }
}
