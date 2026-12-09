// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 租户配额：按描述估算租户占用的资源，生成计划时拦下超配额的变更。
//!
//! 估算口径（与命名空间里的 LimitRange 默认值一致，保证"计划时算的"和"运行时占的"同一把尺子）：
//! - App：每个副本的资源请求乘副本上限（区间内的自动扩缩不另走计划，所以按上限占额度）；
//!   没写资源时取默认请求。
//! - Data 独立实例：资源请求加数据盘（targets.size）；没写的项取提供者在 Describe 里声明的独立实例默认规格。
//! - Data 共用集群：库本身不单独占资源；同一协议的共用集群按提供者声明的共用集群默认规格计一次。
//!
//! 数据实例的默认规格不写死在内核里（契约 K10）：由调用方按"将要创建或已经创建它的提供者"查好声明再传进来，
//! 取不到声明时返回错误，计划拒绝生成。

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

/// 没写资源时容器的默认请求；命名空间的 LimitRange 用同样的值
pub const DEFAULT_CPU: &str = "100m";
pub const DEFAULT_MEMORY: &str = "128Mi";
/// 默认的内存上限：没写资源的容器最多用到这么多
pub const DEFAULT_MEMORY_LIMIT: &str = "256Mi";
/// 容器的 CPU 上限（千分之一核）：请求不到 1 核的容器最多用 1 核，一个容器压不满整台小机器
pub const DEFAULT_CPU_LIMIT_M: i64 = 1000;

/// 资源用量：CPU 以千分之一核计，内存和存储以 MiB 计
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Usage {
    pub cpu_m: i64,
    pub memory_mi: i64,
    pub storage_mi: i64,
}

impl std::ops::Add for Usage {
    type Output = Usage;
    fn add(self, o: Usage) -> Usage {
        Usage { cpu_m: self.cpu_m + o.cpu_m, memory_mi: self.memory_mi + o.memory_mi, storage_mi: self.storage_mi + o.storage_mi }
    }
}

/// 配额上限；None 表示该项不限
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub cpu_m: Option<i64>,
    pub memory_mi: Option<i64>,
    pub storage_mi: Option<i64>,
}

impl Limits {
    pub fn is_empty(&self) -> bool {
        self.cpu_m.is_none() && self.memory_mi.is_none() && self.storage_mi.is_none()
    }
}

/// 解析 CPU（"2"、"0.5"、"500m"）为千分之一核
pub fn millicores(s: &str) -> Option<i64> {
    match s.strip_suffix('m') {
        Some(m) => m.parse().ok(),
        None => s.parse::<f64>().ok().map(|c| (c * 1000.0).round() as i64),
    }
}

/// 解析内存、存储（"512Mi"、"2Gi"、"1G"、"1048576"）为 MiB，不足 1 MiB 向上取整
pub fn mebibytes(s: &str) -> Option<i64> {
    const UNITS: [(&str, f64); 8] = [
        ("Ki", 1024.0),
        ("Mi", 1024.0 * 1024.0),
        ("Gi", 1024.0 * 1024.0 * 1024.0),
        ("Ti", 1024.0 * 1024.0 * 1024.0 * 1024.0),
        ("k", 1e3),
        ("M", 1e6),
        ("G", 1e9),
        ("T", 1e12),
    ];
    let (num, mul) = UNITS.iter().find_map(|(u, m)| s.strip_suffix(u).map(|n| (n, *m))).unwrap_or((s, 1.0));
    let bytes = num.parse::<f64>().ok()? * mul;
    Some((bytes / (1024.0 * 1024.0)).ceil() as i64)
}

fn get(spec: &Value, path: &[&str]) -> Option<String> {
    let mut v = spec;
    for p in path {
        v = v.get(p)?;
    }
    v.as_str().map(String::from)
}

fn amount(spec: &Value, path: &[&str], default: &str, parse: fn(&str) -> Option<i64>) -> i64 {
    get(spec, path).and_then(|s| parse(&s)).or_else(|| parse(default)).unwrap_or(0)
}

/// 一个 App 占用的额度
pub fn app_usage(spec: &Value) -> Usage {
    let replicas = spec["replicas"]["max"].as_i64().or_else(|| spec["replicas"]["min"].as_i64()).unwrap_or(1).max(1);
    Usage {
        cpu_m: amount(spec, &["resources", "cpu"], DEFAULT_CPU, millicores) * replicas,
        memory_mi: amount(spec, &["resources", "memory"], DEFAULT_MEMORY, mebibytes) * replicas,
        storage_mi: 0,
    }
}

/// 数据实例的类型，与契约 DefaultResources.placement 对应
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    Dedicated,
    Shared,
}

impl Placement {
    pub fn as_str(self) -> &'static str {
        match self {
            Placement::Dedicated => "dedicated",
            Placement::Shared => "shared",
        }
    }
}

/// 这个 Data 会落成独立实例还是共用集群里的一个库
pub fn placement(spec: &Value) -> Placement {
    let dedicated = spec["model"].as_str() == Some("kv")
        || spec["instance"].as_str() == Some("dedicated")
        || spec.get("engine").is_some_and(|e| !e.is_null());
    if dedicated { Placement::Dedicated } else { Placement::Shared }
}

