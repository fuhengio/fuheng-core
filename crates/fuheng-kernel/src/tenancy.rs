// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 租户隔离：给每个带租户标签的命名空间配好网络、默认资源和配额（架构文档 7.2）。
//!
//! - 网络：入站默认拒绝。项目命名空间只放行本命名空间、平台命名空间（入口网关、能力提供者）；
//!   租户命名空间（放共用数据集群）放行本租户的全部命名空间。跨项目、跨租户的访问由
//!   network 类型的 Policy 声明，跨租户的要双方各自声明同一条规则才生效。
//! - 默认资源：LimitRange 给没写资源的容器补上请求、内存上限和 CPU 上限（1 核），与计划时的配额估算同一口径。
//! - 配额：quota 类型 Policy 的上限落成每个命名空间的 ResourceQuota，作为计划之外的兜底。
//!   租户合计由计划阶段核对（见 quota.rs）。
//! - 日志：项目环境里的数据都允许返回给外部 AI 时，才授予租户的 Agent 读日志的权限（契约 KN-03 与路由矩阵）。

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use fuheng_api::{
    KERNEL_MANAGER,
    data::Data,
    labels,
    naming::tenant_namespace,
    plan::{AGENT_LOGS_ROLE, EXTERNAL_HARNESS_CLASSES},
};
use k8s_openapi::{
    api::{
        core::v1::{LimitRange, LimitRangeItem, LimitRangeSpec, Namespace, ResourceQuota, ResourceQuotaSpec},
        networking::v1::{NetworkPolicy, NetworkPolicyIngressRule, NetworkPolicyPeer, NetworkPolicyPort, NetworkPolicySpec},
        rbac::v1::{RoleBinding, RoleRef},
    },
    apimachinery::pkg::{
        api::resource::Quantity,
        apis::meta::v1::{LabelSelector, ObjectMeta},
        util::intstr::IntOrString,
    },
};
use kube::{
    Client, ResourceExt,
    api::{Api, DeleteParams, ListParams, Patch, PatchParams},
    runtime::controller::Action,
};
use serde_json::Value;
use tracing::info;

use crate::{
    common::{Ctx, Error, short_hash},
    plan::kind_of,
    quota,
};

/// 平台组件所在的命名空间（入口网关、能力提供者）
pub const PLATFORM_NAMESPACE: &str = "fuheng-system";
const BASE_POLICY: &str = "fuheng-isolation";
const ALLOW_PREFIX: &str = "fuheng-allow-";
const LIMIT_RANGE: &str = "fuheng-defaults";
const QUOTA: &str = "fuheng-quota";
const NS_NAME_LABEL: &str = "kubernetes.io/metadata.name";

/// network 策略里的一端
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Peer {
    pub tenant: String,
    pub project: Option<String>,
    /// 指向某个 App 时，只放行或只开放这个 App 的 Pod
    pub app: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Allow {
    pub from: Peer,
    pub to: Peer,
    pub ports: Vec<i32>,
}

fn peer(v: &Value) -> Option<Peer> {
    let tenant = v["tenant"].as_str()?.to_string();
    let obj = &v["object"];
    let project = v["project"].as_str().or_else(|| obj["project"].as_str()).map(String::from);
    let app = (obj["kind"] == "App").then(|| obj["name"].as_str().map(String::from)).flatten();
    Some(Peer { tenant, project, app })
}

/// 一条 network 策略 spec 里的放行规则
pub fn allows_of(spec: &Value) -> Vec<Allow> {
    if spec["type"] != "network" {
        return Vec::new();
    }
    spec["allow"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let mut ports: Vec<i32> = r["ports"].as_array().into_iter().flatten().filter_map(|p| p.as_i64()).map(|p| p as i32).collect();
            ports.sort();
            Some(Allow { from: peer(&r["from"])?, to: peer(&r["to"])?, ports })
        })
        .collect()
}

/// 在租户 tenant 的策略里写出的规则，哪些是它有权声明的：至少一端是自己
pub fn own_rule(tenant: &str, a: &Allow) -> bool {
    a.from.tenant == tenant || a.to.tenant == tenant
}

