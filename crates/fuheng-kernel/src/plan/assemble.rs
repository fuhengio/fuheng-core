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

fn changed_fields(prev: &Value, new: &Value) -> Vec<String> {
    let keys: BTreeSet<&String> = prev.as_object().into_iter().chain(new.as_object()).flat_map(|o| o.keys()).collect();
    keys.into_iter().filter(|k| prev.get(*k) != new.get(*k)).cloned().collect()
}

fn summary(i: &Item) -> String {
    match i.op {
        "create" => format!("新建 {} {}", i.kind, i.name),
        "update" => {
            let f = changed_fields(&i.previous.as_ref().map(|p| p["spec"].clone()).unwrap_or_default(), &i.spec());
            format!("修改 {} {}：{}", i.kind, i.name, if f.is_empty() { "元数据".into() } else { f.join("、") })
        }
        _ if i.kind == "Data" => format!("删除 Data {}（释放实例，保留数据）", i.name),
        _ => format!("删除 {} {}", i.kind, i.name),
    }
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
    let (mut cpu, mut mem) = (0.0, 0.0);

    for (n, i) in items.iter().enumerate() {
        let class = reg.class_for(&i.kind, i.op, &i.spec());
        let eff = effective_approval(reg, &class.id, &class.approval, &approval_env, &inp.rules);
        // 计划的审批方式取各步骤中最严的；全部为 auto 时，类别里有 policy 则记为 policy（由策略放行）
        let step_mode = if eff == "auto" && class.approval == "policy" { "policy".to_string() } else { eff };
        if approval_rank(&step_mode) > approval_rank(&mode) {
            mode = step_mode;
        }
        if risk_rank(&class.risk_level) > risk_rank(&risk) {
            risk = class.risk_level.clone();
        }
        score += reg.weight(&class.risk_level);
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
        changes.push(Change { object: i.object_ref(), op: i.op.into(), summary: summary(i) });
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
    if escalated || irreversible {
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
            notes: None,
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
    // 回滚恢复的是已经批准过的上一版，由内核直接放行（含不可逆类别时仍须人确认）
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
        if escalated {
            st.message = Some(format!("累计分值 {score} 达到阈值 {}，需人确认（KN-08）", reg.cumulative.escalate_at));
        }
    }
    st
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
        let items: Vec<Item> = (0..2).map(|_| item("App", "create", None, Some(app("a")))).collect();
        let st = assemble(&inputs(&reg, Some("dev"), vec![], 6), &items);
        let r = st.risk.unwrap();
        assert_eq!(r.cumulative_score, 12);
        assert!(r.escalated);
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
