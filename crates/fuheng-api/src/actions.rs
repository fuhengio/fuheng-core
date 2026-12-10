// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 动作类别表，来自契约 registry/action-classes.yaml（编译时打包）。
//! 动作的风险、审批与可回滚性只从这里取（契约 KN-05）。

use std::collections::BTreeMap;

use serde::Deserialize;

const SOURCE: &str = include_str!("../../../contract/registry/action-classes.yaml");

#[derive(Deserialize, Clone, Debug)]
pub struct ActionClass {
    pub id: String,
    pub title: String,
    pub kind: String,
    pub risk_level: String,
    pub plan_required: bool,
    pub approval: String,
    pub reversibility: String,
    /// 不走计划的动作的频率上限（KN-09）
    #[serde(default)]
    pub bounds: Option<Bounds>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Bounds {
    #[serde(default)]
    pub max_per_object_per_hour: Option<u32>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Override {
    pub kind: String,
    pub when: BTreeMap<String, String>,
    pub class: String,
}

/// 某个字段与上一版不同（新建时为写了这个字段）的变更归入的类别，优先于按操作的表
#[derive(Deserialize, Clone, Debug)]
pub struct FieldChange {
    pub kind: String,
    /// 点分路径，如 restore.backup
    pub field: String,
    pub class: String,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Cumulative {
    pub window_minutes: i64,
    pub weights: BTreeMap<String, i64>,
    pub escalate_at: i64,
    /// 不计入累计的步骤：这些环境里的新建（契约 cumulative.exempt）
    #[serde(default)]
    pub exempt: Vec<Exempt>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Exempt {
    pub env: String,
    pub op: String,
}

impl Cumulative {
    /// 某环境里某种变更的步骤是否不计入累计分值
    pub fn exempt(&self, env: Option<&str>, op: &str) -> bool {
        env.is_some_and(|e| self.exempt.iter().any(|x| x.env == e && x.op == op))
    }
}

#[derive(Deserialize, Clone, Debug)]
pub struct Registry {
    pub classes: Vec<ActionClass>,
    pub change_classes: BTreeMap<String, serde_yaml::Value>,
    pub envless_plan_env: String,
    pub policy_default: BTreeMap<String, String>,
    pub cumulative: Cumulative,
    /// 不论环境、Policy 和累计分值都须人确认的步骤（契约 always_human，P10）
    #[serde(default)]
    pub always_human: Vec<AlwaysHuman>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct AlwaysHuman {
    pub class: String,
    pub kind: String,
    pub op: String,
    /// 例外：confirmed_empty 表示内核确认对象里没有数据时按原有规则判定
    #[serde(default)]
    pub unless: Option<String>,
    /// 只对改了这个字段（点分路径，新值与上一版不同）的步骤生效，如 engine.version（KN-21）
    #[serde(default)]
    pub field: Option<String>,
}

/// 审批方式由松到严
pub fn approval_rank(mode: &str) -> u8 {
    match mode {
        "auto" => 0,
        "policy" => 1,
        _ => 2,
    }
}

pub fn risk_rank(level: &str) -> u8 {
    match level {
        "low" => 0,
        "mid" => 1,
        _ => 2,
    }
}

impl Registry {
    pub fn load() -> Self {
        serde_yaml::from_str(SOURCE).expect("契约 action-classes.yaml 无法解析")
    }

    pub fn class(&self, id: &str) -> Option<&ActionClass> {
        self.classes.iter().find(|c| c.id == id)
    }

    /// 对象变更对应的动作类别：先看字段变化（契约 change_classes.field_changes），再按 class_for。
    /// previous 为上一版的 spec，新建时为 None
    pub fn class_for_change(&self, kind: &str, op: &str, previous: Option<&serde_json::Value>, spec: &serde_json::Value) -> &ActionClass {
        let fields: Vec<FieldChange> =
            self.change_classes.get("field_changes").and_then(|v| serde_yaml::from_value(v.clone()).ok()).unwrap_or_default();
        let at = |v: Option<&serde_json::Value>, path: &str| {
            let p = format!("/{}", path.replace('.', "/"));
            v.and_then(|v| v.pointer(&p)).filter(|x| !x.is_null()).cloned()
        };
        let hit = fields.iter().find(|f| {
            f.kind == kind && op != "delete" && {
                let now = at(Some(spec), &f.field);
                now.is_some() && now != at(previous, &f.field)
            }
        });
        match hit.and_then(|f| self.class(&f.class)) {
            Some(c) => c,
            None => self.class_for(kind, op, spec),
        }
    }

    /// 对象变更对应的动作类别。spec 用于判断覆盖规则（如 network 类型的 Policy）
    pub fn class_for(&self, kind: &str, op: &str, spec: &serde_json::Value) -> &ActionClass {
        let overrides: Vec<Override> =
            self.change_classes.get("overrides").and_then(|v| serde_yaml::from_value(v.clone()).ok()).unwrap_or_default();
        let id = overrides
            .iter()
            .find(|o| o.kind == kind && op != "delete" && o.when.iter().all(|(k, v)| spec.get(k).and_then(|x| x.as_str()) == Some(v)))
            .map(|o| o.class.clone())
            .or_else(|| {
                let table = self.change_classes.get(kind).or_else(|| self.change_classes.get("default"))?;
                table.get(op).and_then(|v| v.as_str()).map(String::from)
            })
            .unwrap_or_else(|| "config.update".into());
        self.class(&id).unwrap_or_else(|| self.class("config.update").expect("契约缺少 config.update"))
    }

    /// 类别为 policy 且没有匹配的 Policy 规则时，按环境取默认审批方式
    pub fn policy_default(&self, env: &str) -> String {
        self.policy_default.get(env).cloned().unwrap_or_else(|| "human".into())
    }

    /// 这一步是否必须人确认（契约 always_human，P10）。previous、spec 为上一版和这一版的 spec（新建、删除时 previous 或 spec 可为空），
    /// 用于带 field 的条目；confirmed_empty 为内核对对象是否为空的确认结果
    pub fn always_human(
        &self,
        class: &str,
        kind: &str,
        op: &str,
        previous: Option<&serde_json::Value>,
        spec: &serde_json::Value,
        confirmed_empty: bool,
    ) -> bool {
        self.always_human.iter().any(|a| {
            a.class == class
                && a.kind == kind
                && a.op == op
                && a.field.as_deref().is_none_or(|f| field_changed(previous, spec, f))
                && !(a.unless.as_deref() == Some("confirmed_empty") && confirmed_empty)
        })
    }

    /// 带 field 的 always_human 条目里，有没有一条会被这个字段的变化触发（用于判断要不要确认对象是否为空）
    pub fn always_human_fields(&self, kind: &str, op: &str) -> Vec<String> {
        self.always_human.iter().filter(|a| a.kind == kind && a.op == op).filter_map(|a| a.field.clone()).collect()
    }

    pub fn weight(&self, risk: &str) -> i64 {
        self.cumulative.weights.get(risk).copied().unwrap_or(10)
    }
}

/// 点分路径上的字段在这一版里写了、且与上一版不同（新建时上一版为空）
pub fn field_changed(previous: Option<&serde_json::Value>, spec: &serde_json::Value, path: &str) -> bool {
    let p = format!("/{}", path.replace('.', "/"));
    let at = |v: Option<&serde_json::Value>| v.and_then(|v| v.pointer(&p)).filter(|x| !x.is_null()).cloned();
    let now = at(Some(spec));
    now.is_some() && now != at(previous)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn loads_and_maps_changes() {
        let r = Registry::load();
        assert_eq!(r.class_for("App", "update", &json!({})).id, "app.deploy");
        assert_eq!(r.class_for("Data", "delete", &json!({})).id, "data.release");
        assert_eq!(r.class_for("Credential", "update", &json!({})).id, "secret.rotate");
        assert_eq!(r.class_for("Job", "create", &json!({})).id, "config.update");
        assert_eq!(r.class_for("Policy", "update", &json!({ "type": "network" })).id, "network.policy_change");
        assert_eq!(r.class_for("Policy", "update", &json!({ "type": "approval" })).id, "config.update");
        // 恢复按 restore.backup 的变化判定（D-0003）
        let b = json!({ "restore": { "backup": "b-20261209-120000-0a1b2c3d" } });
        assert_eq!(r.class_for_change("Data", "update", Some(&json!({})), &b).id, "data.restore");
        assert_eq!(r.class_for_change("Data", "create", None, &b).id, "data.restore");
        assert_eq!(r.class_for_change("Data", "update", Some(&b), &b).id, r.class_for("Data", "update", &b).id);
        assert_eq!(r.class_for_change("Data", "delete", Some(&b), &b).id, "data.release");
        assert_eq!(r.policy_default("prod"), "human");
        assert_eq!(r.policy_default("dev"), "auto");
        assert_eq!(r.envless_plan_env, "prod");
        assert!(r.weight("high") >= r.cumulative.escalate_at);
    }

    #[test]
    fn deleting_data_always_needs_human_unless_confirmed_empty() {
        let r = Registry::load();
        let none = json!(null);
        assert!(r.always_human("data.release", "Data", "delete", None, &none, false), "G-03：有数据或无法确认时必须人确认");
        assert!(!r.always_human("data.release", "Data", "delete", None, &none, true), "确认为空时按原有规则");
        assert!(!r.always_human("app.delete", "App", "delete", None, &none, false));
        // 累计豁免不包含删除（G-03 与 2026-12-06 的放宽不冲突）
        assert!(!r.cumulative.exempt(Some("dev"), "delete"));
    }

    #[test]
    fn changing_engine_version_of_data_needs_human_unless_confirmed_empty() {
        let r = Registry::load();
        let v17 = json!({ "model": "relational", "engine": { "name": "postgres", "version": "17" } });
        let v15 = json!({ "model": "relational", "engine": { "name": "postgres", "version": "15" } });
        let v18 = json!({ "model": "relational", "engine": { "name": "postgres", "version": "18" } });
        assert!(r.always_human("data.update", "Data", "update", Some(&v17), &v15, false), "H3 A3：降级须人确认");
        assert!(r.always_human("data.update", "Data", "update", Some(&v17), &v18, false), "升级同样不可逆，须人确认");
        assert!(!r.always_human("data.update", "Data", "update", Some(&v17), &v15, true), "确认从未创建过实例时按原有规则");
        let bigger = json!({ "model": "relational", "engine": { "name": "postgres", "version": "17" }, "resources": { "memory": "1Gi" } });
        assert!(!r.always_human("data.update", "Data", "update", Some(&v17), &bigger, false), "不改引擎版本的修改按原有规则");
        assert!(!r.always_human("data.create", "Data", "create", None, &v17, false), "新建不受影响");
        assert_eq!(r.always_human_fields("Data", "update"), vec!["engine.version".to_string()]);
    }

    #[test]
    fn every_change_class_requires_a_plan() {
        let r = Registry::load();
        for kind in ["App", "Data", "Credential", "Route", "Job"] {
            for op in ["create", "update", "delete"] {
                assert!(r.class_for(kind, op, &json!({})).plan_required, "{kind} {op}");
            }
        }
    }
}