/// 生效的规则：本租户内的规则本租户声明即可；跨租户的要两边都声明了同一条
pub fn effective(declared: &BTreeMap<String, Vec<Allow>>) -> Vec<Allow> {
    let mut out = Vec::new();
    for (tenant, rules) in declared {
        for a in rules.iter().filter(|a| own_rule(tenant, a)) {
            if a.from.tenant == a.to.tenant {
                if a.to.tenant == *tenant {
                    out.push(a.clone());
                }
                continue;
            }
            // 跨租户：由目标租户这一侧负责生成，且来源租户也声明了同一条
            if a.to.tenant != *tenant {
                continue;
            }
            if declared.get(&a.from.tenant).is_some_and(|r| r.contains(a)) {
                out.push(a.clone());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// 同一租户内的规则是否放行了项目 from_project（里的对象 from_app）到项目 to_project 的访问（契约 KN-20）。
/// to 限定到某个 App 的规则只开放那个 App，不算放行整个项目里的数据
pub fn grants_project(rules: &[Allow], tenant: &str, from_project: &str, from_app: Option<&str>, to_project: &str) -> bool {
    rules.iter().any(|a| {
        a.from.tenant == tenant
            && a.to.tenant == tenant
            && a.from.project.as_deref().is_none_or(|p| p == from_project)
            && a.from.app.as_deref().is_none_or(|n| Some(n) == from_app)
            && a.to.project.as_deref().is_none_or(|p| p == to_project)
            && a.to.app.is_none()
    })
}

/// 本租户已生效的、两端都在本租户内的放行规则
pub async fn tenant_rules(client: &Client, tenant: &str) -> Result<Vec<Allow>, Error> {
    let (declared, _) = policies(client, tenant).await?;
    Ok(effective(&declared).into_iter().filter(|a| a.from.tenant == tenant && a.to.tenant == tenant).collect())
}

/// 规则 a 是否落在命名空间（tenant, project）上
fn targets(a: &Allow, tenant: &str, project: Option<&str>) -> bool {
    a.to.tenant == tenant && project.is_some() && (a.to.project.is_none() || a.to.project.as_deref() == project)
}

fn sel(pairs: &[(&str, &str)]) -> LabelSelector {
    LabelSelector { match_labels: Some(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()), ..Default::default() }
}

fn meta(name: &str, ns: &str) -> ObjectMeta {
    ObjectMeta {
        name: Some(name.into()),
        namespace: Some(ns.into()),
        labels: Some(BTreeMap::from([(labels::MANAGED_BY.into(), KERNEL_MANAGER.into())])),
        ..Default::default()
    }
}

/// 入站默认拒绝，只放行同命名空间与平台；租户命名空间另放行本租户
pub fn base_policy(ns: &str, tenant: &str, is_tenant_ns: bool) -> NetworkPolicy {
    let mut from = vec![
        NetworkPolicyPeer { pod_selector: Some(LabelSelector::default()), ..Default::default() },
        NetworkPolicyPeer { namespace_selector: Some(sel(&[(NS_NAME_LABEL, PLATFORM_NAMESPACE)])), ..Default::default() },
    ];
    if is_tenant_ns {
        from.push(NetworkPolicyPeer { namespace_selector: Some(sel(&[(labels::TENANT, tenant)])), ..Default::default() });
    }
    NetworkPolicy {
        metadata: meta(BASE_POLICY, ns),
        spec: Some(NetworkPolicySpec {
            pod_selector: Some(LabelSelector::default()),
            policy_types: Some(vec!["Ingress".into()]),
            ingress: Some(vec![NetworkPolicyIngressRule { from: Some(from), ports: None }]),
            ..Default::default()
        }),
    }
}

/// 一条放行规则落到目标命名空间里的 NetworkPolicy
pub fn allow_policy(ns: &str, a: &Allow) -> NetworkPolicy {
    let name = format!("{ALLOW_PREFIX}{}", short_hash(&format!("{a:?}"), 10));
    let mut ns_sel = vec![(labels::TENANT, a.from.tenant.as_str())];
    if let Some(p) = &a.from.project {
        ns_sel.push((labels::PROJECT, p.as_str()));
    }
    let pod_from = a.from.app.as_deref().map(|n| sel(&[(labels::APP, n)]));
    let pod_to = a.to.app.as_deref().map(|n| sel(&[(labels::APP, n)])).unwrap_or_default();
    let ports = (!a.ports.is_empty()).then(|| {
        a.ports
            .iter()
            .map(|p| NetworkPolicyPort { port: Some(IntOrString::Int(*p)), protocol: Some("TCP".into()), ..Default::default() })
            .collect()
    });
    NetworkPolicy {
        metadata: meta(&name, ns),
        spec: Some(NetworkPolicySpec {
            pod_selector: Some(pod_to),
            policy_types: Some(vec!["Ingress".into()]),
            ingress: Some(vec![NetworkPolicyIngressRule {
                from: Some(vec![NetworkPolicyPeer {
                    namespace_selector: Some(sel(&ns_sel)),
                    pod_selector: pod_from,
                    ..Default::default()
                }]),
                ports,
            }]),
            ..Default::default()
        }),
    }
}

pub fn limit_range(ns: &str) -> LimitRange {
    let q = |s: &str| Quantity(s.into());
    LimitRange {
        metadata: meta(LIMIT_RANGE, ns),
        spec: Some(LimitRangeSpec {
            limits: vec![LimitRangeItem {
                type_: "Container".into(),
                default_request: Some(BTreeMap::from([("cpu".into(), q(quota::DEFAULT_CPU)), ("memory".into(), q(quota::DEFAULT_MEMORY))])),
                default: Some(BTreeMap::from([
                    ("cpu".into(), Quantity(format!("{}m", quota::DEFAULT_CPU_LIMIT_M))),
                    ("memory".into(), q(quota::DEFAULT_MEMORY_LIMIT)),
                ])),
                ..Default::default()
            }],
        }),
    }
}

/// 租户上限落成命名空间的 ResourceQuota（单个命名空间不可能超过租户合计）
pub fn resource_quota(ns: &str, l: &quota::Limits) -> Option<ResourceQuota> {
    let mut hard = BTreeMap::new();
    if let Some(c) = l.cpu_m {
        hard.insert("requests.cpu".to_string(), Quantity(format!("{c}m")));
    }
    if let Some(m) = l.memory_mi {
        hard.insert("requests.memory".to_string(), Quantity(format!("{m}Mi")));
    }
    if let Some(s) = l.storage_mi {
        hard.insert("requests.storage".to_string(), Quantity(format!("{s}Mi")));
    }
    (!hard.is_empty()).then(|| ResourceQuota {
        metadata: meta(QUOTA, ns),
        spec: Some(ResourceQuotaSpec { hard: Some(hard), ..Default::default() }),
        status: None,
    })
}

/// 全部租户声明的 network 规则，以及本租户的 quota 上限
async fn policies(client: &Client, tenant: &str) -> Result<(BTreeMap<String, Vec<Allow>>, quota::Limits), Error> {
    let kind = kind_of("Policy").expect("Policy");
    let all: Api<kube::api::DynamicObject> = Api::all_with(client.clone(), &crate::plan::ar(kind));
    let mut declared: BTreeMap<String, Vec<Allow>> = BTreeMap::new();
    let mut quota_specs = Vec::new();
    for p in all.list(&ListParams::default()).await?.items {
        let Some(t) = p.labels().get(labels::TENANT).cloned() else { continue };
        let spec = p.data["spec"].clone();
        declared.entry(t.clone()).or_default().extend(allows_of(&spec));
        if t == tenant {
            quota_specs.push(spec);
        }
    }
    Ok((declared, quota::merge_limits(quota_specs.iter())))
}

pub async fn reconcile(ns: Arc<Namespace>, ctx: Arc<Ctx>) -> Result<Action, Error> {
    let client = &ctx.client;
    let name = ns.name_any();
    if ns.metadata.deletion_timestamp.is_some() {
        return Ok(Action::await_change());
    }
    let Some(tenant) = ns.labels().get(labels::TENANT).cloned() else { return Ok(Action::await_change()) };
    let project = ns.labels().get(labels::PROJECT).cloned();
    let is_tenant_ns = name == tenant_namespace(&tenant);
    let pp = PatchParams::apply(KERNEL_MANAGER).force();

    let (declared, limits) = policies(client, &tenant).await?;
    let nps: Api<NetworkPolicy> = Api::namespaced(client.clone(), &name);
    nps.patch(BASE_POLICY, &pp, &Patch::Apply(&base_policy(&name, &tenant, is_tenant_ns))).await?;
    let mut keep = Vec::new();
    for a in effective(&declared).iter().filter(|a| targets(a, &tenant, project.as_deref())) {
        let np = allow_policy(&name, a);
        let n = np.name_any();
        nps.patch(&n, &pp, &Patch::Apply(&np)).await?;
        keep.push(n);
    }
    let managed = ListParams::default().labels(&format!("{}={KERNEL_MANAGER}", labels::MANAGED_BY));
    for np in nps.list(&managed).await?.items {
        let n = np.name_any();
        if n.starts_with(ALLOW_PREFIX) && !keep.contains(&n) {
            nps.delete(&n, &DeleteParams::default()).await?;
            info!(namespace = %name, policy = %n, "撤销放行规则");
        }
    }

    Api::<LimitRange>::namespaced(client.clone(), &name).patch(LIMIT_RANGE, &pp, &Patch::Apply(&limit_range(&name))).await?;
    let rqs: Api<ResourceQuota> = Api::namespaced(client.clone(), &name);
    match resource_quota(&name, &limits) {
        Some(rq) => {
            rqs.patch(QUOTA, &pp, &Patch::Apply(&rq)).await?;
        }
        None => {
            if rqs.get_opt(QUOTA).await?.is_some() {
                rqs.delete(QUOTA, &DeleteParams::default()).await?;
            }
        }
    }
    if project.is_some() {
        logs_access(client, &name, &tenant).await?;
        // 备份、验证的请求表（契约 K11）：预先建好，Agent 只需对这一个表有 get、patch
        let cm = serde_json::from_value::<k8s_openapi::api::core::v1::ConfigMap>(serde_json::json!({
            "apiVersion": "v1", "kind": "ConfigMap",
            "metadata": { "name": crate::backup::REQUESTS, "namespace": name, "labels": { labels::MANAGED_BY: KERNEL_MANAGER, labels::TENANT: tenant } }
        }))
        .expect("请求表");
        Api::<k8s_openapi::api::core::v1::ConfigMap>::namespaced(client.clone(), &name)
            .patch(crate::backup::REQUESTS, &pp, &Patch::Apply(&cm))
            .await?;
    }
    // 规则变化由 Policy 的监听触发；定期再核对一次，防止被手工改动
    Ok(Action::requeue(Duration::from_secs(600)))
}

/// 这些分级的数据所在环境，日志能不能返回给外部 AI：全部属于允许的分级才行
pub fn logs_open<'a>(classes: impl IntoIterator<Item = &'a str>) -> bool {
    classes.into_iter().all(|c| EXTERNAL_HARNESS_CLASSES.contains(&c))
}

/// 按环境里的数据分级授予或收回 Agent 读日志的权限
async fn logs_access(client: &Client, ns: &str, tenant: &str) -> Result<(), Error> {
    let data = Api::<Data>::namespaced(client.clone(), ns).list(&ListParams::default()).await?.items;
    let rbs: Api<RoleBinding> = Api::namespaced(client.clone(), ns);
    if logs_open(data.iter().map(|d| d.spec.data_class.as_str())) {
        let rb = RoleBinding {
            metadata: ObjectMeta {
                name: Some(AGENT_LOGS_ROLE.into()),
                namespace: Some(ns.into()),
                labels: Some(BTreeMap::from([(labels::MANAGED_BY.into(), KERNEL_MANAGER.into())])),
                ..Default::default()
            },
            role_ref: RoleRef {
                api_group: Some("rbac.authorization.k8s.io".into()),
                kind: "ClusterRole".into(),
                name: AGENT_LOGS_ROLE.into(),
            },
            // 只授予 Agent 账号本身，不授予租户命名空间里的全部服务账号（G-01）
            subjects: Some(fuheng_api::agent::subjects(client, tenant).await?),
        };
        rbs.patch(AGENT_LOGS_ROLE, &PatchParams::apply(KERNEL_MANAGER).force(), &Patch::Apply(&rb)).await?;
    } else if rbs.get_opt(AGENT_LOGS_ROLE).await?.is_some() {
        rbs.delete(AGENT_LOGS_ROLE, &DeleteParams::default()).await?;
        info!(namespace = %ns, "环境里有不能返回给外部 AI 的数据，收回 Agent 读日志的权限");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn cross_project_access_needs_a_rule_within_the_tenant() {
        let p = |t: &str, pr: Option<&str>, app: Option<&str>| Peer {
            tenant: t.into(),
            project: pr.map(String::from),
            app: app.map(String::from),
        };
        let rule = |from: Peer, to: Peer| Allow { from, to, ports: vec![] };
        assert!(!grants_project(&[], "acme", "shop", Some("peek"), "board"), "H3 B6：没有规则不放行");
        let exact = rule(p("acme", Some("shop"), None), p("acme", Some("board"), None));
        assert!(grants_project(std::slice::from_ref(&exact), "acme", "shop", Some("peek"), "board"));
        assert!(!grants_project(&[exact], "acme", "web", Some("peek"), "board"), "别的项目不算");
        let whole = rule(p("acme", None, None), p("acme", None, None));
        assert!(grants_project(&[whole], "acme", "shop", None, "board"), "整个租户互通");
        let one_app = rule(p("acme", Some("shop"), Some("reports")), p("acme", Some("board"), None));
        assert!(grants_project(std::slice::from_ref(&one_app), "acme", "shop", Some("reports"), "board"));
        assert!(!grants_project(&[one_app], "acme", "shop", Some("peek"), "board"), "只放行了 reports");
        let to_app = rule(p("acme", Some("shop"), None), p("acme", Some("board"), Some("guestbook")));
        assert!(!grants_project(&[to_app], "acme", "shop", Some("peek"), "board"), "只开放 board 的一个 App，不含数据");
        let other = rule(p("globex", None, None), p("acme", Some("board"), None));
        assert!(!grants_project(&[other], "acme", "shop", Some("peek"), "board"), "别的租户的规则不算");
    }

    use super::*;

    #[test]
    fn logs_open_only_for_non_sensitive() {
        assert!(logs_open([]));
        assert!(logs_open(["public", "internal"]));
        assert!(!logs_open(["internal", "confidential"]));
        assert!(!logs_open(["personal"]));
        // 无法解析的分级按 personal 处理
        assert!(!logs_open(["secret-ish"]));
    }
    use serde_json::json;

    fn spec(rules: Value) -> Value {
        json!({ "type": "network", "allow": rules })
    }

    #[test]
    fn parses_rules() {
        let s = spec(
            json!([{ "from": { "tenant": "acme", "project": "web" }, "to": { "tenant": "acme", "object": { "project": "api", "kind": "App", "name": "orders" } }, "ports": [8080] }]),
        );
        let a = allows_of(&s);
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].to.project.as_deref(), Some("api"));
        assert_eq!(a[0].to.app.as_deref(), Some("orders"));
        assert_eq!(a[0].ports, vec![8080]);
        assert!(allows_of(&json!({ "type": "quota", "limits": { "cpu": "1" } })).is_empty());
    }

    #[test]
    fn cross_tenant_needs_both_sides() {
        let rule = |from: &str, to: &str| Allow {
            from: Peer { tenant: from.into(), project: None, app: None },
            to: Peer { tenant: to.into(), project: Some("shop".into()), app: None },
            ports: vec![],
        };
        let mut d = BTreeMap::new();
        d.insert("acme".to_string(), vec![rule("globex", "acme")]);
        assert!(effective(&d).is_empty(), "只有目标一方声明，不生效");
        d.insert("globex".to_string(), vec![rule("globex", "acme")]);
        assert_eq!(effective(&d).len(), 1, "双方都声明后生效");
        // 第三方替别人声明的规则不算数
        let mut d2 = BTreeMap::new();
        d2.insert("evil".to_string(), vec![rule("globex", "acme")]);
        d2.insert("globex".to_string(), vec![rule("globex", "acme")]);
        assert!(effective(&d2).is_empty());
    }

    #[test]
    fn same_tenant_rule_applies_to_target_project_only() {
        let a = Allow {
            from: Peer { tenant: "acme".into(), project: Some("web".into()), app: None },
            to: Peer { tenant: "acme".into(), project: Some("api".into()), app: None },
            ports: vec![],
        };
        let mut d = BTreeMap::new();
        d.insert("acme".to_string(), vec![a.clone()]);
        let eff = effective(&d);
        assert_eq!(eff, vec![a.clone()]);
        assert!(targets(&a, "acme", Some("api")));
        assert!(!targets(&a, "acme", Some("web")));
        assert!(!targets(&a, "acme", None), "租户命名空间不接收项目间规则");
        let np = allow_policy("f-acme-api-dev", &a);
        let from = &np.spec.unwrap().ingress.unwrap()[0].from.clone().unwrap()[0];
        let ml = from.namespace_selector.as_ref().unwrap().match_labels.as_ref().unwrap();
        assert_eq!(ml.get(labels::PROJECT).map(String::as_str), Some("web"));
    }

    #[test]
    fn tenant_namespace_admits_whole_tenant() {
        let p = base_policy("f-acme", "acme", true);
        assert_eq!(p.spec.unwrap().ingress.unwrap()[0].from.as_ref().unwrap().len(), 3);
        let p = base_policy("f-acme-shop-dev", "acme", false);
        assert_eq!(p.spec.unwrap().ingress.unwrap()[0].from.as_ref().unwrap().len(), 2);
    }

    #[test]
    fn quota_maps_to_requests() {
        let rq = resource_quota("ns", &quota::Limits { cpu_m: Some(2000), memory_mi: Some(4096), storage_mi: None }).unwrap();
        let hard = rq.spec.unwrap().hard.unwrap();
        assert_eq!(hard["requests.cpu"].0, "2000m");
        assert_eq!(hard["requests.memory"].0, "4096Mi");
        assert!(resource_quota("ns", &quota::Limits::default()).is_none());
    }
}
