// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 租户配额：按描述估算租户占用的资源，生成计划时拦下超配额的变更。
//!
//! 估算口径（与命名空间里的 LimitRange 默认值一致，保证"计划时算的"和"运行时占的"同一把尺子）：
//! - App：每个副本的资源请求乘副本上限（区间内的自动扩缩不另走计划，所以按上限占额度）；
//!   没写资源时取默认请求。
//! - Data 独立实例：资源请求（没写取默认）加数据盘（targets.size，没写取默认）。
//! - Data 共用集群：库本身不单独占资源；同一协议的共用集群按一个独立实例的默认值计一次。

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

/// 没写资源时容器的默认请求；命名空间的 LimitRange 用同样的值
pub const DEFAULT_CPU: &str = "100m";
pub const DEFAULT_MEMORY: &str = "128Mi";
/// 默认的内存上限：没写资源的容器最多用到这么多
pub const DEFAULT_MEMORY_LIMIT: &str = "256Mi";
/// 容器的 CPU 上限（千分之一核）：请求不到 1 核的容器最多用 1 核，一个容器压不满整台小机器
pub const DEFAULT_CPU_LIMIT_M: i64 = 1000;
/// 数据实例的默认规格（参考能力包的默认值取同样的数）
pub const DATA_DEFAULT_CPU: &str = "50m";
pub const DATA_DEFAULT_MEMORY: &str = "256Mi";
pub const DATA_DEFAULT_STORAGE: &str = "2Gi";
/// 缓存（kv）一律是独立的小实例，默认规格与缓存参考能力包一致
pub const KV_DEFAULT_CPU: &str = "20m";
pub const KV_DEFAULT_MEMORY: &str = "64Mi";
pub const KV_DEFAULT_STORAGE: &str = "512Mi";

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

fn is_kv(spec: &Value) -> bool {
    spec["model"].as_str() == Some("kv")
}

fn dedicated(spec: &Value) -> bool {
    is_kv(spec) || spec["instance"].as_str() == Some("dedicated") || spec.get("engine").is_some_and(|e| !e.is_null())
}

/// 一个独立数据实例占用的额度
pub fn data_instance_usage(spec: &Value) -> Usage {
    let (cpu, mem, disk) = if is_kv(spec) {
        (KV_DEFAULT_CPU, KV_DEFAULT_MEMORY, KV_DEFAULT_STORAGE)
    } else {
        (DATA_DEFAULT_CPU, DATA_DEFAULT_MEMORY, DATA_DEFAULT_STORAGE)
    };
    Usage {
        cpu_m: amount(spec, &["resources", "cpu"], cpu, millicores),
        memory_mi: amount(spec, &["resources", "memory"], mem, mebibytes),
        storage_mi: amount(spec, &["targets", "size"], disk, mebibytes),
    }
}

/// 租户里全部 App 与 Data 的合计。objects 的键用来去重（种类、命名空间、名称），值是 spec
pub fn tenant_usage(objects: &BTreeMap<(String, String, String), Value>) -> Usage {
    let mut total = Usage::default();
    let mut shared = BTreeSet::new();
    for ((kind, _, _), spec) in objects {
        match kind.as_str() {
            "App" => total = total + app_usage(spec),
            "Data" if dedicated(spec) => total = total + data_instance_usage(spec),
            "Data" => {
                shared.insert(spec["protocol"].as_str().unwrap_or_default().to_string());
            }
            _ => {}
        }
    }
    for _ in shared {
        total = total + data_instance_usage(&Value::Null);
    }
    total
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

    #[test]
    fn shared_clusters_count_once_per_protocol() {
        let mut m = BTreeMap::new();
        m.insert(key("Data", "a"), json!({ "protocol": "postgres" }));
        m.insert(key("Data", "b"), json!({ "protocol": "postgres" }));
        m.insert(key("Data", "c"), json!({ "model": "kv", "protocol": "redis" }));
        m.insert(key("Data", "d"), json!({ "protocol": "postgres", "instance": "dedicated", "targets": { "size": "5Gi" } }));
        let u = tenant_usage(&m);
        // 共用 PostgreSQL 集群一个（50m/256Mi/2Gi）+ 缓存实例（20m/64Mi/512Mi）+ 独立 PostgreSQL（50m/256Mi/5Gi）
        assert_eq!(u, Usage { cpu_m: 120, memory_mi: 576, storage_mi: 2048 + 512 + 5120 });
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
