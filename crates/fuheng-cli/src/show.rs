// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 显示与等待对象状态。各类对象的状态字段见契约 schemas/status.schema.yaml。

use std::{collections::BTreeMap, time::Duration};

use anyhow::{Context, Result};
use fuheng_api::{KindInfo, Phase};
use kube::{
    Client,
    api::{Api, DynamicObject},
};
use serde_json::Value;

use crate::api_resource;

/// 从对象里读出的状态摘要
pub struct Summary {
    pub phase: Option<Phase>,
    pub message: Option<String>,
    /// 状态是否对应最新一次提交
    pub fresh: bool,
    /// 各类对象特有的简短信息：App 的就绪副本、Data 的地址、Credential 的版本
    pub brief: String,
    /// 详细信息，每项一行
    pub details: Vec<(String, String)>,
}

pub fn summarize(obj: &DynamicObject) -> Summary {
    let st = obj.data.get("status").cloned().unwrap_or(Value::Null);
    let phase = st.get("phase").cloned().and_then(|p| serde_json::from_value::<Phase>(p).ok());
    let observed = st.get("observedGeneration").and_then(Value::as_i64);
    let fresh = observed.is_some() && observed == obj.metadata.generation;
    let s = |k: &str| st.get(k).and_then(Value::as_str).map(String::from);
    let mut details = Vec::new();
    let brief = if let Some(desired) = st.get("desiredReplicas").and_then(Value::as_i64) {
        let ready = st.get("readyReplicas").and_then(Value::as_i64).unwrap_or(0);
        for e in st.get("endpoints").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            details.push(("访问地址".into(), e.to_string()));
        }
        format!("{ready}/{desired}")
    } else if let Some(ep) = st.get("endpoint") {
        // 缓存等没有"库"的引擎，地址里不带 /库名
        let db = ep.get("database").and_then(Value::as_str).filter(|d| !d.is_empty()).map(|d| format!("/{d}")).unwrap_or_default();
        let addr = format!(
            "{}:{}{db}",
            ep.get("host").and_then(Value::as_str).unwrap_or(""),
            ep.get("port").and_then(Value::as_i64).unwrap_or(0),
        );
        details.push(("连接地址".into(), addr.clone()));
        if let Some(p) = s("provider") {
            details.push(("能力包".into(), p));
        }
        addr
    } else if let Some(url) = st.get("url").and_then(Value::as_str) {
        if let Some(b) = st.get("backend") {
            details.push(("转发到".into(), format!("{}:{}", b["service"].as_str().unwrap_or(""), b["port"].as_i64().unwrap_or(0))));
        }
        if let Some(t) = st.get("tls").filter(|t| t.get("issuer").is_some()) {
            details.push((
                "证书".into(),
                format!("{}，到期 {}", t["issuer"].as_str().unwrap_or(""), t["notAfter"].as_str().unwrap_or("未知")),
            ));
        }
        details.push(("访问地址".into(), url.to_string()));
        url.to_string()
    } else if let Some(v) = st.get("version").and_then(Value::as_i64) {
        let keys: Vec<&str> = st.get("keys").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
        details.push(("版本".into(), v.to_string()));
        if !keys.is_empty() {
            details.push(("键".into(), keys.join("、")));
        }
        format!("版本 {v}")
    } else {
        String::new()
    };
    if let Some(p) = s("provider").filter(|_| !details.iter().any(|(k, _)| k == "能力包")) {
        details.push(("能力包".into(), p));
    }
    Summary { phase, message: s("message"), fresh, brief, details }
}

pub fn print_table(kind: &KindInfo, items: &[DynamicObject]) {
    if items.is_empty() {
        println!("没有 {} 对象", kind.kind);
        return;
    }
    let rows: Vec<[String; 5]> = items
        .iter()
        .map(|o| {
            let s = summarize(o);
            [
                o.metadata.namespace.clone().unwrap_or_default(),
                o.metadata.name.clone().unwrap_or_default(),
                s.phase.map(|p| p.to_string()).unwrap_or_else(|| "-".into()),
                if s.brief.is_empty() { "-".into() } else { s.brief },
                s.message.unwrap_or_default(),
            ]
        })
        .collect();
    let head = ["命名空间", "名称", "阶段", "概况", "说明"];
    let width = |i: usize| rows.iter().map(|r| display_width(&r[i])).chain([display_width(head[i])]).max().unwrap_or(0);
    let w: Vec<usize> = (0..4).map(width).collect();
    let line = |cols: [&str; 5]| {
        let mut s = String::new();
        for (i, c) in cols.iter().enumerate() {
            s.push_str(c);
            if i < 4 {
                s.push_str(&" ".repeat(w[i] - display_width(c) + 2));
            }
        }
        println!("{}", s.trim_end());
    };
    line(head);
    for r in &rows {
        line([&r[0], &r[1], &r[2], &r[3], &r[4]]);
    }
}

