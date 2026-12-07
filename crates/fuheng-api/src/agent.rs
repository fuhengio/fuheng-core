// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! Agent 身份：租户命名空间里由 fuheng agent create 建立的服务账号。
//!
//! Agent 角色只授予这些账号本身，不授予租户命名空间里的全部服务账号（M1 评审 G-01）：
//! 否则 default 账号和以后放进租户命名空间的工作负载的账号都会自动成为 Agent。
//! 判定条件是名字以 agent- 开头，并带有与名字一致的 fuheng.dev/agent 标签。

use k8s_openapi::api::{core::v1::ServiceAccount, rbac::v1::Subject};
use kube::{
    Client, ResourceExt,
    api::{Api, ListParams},
};

use crate::naming::tenant_namespace;

/// Agent 服务账号上的标签，值是 Agent 的名字
pub const AGENT_LABEL: &str = "fuheng.dev/agent";
const PREFIX: &str = "agent-";

/// Agent 的服务账号名
pub fn account(name: &str) -> String {
    format!("{PREFIX}{name}")
}

/// 是否是 fuheng agent create 建立的 Agent 账号
pub fn is_agent(sa: &ServiceAccount) -> bool {
    sa.labels().get(AGENT_LABEL).is_some_and(|n| account(n) == sa.name_any())
}

/// 角色绑定的主体：逐个列出 Agent 账号，按名字排序
pub fn subjects_of(ns: &str, sas: &[ServiceAccount]) -> Vec<Subject> {
    let mut names: Vec<String> = sas.iter().filter(|s| is_agent(s)).map(ResourceExt::name_any).collect();
    names.sort();
    names
        .into_iter()
        .map(|name| Subject { kind: "ServiceAccount".into(), name, namespace: Some(ns.into()), ..Default::default() })
        .collect()
}

/// 租户现有的全部 Agent 账号，作为角色绑定的主体
pub async fn subjects(client: &Client, tenant: &str) -> kube::Result<Vec<Subject>> {
    let ns = tenant_namespace(tenant);
    let sas = Api::<ServiceAccount>::namespaced(client.clone(), &ns).list(&ListParams::default().labels(AGENT_LABEL)).await?.items;
    Ok(subjects_of(&ns, &sas))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use kube::api::ObjectMeta;

    use super::*;

    fn sa(name: &str, label: Option<&str>) -> ServiceAccount {
        ServiceAccount {
            metadata: ObjectMeta {
                name: Some(name.into()),
                labels: label.map(|l| BTreeMap::from([(AGENT_LABEL.to_string(), l.to_string())])),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn only_agent_accounts_become_subjects() {
        let sas = [
            sa("default", None),
            sa("agent-b", Some("b")),
            sa("worker", Some("worker")), // 标签与名字不一致
            sa("agent-x", None),          // 没有标签
            sa("agent-a", Some("a")),
        ];
        let s = subjects_of("f-acme", &sas);
        let names: Vec<&str> = s.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, ["agent-a", "agent-b"]);
        assert!(s.iter().all(|x| x.kind == "ServiceAccount" && x.namespace.as_deref() == Some("f-acme")));
        assert!(subjects_of("f-acme", &[sa("default", None)]).is_empty());
    }
}
