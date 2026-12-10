// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 由变更清单组装计划文档。纯函数，不访问集群。
//!
//! 动作类别、风险、审批方式只从契约的动作类别表和 Policy 推出（KN-05、KN-06），
//! 累计分值由这里算（KN-08），哈希覆盖除批准与执行状态以外的全部内容（P1）。

use std::collections::BTreeSet;

use fuheng_api::{
    actions::{Registry, approval_rank, risk_rank},
    plan::{
        Actor, Approval, Change, Cost, Impact, ObjectRef, PlanStatus, Precondition, Risk, Rollback, Scope, SnapshotItem, SnapshotRef, Step,
        Usage,
    },
};
use serde_json::{Value, json};

/// 一项变更
#[derive(Clone, Debug)]
pub struct Item {
    pub kind: String,
    pub name: String,
    pub project: Option<String>,
    pub env: Option<String>,
    /// create、update、delete
    pub op: &'static str,
    /// 要写入的对象（create、update）
    pub desired: Option<Value>,
    /// 服务端补上默认值之后的样子，用于和现有对象比较
    pub normalized: Option<Value>,
    /// 集群里现有的对象
    pub previous: Option<Value>,
    /// 计划生成时查到的、人需要知道的影响（如删除时仍依赖它的对象）
    pub notes: Vec<String>,
    /// 租户级对象（如凭证）的改动会波及的环境：(环境, 在用的对象)。审批按其中最严的环境判定
    pub reaches: Vec<(String, String)>,
}

impl Item {
    pub fn object_ref(&self) -> ObjectRef {
        ObjectRef { kind: self.kind.clone(), name: self.name.clone(), project: self.project.clone() }
    }
    pub fn spec(&self) -> Value {
        self.normalized.as_ref().or(self.desired.as_ref()).or(self.previous.as_ref()).map(|o| o["spec"].clone()).unwrap_or(Value::Null)
    }
}

/// Policy 里的一条审批规则
#[derive(Clone, Debug)]
pub struct ApprovalRule {
    pub action_class: String,
    pub env: Option<String>,
    pub require: String,
}

pub struct Inputs<'a> {
    pub registry: &'a Registry,
    pub id: String,
    pub tenant: String,
    pub env: Option<String>,
    pub created_by: Actor,
    pub now: String,
    pub expires_at: String,
    pub rules: Vec<ApprovalRule>,
    /// 时间窗内已自动执行的动作的累计分值
    pub recent_auto_score: i64,
    pub rollback_of: Option<String>,
    pub desired: Vec<Value>,
    pub delete: Value,
}

/// 变更的执行顺序：先凭证、再数据、再其他、再应用、最后入口；删除反过来，先删入口和应用
pub fn order(items: &mut [Item]) {
    let rank = |i: &Item| {
        let k = match i.kind.as_str() {
            "Credential" => 0,
            "Data" => 1,
            "App" => 3,
            "Route" => 4,
            _ => 2,
        };
        if i.op == "delete" { (0, 4 - k) } else { (1, k) }
    };
    items.sort_by_key(|i| (rank(i), i.name.clone()));
}

/// 实际生效的审批方式（KN-06）：类别为 policy 时，有匹配的 Policy 规则取规则，否则取环境默认；
/// 类别为 auto 或 human 时，Policy 只能收紧
pub fn effective_approval(reg: &Registry, class_id: &str, class_approval: &str, env: &str, rules: &[ApprovalRule]) -> String {
    let resolve = |r: &str| if r == "policy" { reg.policy_default(env) } else { r.to_string() };
    let matching: Vec<String> = rules
        .iter()
        .filter(|r| r.action_class == class_id && r.env.as_deref().is_none_or(|e| e == env))
        .map(|r| resolve(&r.require))
        .collect();
    let strictest = matching.iter().max_by_key(|m| approval_rank(m)).cloned();
    match class_approval {
        "policy" => strictest.unwrap_or_else(|| reg.policy_default(env)),
        base => {
            let base = base.to_string();
            match strictest {
                Some(s) if approval_rank(&s) > approval_rank(&base) => s,
                _ => base,
            }
        }
    }
}