/// 终端显示宽度：中日韩字符占两格
pub fn display_width(s: &str) -> usize {
    s.chars().map(|c| if (c as u32) >= 0x1100 { 2 } else { 1 }).sum()
}

pub fn print_status(kind: &KindInfo, obj: &DynamicObject) {
    let ns = obj.metadata.namespace.clone().unwrap_or_default();
    let name = obj.metadata.name.clone().unwrap_or_default();
    println!("{} {name}（命名空间 {ns}）", kind.kind);
    let s = summarize(obj);
    let Some(phase) = s.phase else {
        println!("  尚无状态：内核还没有处理它，或内核尚未支持此类对象");
        return;
    };
    println!("  阶段：{phase}");
    if kind.kind == "App" {
        println!("  就绪：{}", s.brief);
    }
    for (k, v) in &s.details {
        println!("  {k}：{v}");
    }
    if let Some(m) = &s.message {
        println!("  说明：{m}");
    }
    if !s.fresh {
        println!("  注意：内核尚未处理最新一次提交");
    }
}

/// 依次等待各对象进入 Running 或需要人处理的阶段，阶段变化时打印
pub async fn wait_refs(client: &Client, refs: &[(&'static KindInfo, String, String)], timeout: u64) -> Result<bool> {
    let start = std::time::Instant::now();
    let mut last: BTreeMap<String, String> = BTreeMap::new();
    let mut ok = true;
    for (k, ns, n) in refs {
        if !matches!(k.kind, "App" | "Data" | "Credential" | "Route") {
            println!("{} {n}：内核尚未协调此类对象，跳过等待", k.kind);
            continue;
        }
        let api: Api<DynamicObject> = Api::namespaced_with(client.clone(), ns, &api_resource(k));
        let key = format!("{}/{ns}/{n}", k.kind);
        loop {
            let obj = api.get(n).await.with_context(|| format!("找不到 {} {n}（命名空间 {ns}）", k.kind))?;
            let s = summarize(&obj);
            let phase = s.phase.filter(|_| s.fresh);
            let line = match phase {
                Some(p) => {
                    let brief = if s.brief.is_empty() || k.kind != "App" { String::new() } else { format!(" {}", s.brief) };
                    format!("{p}{brief}{}", s.message.as_ref().map(|m| format!(" {m}")).unwrap_or_default())
                }
                None => "等待内核处理".into(),
            };
            if last.get(&key) != Some(&line) {
                println!("[{:>5.1}s] {} {n}：{line}", start.elapsed().as_secs_f32(), k.kind);
                last.insert(key.clone(), line);
            }
            match phase {
                Some(Phase::Running) => {
                    for (dk, dv) in &s.details {
                        println!("        {dk}：{dv}");
                    }
                    break;
                }
                Some(p) if p.is_terminal() => {
                    ok = false;
                    break;
                }
                _ => {}
            }
            if start.elapsed() > Duration::from_secs(timeout) {
                println!("等待超时（{timeout} 秒）：{} {n}", k.kind);
                ok = false;
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        if !ok {
            break;
        }
    }
    Ok(ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn obj(generation: i64, status: Value) -> DynamicObject {
        serde_json::from_value(
            json!({ "apiVersion": "fuheng.dev/v0", "kind": "X", "metadata": { "name": "a", "generation": generation }, "status": status }),
        )
        .unwrap()
    }

    #[test]
    fn summaries_per_kind() {
        let app = summarize(&obj(
            2,
            json!({ "phase": "Running", "observedGeneration": 2, "readyReplicas": 1, "desiredReplicas": 2, "endpoints": ["web.ns.svc:80"] }),
        ));
        assert_eq!((app.phase, app.fresh, app.brief.as_str()), (Some(Phase::Running), true, "1/2"));
        let data = summarize(&obj(
            1,
            json!({ "phase": "Running", "observedGeneration": 1, "provider": "data.relational.postgres", "endpoint": { "host": "pg", "port": 5432, "database": "db_x" } }),
        ));
        assert_eq!(data.brief, "pg:5432/db_x");
        assert!(data.details.iter().any(|(k, _)| k == "能力包"));
        let cred = summarize(&obj(3, json!({ "phase": "Pending", "observedGeneration": 2, "version": 1 })));
        assert!(!cred.fresh);
        assert_eq!(cred.brief, "版本 1");
    }

    #[test]
    fn cjk_width() {
        assert_eq!(display_width("阶段"), 4);
        assert_eq!(display_width("Running"), 7);
    }
}