/// 一个 Data 是否需要提供者声明的默认规格才能估算：共用集群总要；独立实例只在有项没写时要
pub fn needs_defaults(spec: &Value) -> bool {
    placement(spec) == Placement::Shared
        || get(spec, &["resources", "cpu"]).is_none()
        || get(spec, &["resources", "memory"]).is_none()
        || get(spec, &["targets", "size"]).is_none()
}

/// 一个独立数据实例占用的额度：写了的项按描述，没写的项按提供者声明的默认规格
pub fn data_instance_usage(spec: &Value, default: Usage) -> Usage {
    let or = |path: &[&str], parse: fn(&str) -> Option<i64>, d: i64| get(spec, path).and_then(|s| parse(&s)).unwrap_or(d);
    Usage {
        cpu_m: or(&["resources", "cpu"], millicores, default.cpu_m),
        memory_mi: or(&["resources", "memory"], mebibytes, default.memory_mi),
        storage_mi: or(&["targets", "size"], mebibytes, default.storage_mi),
    }
}

/// 提供者声明的一条默认规格（契约 DefaultResources）换算成额度；有项写错返回 None
pub fn declared_usage(cpu: &str, memory: &str, storage: &str) -> Option<Usage> {
    Some(Usage { cpu_m: millicores(cpu)?, memory_mi: mebibytes(memory)?, storage_mi: mebibytes(storage)? })
}

/// 租户里全部 App 与 Data 的合计。objects 的键用来去重（种类、命名空间、名称），值是 spec。
/// `default_of(键, spec, 实例类型)` 给出该 Data 的提供者声明的默认规格，取不到时返回说明，整体返回错误
pub fn tenant_usage<F>(objects: &BTreeMap<(String, String, String), Value>, mut default_of: F) -> Result<Usage, String>
where
    F: FnMut(&(String, String, String), &Value, Placement) -> Result<Usage, String>,
{
    let mut total = Usage::default();
    let mut shared = BTreeSet::new();
    for (key, spec) in objects {
        match key.0.as_str() {
            "App" => total = total + app_usage(spec),
            "Data" => match placement(spec) {
                Placement::Dedicated => {
                    let d = if needs_defaults(spec) { default_of(key, spec, Placement::Dedicated)? } else { Usage::default() };
                    total = total + data_instance_usage(spec, d);
                }
                Placement::Shared => {
                    let proto = spec["protocol"].as_str().unwrap_or_default().to_string();
                    if shared.insert(proto) {
                        total = total + default_of(key, spec, Placement::Shared)?;
                    }
                }
            },
            _ => {}
        }
    }
    Ok(total)
}

/// 从 quota 类型 Policy 的 spec 合并上限：多条策略同时生效时每一项取最严的
pub fn merge_limits<'a>(specs: impl IntoIterator<Item = &'a Value>) -> Limits {
    let mut l = Limits::default();
    let tighter = |cur: Option<i64>, new: Option<i64>| match (cur, new) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    for s in specs {
        if s["type"] != "quota" {
            continue;
        }
        let lim = &s["limits"];
        l.cpu_m = tighter(l.cpu_m, lim["cpu"].as_str().and_then(millicores));
        l.memory_mi = tighter(l.memory_mi, lim["memory"].as_str().and_then(mebibytes));
        l.storage_mi = tighter(l.storage_mi, lim["storage"].as_str().and_then(mebibytes));
    }
    l
}

fn show_cpu(m: i64) -> String {
    if m % 1000 == 0 { format!("{} 核", m / 1000) } else { format!("{:.2} 核", m as f64 / 1000.0) }
}

fn show_mi(mi: i64) -> String {
    if mi >= 1024 && mi % 1024 == 0 { format!("{}Gi", mi / 1024) } else { format!("{mi}Mi") }
}