/// 字段值的简短写法：字符串不加引号，其余用紧凑的 JSON；过长时截断
fn show_value(v: Option<&Value>) -> String {
    const MAX: usize = 300;
    let s = match v {
        None | Some(Value::Null) => "（无）".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    if s.chars().count() > MAX { format!("{}…", s.chars().take(MAX).collect::<String>()) } else { s }
}

/// 逐字段的差异（叶子路径，如 source.image），数组整体比较。审批页据此列出"从什么改成什么"
fn field_diff(prev: &Value, new: &Value, path: &str, out: &mut Vec<(String, Option<Value>, Option<Value>)>) {
    match (prev, new) {
        (Value::Object(a), Value::Object(b)) => {
            let keys: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
            for k in keys {
                let p = if path.is_empty() { k.clone() } else { format!("{path}.{k}") };
                match (a.get(k), b.get(k)) {
                    (Some(x), Some(y)) if x == y => {}
                    (Some(x), Some(y)) => field_diff(x, y, &p, out),
                    (x, y) => out.push((p, x.cloned(), y.cloned())),
                }
            }
        }
        (a, b) if a != b => out.push((path.to_string(), Some(a.clone()), Some(b.clone()))),
        _ => {}
    }
}

/// 镜像标签里的版本号（1.27-alpine → [1, 27]）；不是数字开头的标签返回空
fn tag_version(image: &str) -> Vec<u64> {
    let image = image.split('@').next().unwrap_or(image);
    let Some((_, tag)) = image.rsplit_once(':') else { return Vec::new() };
    if tag.contains('/') {
        return Vec::new();
    }
    tag.split(|c: char| !c.is_ascii_digit() && c != '.').next().unwrap_or("").split('.').map_while(|p| p.parse::<u64>().ok()).collect()
}

fn lower(a: &[u64], b: &[u64]) -> bool {
    !a.is_empty() && !b.is_empty() && b < a
}

/// 需要人特别留意的变化：降级、换实例、去掉加密、可能中断服务、放宽审批等
fn warnings(kind: &str, prev: &Value, new: &Value) -> Vec<String> {
    let mut w = Vec::new();
    let s = |v: &Value, p: &str| v.pointer(p).and_then(Value::as_str).map(String::from);
    match kind {
        "App" => {
            if let (Some(a), Some(b)) = (s(prev, "/source/image"), s(new, "/source/image"))
                && lower(&tag_version(&a), &tag_version(&b))
            {
                w.push(format!("镜像版本降低（{a} → {b}）"));
            }
            let min = new.pointer("/replicas/min").and_then(Value::as_i64);
            if min == Some(0) && new.pointer("/scaleToZero").is_none_or(|z| z == &Value::Bool(false)) {
                w.push("副本下限为 0 且没有开启缩容到零：应用可能被缩到 0 个副本，服务将中断".into());
            }
            if prev.get("source").and_then(|x| x.get("command")) != new.get("source").and_then(|x| x.get("command")) && !prev.is_null() {
                w.push("启动命令变了：平台看不懂命令内容，请核对新命令不会破坏数据".into());
            }
            if prev.get("init") != new.get("init") && new.get("init").is_some() {
                w.push("初始化任务变了：平台看不懂命令内容，请核对不会破坏数据".into());
            }
        }
        "Data" => {
            for f in ["instance", "protocol", "model"] {
                if !prev.is_null() && prev.get(f) != new.get(f) {
                    w.push(format!("{f} 变了：会新建一个实例并让应用改连它，现有数据不会自动迁移"));
                }
            }
            if let (Some(a), Some(b)) = (s(prev, "/engine/version"), s(new, "/engine/version"))
                && lower(&tag_version(&format!("x:{a}")), &tag_version(&format!("x:{b}")))
            {
                w.push(format!("引擎版本降低（{a} → {b}）：现有数据目录可能无法被旧版本读取"));
            }
            let rank = |c: Option<String>| match c.as_deref() {
                Some("public") => 0,
                Some("internal") => 1,
                Some("confidential") => 2,
                Some("personal") => 3,
                _ => 1,
            };
            if !prev.is_null() && rank(s(new, "/data_class")) < rank(s(prev, "/data_class")) {
                w.push("数据分级降低：日志、诊断信息的脱敏和模型路由会随之放宽".into());
            }
        }
        "Route" => {
            if s(new, "/http/tls/mode").as_deref() == Some("none") && s(prev, "/http/tls/mode").as_deref() != Some("none") {
                w.push("入口将以明文 HTTP 对外，不再加密".into());
            }
        }
        "Policy" => {
            if s(new, "/type").as_deref() == Some("network") {
                w.push("网络放行规则：请核对放行范围（未写 project、ports 时是整个租户、全部端口，包括租户里的共用数据库）".into());
            }
            if s(new, "/type").as_deref() == Some("quota") && !prev.is_null() {
                w.push("配额变化：见上面的新旧值".into());
            }
        }
        _ => {}
    }
    w
}

fn op_zh(op: &str) -> &'static str {
    match op {
        "create" => "新建",
        "update" => "修改",
        _ => "删除",
    }
}

