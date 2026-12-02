// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 转发表：由 Route 的 status（内核已解析好的域名、后端、证书）生成。纯数据，便于测试。

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Instant,
};

use fuheng_api::{Phase, Route};

/// 令牌桶限流
#[derive(Debug)]
pub struct Limiter {
    rate: f64,
    state: Mutex<(f64, Instant)>,
}

impl Limiter {
    pub fn new(per_second: u32) -> Self {
        let rate = per_second.max(1) as f64;
        Limiter { rate, state: Mutex::new((rate, Instant::now())) }
    }

    pub fn allow(&self) -> bool {
        let mut s = self.state.lock().expect("限流状态");
        let now = Instant::now();
        let refill = now.duration_since(s.1).as_secs_f64() * self.rate;
        s.0 = (s.0 + refill).min(self.rate);
        s.1 = now;
        if s.0 >= 1.0 {
            s.0 -= 1.0;
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone)]
pub struct Entry {
    /// 命名空间/名称
    pub route: String,
    pub paths: Vec<String>,
    /// 后端地址 主机:端口
    pub backend: String,
    pub tls: bool,
    /// 证书 Secret：(命名空间, 名称)
    pub tls_secret: Option<(String, String)>,
    pub limiter: Option<Arc<Limiter>>,
    /// 所属租户，用于按租户分配网关的并发
    pub tenant: String,
}

impl Entry {
    /// 路径匹配的长度；不匹配返回 None。没写路径时匹配全部
    fn match_len(&self, path: &str) -> Option<usize> {
        if self.paths.is_empty() {
            return Some(0);
        }
        self.paths
            .iter()
            .filter(|p| path == p.as_str() || path.starts_with(&format!("{}/", p.trim_end_matches('/'))) || p.as_str() == "/")
            .map(|p| p.len())
            .max()
    }
}

#[derive(Default, Debug)]
pub struct Table {
    pub by_host: HashMap<String, Vec<Entry>>,
}

impl Table {
    /// 由所有 Route 生成；只收已就绪（Running）的。限流器按 Route 复用，重建转发表时不清零
    pub fn build(routes: &[Route], old: &Table) -> Table {
        let mut by_host: HashMap<String, Vec<Entry>> = HashMap::new();
        for r in routes {
            let Some(st) = &r.status else { continue };
            let (Some(host), Some(backend)) = (&st.host, &st.backend) else { continue };
            if st.phase != Phase::Running {
                continue;
            }
            let ns = r.metadata.namespace.clone().unwrap_or_default();
            let key = format!("{ns}/{}", r.metadata.name.clone().unwrap_or_default());
            let http = r.spec.http.clone().unwrap_or_default();
            let rps = http.rate_limit.map(|l| l.requests_per_second);
            let limiter = rps.map(|rps| {
                old.by_host
                    .values()
                    .flatten()
                    .find(|e| e.route == key)
                    .and_then(|e| e.limiter.clone())
                    .filter(|l| l.rate == rps.max(1) as f64)
                    .unwrap_or_else(|| Arc::new(Limiter::new(rps)))
            });
            let tls = st.tls.as_ref().and_then(|t| t.secret.clone()).map(|s| (ns.clone(), s));
            let tenant = r.metadata.labels.as_ref().and_then(|l| l.get(fuheng_api::labels::TENANT).cloned()).unwrap_or_else(|| ns.clone());
            by_host.entry(host.to_ascii_lowercase()).or_default().push(Entry {
                route: key,
                paths: http.paths,
                backend: format!("{}:{}", backend.service, backend.port),
                tls: tls.is_some(),
                tls_secret: tls,
                limiter,
                tenant,
            });
        }
        Table { by_host }
    }

    /// 按域名和路径找入口：取路径匹配最长的
    pub fn lookup(&self, host: &str, path: &str) -> Option<&Entry> {
        self.by_host.get(host)?.iter().filter_map(|e| e.match_len(path).map(|l| (l, e))).max_by_key(|(l, _)| *l).map(|(_, e)| e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn route(name: &str, host: &str, paths: Vec<&str>, phase: &str, rps: Option<u32>) -> Route {
        serde_json::from_value(json!({
            "apiVersion": "fuheng.dev/v0", "kind": "Route",
            "metadata": { "name": name, "namespace": "f-acme-shop-dev", "labels": { "fuheng.dev/tenant": "acme" } },
            "spec": { "type": "http", "target": { "app": name, "port": "http" },
                      "http": { "paths": paths, "rateLimit": rps.map(|r| json!({ "requestsPerSecond": r })) } },
            "status": { "phase": phase, "host": host, "backend": { "service": format!("{name}.f-acme-shop-dev.svc"), "port": 80 },
                        "tls": { "mode": "auto", "secret": format!("fuheng-tls-{name}") } }
        }))
        .unwrap()
    }

    #[test]
    fn longest_path_wins_and_only_running() {
        let t = Table::build(
            &[
                route("web", "a.local", vec![], "Running", None),
                route("api", "a.local", vec!["/api"], "Running", None),
                route("x", "b.local", vec![], "Progressing", None),
            ],
            &Table::default(),
        );
        assert_eq!(t.lookup("a.local", "/api/orders").unwrap().route, "f-acme-shop-dev/api");
        assert_eq!(t.lookup("a.local", "/apix").unwrap().route, "f-acme-shop-dev/web", "前缀要按路径段匹配");
        assert_eq!(t.lookup("a.local", "/").unwrap().backend, "web.f-acme-shop-dev.svc:80");
        assert_eq!(t.lookup("a.local", "/").unwrap().tenant, "acme");
        assert!(t.lookup("b.local", "/").is_none(), "未就绪的入口不转发");
        assert!(t.lookup("c.local", "/").is_none());
    }

    #[test]
    fn limiter_kept_across_rebuild() {
        let routes = [route("web", "a.local", vec![], "Running", Some(2))];
        let t1 = Table::build(&routes, &Table::default());
        let l = t1.lookup("a.local", "/").unwrap().limiter.clone().unwrap();
        assert!(l.allow() && l.allow());
        assert!(!l.allow(), "超过每秒 2 次被拒绝");
        let t2 = Table::build(&routes, &t1);
        assert!(Arc::ptr_eq(&l, t2.lookup("a.local", "/").unwrap().limiter.as_ref().unwrap()));
    }
}