/// 变更之后超出上限、且比变更之前更多的项。只减少不增加的变更（如缩容、删除）不拦
pub fn violations(before: Usage, after: Usage, limits: Limits) -> Vec<String> {
    let mut v = Vec::new();
    let mut check = |name: &str, b: i64, a: i64, lim: Option<i64>, show: fn(i64) -> String| {
        if let Some(lim) = lim
            && a > lim
            && a > b
        {
            v.push(format!("{name}变更后合计 {}，上限 {}（变更前 {}）", show(a), show(lim), show(b)));
        }
    };
    check("CPU ", before.cpu_m, after.cpu_m, limits.cpu_m, show_cpu);
    check("内存", before.memory_mi, after.memory_mi, limits.memory_mi, show_mi);
    check("存储", before.storage_mi, after.storage_mi, limits.storage_mi, show_mi);
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key(kind: &str, name: &str) -> (String, String, String) {
        (kind.into(), "ns".into(), name.into())
    }

    #[test]
    fn parses_quantities() {
        assert_eq!(millicores("500m"), Some(500));
        assert_eq!(millicores("2"), Some(2000));
        assert_eq!(millicores("0.25"), Some(250));
        assert_eq!(mebibytes("512Mi"), Some(512));
        assert_eq!(mebibytes("2Gi"), Some(2048));
        assert_eq!(mebibytes("1G"), Some(954));
        assert_eq!(mebibytes("1048576"), Some(1));
        assert_eq!(mebibytes("abc"), None);
    }

    #[test]
    fn app_counts_replica_upper_bound_and_defaults() {
        let u = app_usage(&json!({ "resources": { "cpu": "200m", "memory": "256Mi" }, "replicas": { "min": 1, "max": 3 } }));
        assert_eq!(u, Usage { cpu_m: 600, memory_mi: 768, storage_mi: 0 });
        let d = app_usage(&json!({}));
        assert_eq!(d, Usage { cpu_m: 100, memory_mi: 128, storage_mi: 0 });
    }

    /// 测试用的"提供者声明"：PostgreSQL 共用 50m/256Mi/2Gi、独立 50m/256Mi/1Gi；缓存独立 20m/64Mi/512Mi
    fn declared(_: &(String, String, String), spec: &Value, p: Placement) -> Result<Usage, String> {
        Ok(match (spec["protocol"].as_str(), p) {
            (Some("postgres"), Placement::Shared) => declared_usage("50m", "256Mi", "2Gi").unwrap(),
            (Some("postgres"), Placement::Dedicated) => declared_usage("50m", "256Mi", "1Gi").unwrap(),
            (Some("redis"), Placement::Dedicated) => declared_usage("20m", "64Mi", "512Mi").unwrap(),
            other => return Err(format!("没有声明 {other:?}")),
        })
    }

    #[test]
    fn shared_clusters_count_once_per_protocol() {
        let mut m = BTreeMap::new();
        m.insert(key("Data", "a"), json!({ "protocol": "postgres" }));
        m.insert(key("Data", "b"), json!({ "protocol": "postgres" }));
        m.insert(key("Data", "c"), json!({ "model": "kv", "protocol": "redis" }));
        m.insert(key("Data", "d"), json!({ "protocol": "postgres", "instance": "dedicated", "targets": { "size": "5Gi" } }));
        let u = tenant_usage(&m, declared).unwrap();
        // 共用 PostgreSQL 集群一个（50m/256Mi/2Gi）+ 缓存实例（20m/64Mi/512Mi）+ 独立 PostgreSQL（50m/256Mi，盘按描述 5Gi）
        assert_eq!(u, Usage { cpu_m: 120, memory_mi: 576, storage_mi: 2048 + 512 + 5120 });
    }

    #[test]
    fn defaults_come_from_the_provider_declaration() {
        // 换一个默认规格不同的缓存实现：估算随声明变化，内核不改（D-0006 的验收）
        let mut m = BTreeMap::new();
        m.insert(key("Data", "c"), json!({ "model": "kv", "protocol": "redis" }));
        let big = |_: &(String, String, String), _: &Value, _: Placement| Ok(declared_usage("500m", "1Gi", "4Gi").unwrap());
        assert_eq!(tenant_usage(&m, big).unwrap(), Usage { cpu_m: 500, memory_mi: 1024, storage_mi: 4096 });
        // 写全了资源的独立实例不需要声明
        let mut full = BTreeMap::new();
        full.insert(
            key("Data", "c"),
            json!({ "model": "kv", "protocol": "redis", "resources": { "cpu": "1", "memory": "2Gi" }, "targets": { "size": "1Gi" } }),
        );
        let none = |_: &(String, String, String), _: &Value, _: Placement| Err("不该问".to_string());
        assert_eq!(tenant_usage(&full, none).unwrap(), Usage { cpu_m: 1000, memory_mi: 2048, storage_mi: 1024 });
        // 取不到声明：整体报错，不按猜测的值放行
        let unreachable = |_: &(String, String, String), _: &Value, _: Placement| Err("kv-x 不可达".to_string());
        assert_eq!(tenant_usage(&m, unreachable), Err("kv-x 不可达".to_string()));
    }

    #[test]
    fn merges_tightest_limits() {
        let a = json!({ "type": "quota", "limits": { "cpu": "2", "memory": "4Gi" } });
        let b = json!({ "type": "quota", "limits": { "memory": "1Gi" } });
        let c = json!({ "type": "approval", "approvals": [] });
        let l = merge_limits([&a, &b, &c]);
        assert_eq!(l, Limits { cpu_m: Some(2000), memory_mi: Some(1024), storage_mi: None });
    }

    #[test]
    fn only_growth_beyond_limit_is_rejected() {
        let lim = Limits { cpu_m: None, memory_mi: Some(1024), storage_mi: None };
        let before = Usage { memory_mi: 512, ..Default::default() };
        let after = Usage { memory_mi: 1536, ..Default::default() };
        let v = violations(before, after, lim);
        assert_eq!(v.len(), 1);
        assert!(v[0].contains("1536Mi") && v[0].contains("1Gi"), "{v:?}");
        // 已经超了，但这次是在减少：放行
        assert!(violations(Usage { memory_mi: 2048, ..Default::default() }, after, lim).is_empty());
    }
}