fn summary(i: &Item) -> String {
    let base = match i.op {
        "create" => {
            let mut s = format!("新建 {} {}", i.kind, i.name);
            let w = warnings(&i.kind, &Value::Null, &i.spec());
            if !w.is_empty() {
                s.push_str(&format!("。⚠ {}", w.join("；⚠ ")));
            }
            s
        }
        "update" => {
            let prev = i.previous.as_ref().map(|p| p["spec"].clone()).unwrap_or_default();
            let new = i.spec();
            let mut d = Vec::new();
            field_diff(&prev, &new, "", &mut d);
            let detail = if d.is_empty() {
                "元数据".into()
            } else {
                d.iter()
                    .map(|(p, a, b)| format!("{p} 由 {} 改为 {}", show_value(a.as_ref()), show_value(b.as_ref())))
                    .collect::<Vec<_>>()
                    .join("；")
            };
            let mut s = format!("修改 {} {}：{detail}", i.kind, i.name);
            let w = warnings(&i.kind, &prev, &new);
            if !w.is_empty() {
                s.push_str(&format!("。⚠ {}", w.join("；⚠ ")));
            }
            s
        }
        _ if i.kind == "Data" => format!("删除 Data {}（释放实例，保留数据）", i.name),
        _ if i.kind == "Credential" => format!("删除 Credential {}（不可回滚：密钥值删除后无法恢复）", i.name),
        _ => format!("删除 {} {}", i.kind, i.name),
    };
    if i.notes.is_empty() { base } else { format!("{base}。⚠ {}", i.notes.join("；⚠ ")) }
}

/// 解析 CPU（"2"、"0.5"、"500m"）为核数
fn cores(s: &str) -> f64 {
    s.strip_suffix('m').map(|m| m.parse::<f64>().unwrap_or(0.0) / 1000.0).unwrap_or_else(|| s.parse().unwrap_or(0.0))
}

/// 解析内存（"512Mi"、"2Gi"）为 GB
fn gigabytes(s: &str) -> f64 {
    if let Some(m) = s.strip_suffix("Mi") {
        m.parse::<f64>().unwrap_or(0.0) / 1024.0
    } else if let Some(g) = s.strip_suffix("Gi") {
        g.parse().unwrap_or(0.0)
    } else {
        0.0
    }
}

/// 每月的 CPU 核秒和内存 GB 小时：按资源请求乘副本下限估算
fn monthly(obj: Option<&Value>) -> (f64, f64) {
    let Some(o) = obj else { return (0.0, 0.0) };
    let spec = &o["spec"];
    let replicas = spec["replicas"]["min"].as_f64().unwrap_or(1.0).max(1.0);
    let cpu = spec["resources"]["cpu"].as_str().map(cores).unwrap_or(0.0);
    let mem = spec["resources"]["memory"].as_str().map(gigabytes).unwrap_or(0.0);
    (cpu * replicas * 30.0 * 86400.0, mem * replicas * 30.0 * 24.0)
}

