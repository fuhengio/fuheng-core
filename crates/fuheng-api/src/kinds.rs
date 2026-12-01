// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 对象注册表，与契约 registry/kinds.yaml 一致（由测试保证）。

/// 对象归属的层级
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// 归属到租户下的具体项目和环境：命名空间 f-<租户>-<项目>-<环境>
    Project,
    /// 归属到租户：命名空间 f-<租户>
    Tenant,
}

#[derive(Clone, Copy, Debug)]
pub struct KindInfo {
    pub kind: &'static str,
    pub plural: &'static str,
    pub singular: &'static str,
    pub short: &'static str,
    pub scope: Scope,
}

pub const KINDS: &[KindInfo] = &[
    KindInfo { kind: "App", plural: "apps", singular: "app", short: "fa", scope: Scope::Project },
    KindInfo { kind: "Data", plural: "data", singular: "data", short: "fd", scope: Scope::Project },
    KindInfo { kind: "Job", plural: "jobs", singular: "job", short: "fj", scope: Scope::Project },
    KindInfo { kind: "Route", plural: "routes", singular: "route", short: "fr", scope: Scope::Project },
    KindInfo { kind: "Model", plural: "models", singular: "model", short: "fm", scope: Scope::Tenant },
    KindInfo { kind: "Policy", plural: "policies", singular: "policy", short: "fp", scope: Scope::Tenant },
    KindInfo { kind: "Agent", plural: "agents", singular: "agent", short: "fg", scope: Scope::Tenant },
    KindInfo { kind: "Credential", plural: "credentials", singular: "credential", short: "fc", scope: Scope::Tenant },
];

/// 按种类名、复数、单数或简称查找，不区分大小写
pub fn lookup(name: &str) -> Option<&'static KindInfo> {
    let n = name.to_ascii_lowercase();
    KINDS.iter().find(|k| k.kind.to_ascii_lowercase() == n || k.plural == n || k.singular == n || k.short == n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(serde::Deserialize)]
    struct Registry {
        kinds: BTreeMap<String, Entry>,
    }
    #[derive(serde::Deserialize)]
    struct Entry {
        plural: String,
        singular: String,
        #[serde(rename = "shortNames")]
        short_names: Vec<String>,
        scope: String,
    }

    #[test]
    fn matches_contract_registry() {
        let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../contract/registry/kinds.yaml"))
            .expect("读取 contract/registry/kinds.yaml");
        let reg: Registry = serde_yaml::from_str(&text).unwrap();
        assert_eq!(reg.kinds.len(), KINDS.len(), "对象种类数量与契约不一致");
        for k in KINDS {
            let e = reg.kinds.get(k.kind).unwrap_or_else(|| panic!("契约里没有 {}", k.kind));
            assert_eq!(e.plural, k.plural, "{} 的复数名", k.kind);
            assert_eq!(e.singular, k.singular, "{} 的单数名", k.kind);
            assert_eq!(e.short_names, vec![k.short.to_string()], "{} 的简称", k.kind);
            let scope = match k.scope {
                Scope::Project => "project",
                Scope::Tenant => "tenant",
            };
            assert_eq!(e.scope, scope, "{} 的作用域", k.kind);
        }
    }

    #[test]
    fn lookup_accepts_all_names() {
        for n in ["App", "app", "apps", "fa", "CREDENTIAL", "fc", "policies"] {
            assert!(lookup(n).is_some(), "{n}");
        }
        assert!(lookup("secret").is_none());
    }
}