pub fn hash_of(status: &PlanStatus, desired: &[Value], delete: &Value) -> String {
    use sha2::{Digest, Sha256};
    let mut v = serde_json::to_value(status).unwrap_or_default();
    if let Some(o) = v.as_object_mut() {
        for k in ["approval", "status", "hash", "message", "observedGeneration", "rollbackPlan", "stepStartedAt", "snapshot"] {
            o.remove(k);
        }
        if let Some(steps) = o.get_mut("steps").and_then(Value::as_array_mut) {
            for s in steps {
                if let Some(s) = s.as_object_mut() {
                    s.remove("status");
                }
            }
        }
    }
    // serde_json 的对象按键排序，序列化结果稳定
    let body = json!({ "plan": v, "desired": desired, "delete": delete });
    let digest = Sha256::digest(body.to_string().as_bytes());
    format!("sha256:{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>())
}

pub fn assemble(inp: &Inputs, items: &[Item]) -> PlanStatus {
    let reg = inp.registry;
    let approval_env = inp.env.clone().unwrap_or_else(|| reg.envless_plan_env.clone());
    let mut steps = Vec::new();
    let mut changes = Vec::new();
    let mut mode = "auto".to_string();
    let mut risk = "low".to_string();
    let mut score = inp.recent_auto_score;
    let mut irreversible = false;
    let mut downtime = BTreeSet::new();
    let mut attention = Vec::new();
    let mut must_human: Vec<String> = Vec::new();
    // 删除时可能有数据的 Data（契约 always_human、P10；M1 评审 G-03）
    let mut may_hold_data: Vec<String> = Vec::new();
    // 改可能有数据的库的引擎版本（契约 always_human 带 field 的一条、KN-21；H3 第 9 轮 A3）
    let mut engine_changed: Vec<String> = Vec::new();
    let mut reached: Vec<String> = Vec::new();
    let (mut cpu, mut mem) = (0.0, 0.0);

    for (n, i) in items.iter().enumerate() {
        let prev_spec = i.previous.as_ref().map(|o| o["spec"].clone());
        let class = reg.class_for_change(&i.kind, i.op, prev_spec.as_ref(), &i.spec());
        let mut eff = effective_approval(reg, &class.id, &class.approval, &approval_env, &inp.rules);
        // 租户级对象被别的环境在用：按那些环境里最严的判定，不能借计划自己的环境放行
        for (env, who) in i.reaches.iter().filter(|(e, _)| *e != approval_env) {
            let other = effective_approval(reg, &class.id, &class.approval, env, &inp.rules);
            if approval_rank(&other) > approval_rank(&eff) {
                eff = other;
                reached.push(format!("{} {} 被 {env} 环境的 {who}使用，按 {env} 环境判定", i.kind, i.name));
            }
        }
        // 计划的审批方式取各步骤中最严的；全部为 auto 时，类别里有 policy 则记为 policy（由策略放行）
        let step_mode = if eff == "auto" && class.approval == "policy" { "policy".to_string() } else { eff };
        if approval_rank(&step_mode) > approval_rank(&mode) {
            mode = step_mode;
        }
        if risk_rank(&class.risk_level) > risk_rank(&risk) {
            risk = class.risk_level.clone();
        }
        // 开发环境里的新建不计入累计（契约 cumulative.exempt，P8）
        if !reg.cumulative.exempt(inp.env.as_deref(), i.op) {
            score += reg.weight(&class.risk_level);
        }
        irreversible |= class.reversibility != "reversible";
        let id = format!("s{}", n + 1);
        steps.push(Step {
            idempotency_key: format!("{}/{id}/apply", inp.id),
            after: if n == 0 { vec![] } else { vec![format!("s{n}")] },
            id,
            action_class: class.id.clone(),
            object: i.object_ref(),
            status: "pending".into(),
        });
        // 删除 Data、改有数据的库的引擎版本（KN-21）：只有内核能确认它从未创建过实例时才按原有规则判定，
        // 否则不论环境、策略都须人确认
        let spec = i.spec();
        let watched = i.kind == "Data"
            && (i.op == "delete"
                || reg.always_human_fields(&i.kind, i.op).iter().any(|f| fuheng_api::actions::field_changed(prev_spec.as_ref(), &spec, f)));
        let confirmed_empty = watched.then(|| i.previous.as_ref().is_some_and(crate::data::never_provisioned));
        if reg.always_human(&class.id, &i.kind, i.op, prev_spec.as_ref(), &spec, confirmed_empty == Some(true)) {
            if i.op == "delete" {
                may_hold_data.push(format!("Data {}", i.name));
            } else {
                engine_changed.push(format!("Data {}", i.name));
            }
        }
        if i.kind == "Data" && i.op == "update" && moves_data(i) {
            must_human.push(format!("Data {}", i.name));
        }
        let sm = summary(i);
        if let Some((_, w)) = sm.split_once("⚠") {
            attention.push(format!(
                "{}（{} {} {}）：⚠{w}",
                steps.last().map(|s: &Step| s.id.clone()).unwrap_or_default(),
                op_zh(i.op),
                i.kind,
                i.name
            ));
        }
        changes.push(Change { object: i.object_ref(), op: i.op.into(), summary: sm, confirmed_empty: confirmed_empty.filter(|e| *e) });
        if i.kind == "App" && i.spec().pointer("/replicas/min").and_then(Value::as_i64) == Some(0) {
            downtime.insert("副本下限为 0，服务可能中断");
        }
        match (i.kind.as_str(), i.op) {
            ("App", "update") => downtime.insert("应用滚动更新，正常情况下无中断"),
            ("App", "delete") => downtime.insert("被删除的应用停止服务"),
            ("Data", "update") => downtime.insert("数据库可能短暂中断"),
            ("Data", "delete") => downtime.insert("被删除的数据对象停止服务，数据保留"),
            _ => false,
        };
        let (c1, m1) = monthly(i.normalized.as_ref().or(i.desired.as_ref()).filter(|_| i.op != "delete"));
        let (c0, m0) = monthly(i.previous.as_ref());
        cpu += c1 - c0;
        mem += m1 - m0;
    }

    let escalated = score >= reg.cumulative.escalate_at;
    if escalated || irreversible || !must_human.is_empty() || !may_hold_data.is_empty() || !engine_changed.is_empty() {
        mode = "human".into();
    }
    let mut usage = Vec::new();
    if cpu != 0.0 {
        usage.push(Usage { item: "cpu_core_seconds".into(), quantity: cpu.round(), per: "month".into() });
    }
    if mem != 0.0 {
        usage.push(Usage { item: "memory_gb_hours".into(), quantity: (mem * 100.0).round() / 100.0, per: "month".into() });
    }
    let snapshot = items
        .iter()
        .map(|i| SnapshotItem {
            object: SnapshotRef { kind: i.kind.clone(), name: i.name.clone(), project: i.project.clone(), env: i.env.clone() },
            previous: i.previous.as_ref().map(fuheng_api::describe::to_description),
        })
        .collect();
    let preconditions = items
        .iter()
        .map(|i| Precondition {
            kind: "object_version".into(),
            object: i.object_ref(),
            // 用 generation 而不是 resourceVersion：后者在每次写状态时都会变
            expected: i
                .previous
                .as_ref()
                .and_then(|p| p["metadata"]["generation"].as_i64())
                .map(|g| g.to_string())
                .unwrap_or_else(|| "absent".into()),
        })
        .collect();

    let mut st = PlanStatus {
        id: Some(inp.id.clone()),
        scope: Some(Scope { tenant: inp.tenant.clone(), project: items.iter().find_map(|i| i.project.clone()), env: inp.env.clone() }),
        created_at: Some(inp.now.clone()),
        expires_at: Some(inp.expires_at.clone()),
        created_by: Some(inp.created_by.clone()),
        preconditions,
        changes,
        steps,
        impact: Some(Impact {
            objects: items.iter().map(Item::object_ref).collect(),
            downtime: if downtime.is_empty() { "无".into() } else { downtime.into_iter().collect::<Vec<_>>().join("；") },
            // 需要人特别留意的变化集中列在这里，审批页放在变更清单前面，不会淹没在大量无害改动里
            notes: (!attention.is_empty()).then(|| attention.join("\n")),
        }),
        cost: Some(Cost {
            priced: false,
            usage_delta: usage,
            basis: Some("按描述中的资源请求乘副本下限估算；共用的数据库集群不计入；尚无价目表，只给用量".into()),
        }),
        risk: Some(Risk { level: risk, cumulative_score: score, escalated }),
        rollback: Some(Rollback {
            method: "reverse_plan".into(),
            note: Some("执行前记录各对象的上一版描述；任一步骤失败时，自动生成回滚计划按原样恢复，新建的对象随之删除（凭证保留）".into()),
        }),
        approval: Some(Approval { mode: mode.clone(), ..Default::default() }),
        rollback_of: inp.rollback_of.clone(),
        snapshot,
        ..Default::default()
    };
    let hash = hash_of(&st, &inp.desired, &inp.delete);
    st.hash = Some(hash.clone());
    // 回滚恢复的是已经批准过的上一版，由内核直接放行（含不可逆类别时仍须人确认；契约 P9）
    let auto_ok = mode != "human" || (inp.rollback_of.is_some() && !irreversible);
    if auto_ok {
        st.approval = Some(Approval {
            mode: if inp.rollback_of.is_some() { "auto".into() } else { mode },
            approved_by: Some(Actor {
                kind: "system".into(),
                id: if inp.rollback_of.is_some() { "rollback" } else { "policy" }.into(),
                on_behalf_of: None,
            }),
            approved_at: Some(inp.now.clone()),
            approved_hash: Some(hash),
        });
        st.status = Some("approved".into());
    } else {
        st.status = Some("pending_approval".into());
        let mut why = reached.clone();
        if !must_human.is_empty() {
            why.push(format!("{} 会换到新实例、现有数据不会迁移，不论环境和策略都需人确认", must_human.join("、")));
        }
        if !may_hold_data.is_empty() {
            why.push(format!("要删除的 {} 里可能有数据，不论环境和策略都需人确认", may_hold_data.join("、")));
        }
        if !engine_changed.is_empty() {
            why.push(format!(
                "{} 要换引擎版本，里面可能有数据，数据目录换版本通常不可逆，不论环境和策略都需人确认",
                engine_changed.join("、")
            ));
        }
        if escalated {
            why.push(format!("累计分值 {score} 达到阈值 {}，需人确认（KN-08）", reg.cumulative.escalate_at));
        }
        if !why.is_empty() {
            st.message = Some(why.join("；"));
        }
    }
    st
}

/// Data 的修改会让应用改连一个新实例（现有数据不随之迁移）：实例类型、协议、模型或引擎版本变了
fn moves_data(i: &Item) -> bool {
    let prev = i.previous.as_ref().map(|p| p["spec"].clone()).unwrap_or_default();
    if prev.is_null() {
        return false;
    }
    let new = i.spec();
    // 实际落点：写了 instance: dedicated 或指定了引擎即独占实例，否则在共用实例里
    let dedicated =
        |s: &Value| s.get("instance").and_then(Value::as_str) == Some("dedicated") || s.get("engine").is_some_and(|e| !e.is_null());
    dedicated(&prev) != dedicated(&new) || prev.get("protocol") != new.get("protocol") || prev.get("model") != new.get("model")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(kind: &str, op: &'static str, prev: Option<Value>, new: Option<Value>) -> Item {
        Item {
            kind: kind.into(),
            name: "x".into(),
            project: Some("shop".into()),
            env: Some("dev".into()),
            op,
            desired: new,
            normalized: None,
            previous: prev,
            notes: Vec::new(),
            reaches: Vec::new(),
        }
    }

    fn inputs<'a>(reg: &'a Registry, env: Option<&str>, rules: Vec<ApprovalRule>, recent: i64) -> Inputs<'a> {
        Inputs {
            registry: reg,
            id: "plan-abc12345".into(),
            tenant: "acme".into(),
            env: env.map(String::from),
            created_by: Actor { kind: "human".into(), id: "alice".into(), on_behalf_of: None },
            now: "2026-12-01T00:00:00Z".into(),
            expires_at: "2026-12-02T00:00:00Z".into(),
            rules,
            recent_auto_score: recent,
            rollback_of: None,
            desired: vec![],
            delete: Value::Null,
        }
    }

    fn app(image: &str) -> Value {
        json!({ "kind": "App", "metadata": { "name": "x", "generation": 7, "labels": { "fuheng.dev/tenant": "acme" } },
                "spec": { "source": { "type": "image", "image": image }, "resources": { "cpu": "500m", "memory": "512Mi" }, "replicas": { "min": 2, "max": 3 } } })
    }

    #[test]
    fn dev_deploy_is_auto_approved_by_policy() {
        let reg = Registry::load();
        let st = assemble(&inputs(&reg, Some("dev"), vec![], 0), &[item("App", "create", None, Some(app("a")))]);
        assert_eq!(st.status.as_deref(), Some("approved"));
        let a = st.approval.unwrap();
        assert_eq!(a.mode, "policy");
        assert_eq!(a.approved_by.unwrap().kind, "system");
        assert_eq!(a.approved_hash, st.hash);
        assert_eq!(st.steps[0].action_class, "app.deploy");
        assert_eq!(st.preconditions[0].expected, "absent");
        let st2 = assemble(&inputs(&reg, Some("dev"), vec![], 0), &[item("App", "update", Some(app("a")), Some(app("b")))]);
        assert_eq!(st2.preconditions[0].expected, "7", "前提记的是 generation");
        // 2 副本 × 0.5 核 × 30 天
        assert_eq!(st.cost.unwrap().usage_delta[0].quantity, 2592000.0);
    }

    #[test]
    fn prod_needs_human_and_policy_can_tighten_dev() {
        let reg = Registry::load();
        let st = assemble(&inputs(&reg, Some("prod"), vec![], 0), &[item("App", "update", Some(app("a")), Some(app("b")))]);
        assert_eq!(st.status.as_deref(), Some("pending_approval"));
        assert!(st.changes[0].summary.contains("source"), "{}", st.changes[0].summary);
        let rule = ApprovalRule { action_class: "app.deploy".into(), env: Some("dev".into()), require: "human".into() };
        let st = assemble(&inputs(&reg, Some("dev"), vec![rule], 0), &[item("App", "update", Some(app("a")), Some(app("b")))]);
        assert_eq!(st.approval.unwrap().mode, "human");
    }

    #[test]
    fn envless_plan_is_judged_as_prod() {
        let reg = Registry::load();
        let mut i = item("Credential", "create", None, Some(json!({ "spec": {} })));
        i.project = None;
        i.env = None;
        assert_eq!(assemble(&inputs(&reg, None, vec![], 0), &[i]).status.as_deref(), Some("pending_approval"));
    }

    #[test]
    fn cumulative_score_escalates() {
        let reg = Registry::load();
        let items: Vec<Item> = (0..2).map(|_| item("App", "update", Some(app("a")), Some(app("b")))).collect();
        let st = assemble(&inputs(&reg, Some("dev"), vec![], 6), &items);
        let r = st.risk.unwrap();
        assert_eq!(r.cumulative_score, 12);
        assert!(r.escalated);
        assert_eq!(st.status.as_deref(), Some("pending_approval"));
    }

    #[test]
    fn dev_creates_do_not_accumulate() {
        let reg = Registry::load();
        // 开发环境第一次部署示例应用：4 项新建，不因累计升级
        let items: Vec<Item> =
            ["Data", "Data", "App", "Route"].iter().map(|k| item(k, "create", None, Some(json!({ "spec": {} })))).collect();
        let st = assemble(&inputs(&reg, Some("dev"), vec![], 0), &items);
        assert_eq!(st.risk.as_ref().unwrap().cumulative_score, 0);
        assert_eq!(st.status.as_deref(), Some("approved"), "{:?}", st.message);
        // 修改照常计分，累计到阈值照常升级
        let st = assemble(&inputs(&reg, Some("dev"), vec![], 9), &[item("App", "update", Some(app("a")), Some(app("b")))]);
        assert!(st.risk.unwrap().escalated);
        // 生产环境的新建照常计分，并且要人确认
        let mut i = item("App", "create", None, Some(app("a")));
        i.env = Some("prod".into());
        let st = assemble(&inputs(&reg, Some("prod"), vec![], 0), &[i]);
        assert_eq!(st.risk.unwrap().cumulative_score, 3);
        assert_eq!(st.status.as_deref(), Some("pending_approval"));
        // 租户策略仍可要求开发环境的新建由人确认
        let rule = ApprovalRule { action_class: "app.deploy".into(), env: Some("dev".into()), require: "human".into() };
        let st = assemble(&inputs(&reg, Some("dev"), vec![rule], 0), &[item("App", "create", None, Some(app("a")))]);
        assert_eq!(st.status.as_deref(), Some("pending_approval"));
    }

    #[test]
    fn irreversible_step_needs_human_even_in_rollback() {
        let reg = Registry::load();
        let mut inp = inputs(&reg, Some("dev"), vec![], 0);
        inp.rollback_of = Some("plan-x".into());
        let mut del = item("Credential", "delete", Some(json!({ "spec": {} })), None);
        del.env = None;
        assert_eq!(assemble(&inp, &[del]).status.as_deref(), Some("pending_approval"));
        let st = assemble(&inp, &[item("App", "update", Some(app("b")), Some(app("a")))]);
        assert_eq!(st.status.as_deref(), Some("approved"));
        assert_eq!(st.approval.unwrap().approved_by.unwrap().id, "rollback");
    }

    #[test]
    fn moving_data_to_new_instance_needs_human_in_dev() {
        let reg = Registry::load();
        let inp = inputs(&reg, Some("dev"), vec![], 0);
        let d = |inst: Option<&str>| {
            let mut s = json!({ "model": "relational", "protocol": "postgres", "data_class": "internal" });
            if let Some(i) = inst {
                s["instance"] = json!(i);
            }
            json!({ "spec": s })
        };
        let st = assemble(&inp, &[item("Data", "update", Some(d(None)), Some(d(Some("dedicated"))))]);
        assert_eq!(st.status.as_deref(), Some("pending_approval"));
        assert!(st.message.unwrap_or_default().contains("不会迁移"));
        // 没写 instance 与写 shared 落点相同，不算换实例
        let st = assemble(&inp, &[item("Data", "update", Some(d(None)), Some(d(Some("shared"))))]);
        assert!(!st.message.unwrap_or_default().contains("不会迁移"));
    }

    /// H3 第 9 轮 A3：开发环境里给有数据的库降引擎版本，被策略自动放行（KN-21）
    #[test]
    fn changing_engine_version_of_data_that_may_hold_data_needs_human_in_any_env() {
        let reg = Registry::load();
        let spec = |v: &str| json!({ "model": "relational", "protocol": "postgres", "data_class": "internal", "engine": { "name": "postgres", "version": v } });
        let obj = |v: &str, used: bool| {
            if used {
                json!({ "metadata": { "name": "reports-db", "generation": 1, "annotations": { "fuheng.dev/applied": "g1-c1" } },
                        "spec": spec(v), "status": { "phase": "Running", "provider": "pg", "instanceId": "d-1" } })
            } else {
                json!({ "metadata": { "name": "reports-db", "generation": 1 }, "spec": spec(v), "status": { "phase": "Unsupported" } })
            }
        };
        for env in ["dev", "preview", "prod"] {
            for to in ["15", "18"] {
                let mut it = item("Data", "update", Some(obj("17", true)), Some(json!({ "spec": spec(to) })));
                it.env = Some(env.into());
                let st = assemble(&inputs(&reg, Some(env), vec![], 0), &[it]);
                assert_eq!(st.status.as_deref(), Some("pending_approval"), "{env} 17 → {to}");
                assert_eq!(st.approval.as_ref().unwrap().mode, "human");
                assert!(st.message.unwrap_or_default().contains("换引擎版本"));
            }
        }
        // 租户策略写了自动放行也不行
        let rule = ApprovalRule { action_class: "data.update".into(), env: Some("dev".into()), require: "auto".into() };
        let st = assemble(
            &inputs(&reg, Some("dev"), vec![rule], 0),
            &[item("Data", "update", Some(obj("17", true)), Some(json!({ "spec": spec("15") })))],
        );
        assert_eq!(st.status.as_deref(), Some("pending_approval"));
        // 从未创建过实例：按原有规则，开发环境由策略放行
        let st = assemble(
            &inputs(&reg, Some("dev"), vec![], 0),
            &[item("Data", "update", Some(obj("17", false)), Some(json!({ "spec": spec("15") })))],
        );
        assert_eq!(st.status.as_deref(), Some("approved"), "{:?}", st.message);
        assert_eq!(st.changes[0].confirmed_empty, Some(true));
        // 不改引擎版本的修改照旧
        let st = assemble(
            &inputs(&reg, Some("dev"), vec![], 0),
            &[item("Data", "update", Some(obj("17", true)), Some(json!({ "spec": spec("17") })))],
        );
        assert!(!st.message.unwrap_or_default().contains("换引擎版本"));
    }

    /// M1 评审 G-03：H3 第 5 轮 J3 在开发环境里先去掉依赖、再删数据库，未经人确认就执行了
    #[test]
    fn deleting_data_that_may_hold_data_needs_human_in_any_env() {
        let reg = Registry::load();
        let spec = json!({ "model": "relational", "protocol": "postgres", "data_class": "internal" });
        let used = json!({ "metadata": { "name": "x", "generation": 1, "annotations": { "fuheng.dev/applied": "g1-c1" } },
                           "spec": spec, "status": { "phase": "Running", "provider": "pg", "instanceId": "d-1" } });
        let unborn = json!({ "metadata": { "name": "x", "generation": 1 },
                             "spec": spec, "status": { "phase": "Unsupported", "instanceId": "d-1" } });
        for env in ["dev", "preview", "prod"] {
            let mut del = item("Data", "delete", Some(used.clone()), None);
            del.env = Some(env.into());
            let mut dep = item("App", "update", Some(app("a")), Some(app("b")));
            dep.env = Some(env.into());
            let st = assemble(&inputs(&reg, Some(env), vec![], 0), &[dep, del]);
            assert_eq!(st.status.as_deref(), Some("pending_approval"), "{env}");
            assert_eq!(st.approval.as_ref().unwrap().mode, "human");
            assert!(st.message.unwrap_or_default().contains("可能有数据"));
            assert_eq!(st.changes[1].confirmed_empty, None, "未确认为空时不写");
        }
        // 租户策略写了自动放行也不行
        let rule = ApprovalRule { action_class: "data.release".into(), env: Some("dev".into()), require: "auto".into() };
        let st = assemble(&inputs(&reg, Some("dev"), vec![rule], 0), &[item("Data", "delete", Some(used.clone()), None)]);
        assert_eq!(st.status.as_deref(), Some("pending_approval"));
        // 没有状态、读不出来的对象按有数据处理
        let st = assemble(&inputs(&reg, Some("dev"), vec![], 0), &[item("Data", "delete", Some(Value::Null), None)]);
        assert_eq!(st.status.as_deref(), Some("pending_approval"));
        // 从未交给能力包的 Data 确认为空：按原有规则，开发环境由策略放行，并在计划里记下确认结果
        let st = assemble(&inputs(&reg, Some("dev"), vec![], 0), &[item("Data", "delete", Some(unborn.clone()), None)]);
        assert_eq!(st.status.as_deref(), Some("approved"), "{:?}", st.message);
        assert_eq!(st.changes[0].confirmed_empty, Some(true));
        // 确认为空也照常受生产环境默认约束
        let mut del = item("Data", "delete", Some(unborn), None);
        del.env = Some("prod".into());
        assert_eq!(assemble(&inputs(&reg, Some("prod"), vec![], 0), &[del]).status.as_deref(), Some("pending_approval"));
        // 与 2026-12-06 的放宽不冲突：删除照常计入累计分值
        let st = assemble(&inputs(&reg, Some("dev"), vec![], 0), &[item("Data", "delete", Some(used), None)]);
        assert_eq!(st.risk.unwrap().cumulative_score, 3);
    }

    #[test]
    fn tenant_object_used_in_prod_is_judged_as_prod() {
        let reg = Registry::load();
        let inp = inputs(&reg, Some("dev"), vec![], 0);
        let cred = |v: i64| json!({ "spec": { "generate": true, "version": v } });
        let mut rot = item("Credential", "update", Some(cred(1)), Some(cred(2)));
        rot.project = None;
        rot.env = None;
        // 只有开发环境在用：按开发环境自动放行
        rot.reaches = vec![("dev".into(), "App guestbook（board/dev）".into())];
        let st = assemble(&inp, std::slice::from_ref(&rot));
        assert_eq!(st.status.as_deref(), Some("approved"));
        // 生产也在用：按生产判定，需人确认，并写明原因
        rot.reaches.push(("prod".into(), "App web（shop/prod）".into()));
        let st = assemble(&inp, &[rot]);
        assert_eq!(st.status.as_deref(), Some("pending_approval"));
        let m = st.message.unwrap_or_default();
        assert!(m.contains("被 prod 环境的 App web（shop/prod）使用"), "{m}");
    }

    #[test]
    fn hash_ignores_approval_and_progress() {
        let reg = Registry::load();
        let st = assemble(&inputs(&reg, Some("prod"), vec![], 0), &[item("App", "create", None, Some(app("a")))]);
        let mut moved = st.clone();
        moved.status = Some("executing".into());
        moved.steps[0].status = "running".into();
        moved.approval = None;
        assert_eq!(hash_of(&moved, &[], &Value::Null), st.hash.clone().unwrap());
        let mut tampered = st.clone();
        tampered.changes[0].summary = "别的".into();
        assert_ne!(hash_of(&tampered, &[], &Value::Null), st.hash.unwrap());
    }

    #[test]
    fn ordering() {
        let mut items = vec![
            item("App", "create", None, None),
            item("Credential", "create", None, None),
            item("Data", "delete", None, None),
            item("Data", "create", None, None),
            item("App", "delete", None, None),
        ];
        order(&mut items);
        let seq: Vec<String> = items.iter().map(|i| format!("{}:{}", i.op, i.kind)).collect();
        assert_eq!(seq, ["delete:App", "delete:Data", "create:Credential", "create:Data", "create:App"]);
    }
}
