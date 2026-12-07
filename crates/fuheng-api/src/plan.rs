// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 计划 plans.fuheng.dev：spec 是变更请求，status 是内核生成的计划与执行进度。
//! 字段见契约 schemas/planrequest.schema.yaml 与 plan.schema.yaml。

use kube::CustomResource;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 计划的命名空间放在租户命名空间；回滚计划用这个标签指回原计划
pub const ROLLBACK_OF_LABEL: &str = "fuheng.dev/rollback-of";
/// 内核写入对象时记下来自哪个计划的哪一步，提供者调用据此带上计划编号（契约 K2）
pub const PLAN_STEP_ANNOTATION: &str = "fuheng.dev/plan-step";
/// 回滚失败后冻结对象：后续计划不得再动它，直到人工解除
pub const FROZEN_ANNOTATION: &str = "fuheng.dev/frozen";

#[derive(CustomResource, Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
#[kube(group = "fuheng.dev", version = "v0", kind = "Plan", plural = "plans", namespaced, status = "PlanStatus", schema = "disabled")]
#[serde(rename_all = "camelCase")]
pub struct PlanSpec {
    pub requested_by: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub desired: Vec<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delete: Vec<DeleteRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval: Option<Decision>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DeleteRef {
    pub kind: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
pub struct Decision {
    /// approve 或 reject
    pub decision: String,
    pub hash: String,
    pub by: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
pub struct ObjectRef {
    pub kind: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Actor {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: String,
    /// Agent 所代表的用户（契约 plan.schema.yaml 的 actor.onBehalfOf）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_behalf_of: Option<String>,
}

/// Agent 的服务账号上记下它代表哪个用户，由 fuheng agent create 写入
pub const ON_BEHALF_OF_ANNOTATION: &str = "fuheng.dev/on-behalf-of";
/// 租户的 Agent 在各命名空间获得只读和提交计划权限的角色
pub const AGENT_ROLE: &str = "fuheng-agent";
/// 读日志的角色：只在数据分级允许返回给外部 AI 的环境里授予
pub const AGENT_LOGS_ROLE: &str = "fuheng-agent-logs";
/// 可以把内容返回给外部 AI 助手的数据分级（契约 routing-matrix.yaml 的 non_sensitive；
/// 其余分级和无法解析的分级都按 personal 处理，不返回）
pub const EXTERNAL_HARNESS_CLASSES: &[&str] = &["public", "internal"];

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    pub object: ObjectRef,
    pub op: String,
    pub summary: String,
    /// 仅用于删除 Data：内核确认该对象从未创建过实例、里面没有数据（契约 P10）。无法确认时不写
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_empty: Option<bool>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Step {
    pub id: String,
    pub action_class: String,
    pub object: ObjectRef,
    pub idempotency_key: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<String>,
    pub status: String,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
pub struct Precondition {
    #[serde(rename = "type")]
    pub kind: String,
    pub object: ObjectRef,
    pub expected: String,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Impact {
    pub objects: Vec<ObjectRef>,
    pub downtime: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
pub struct Usage {
    pub item: String,
    pub quantity: f64,
    pub per: String,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Cost {
    pub priced: bool,
    pub usage_delta: Vec<Usage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub basis: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Risk {
    pub level: String,
    pub cumulative_score: i64,
    pub escalated: bool,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
pub struct Rollback {
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Approval {
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approved_by: Option<Actor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approved_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approved_hash: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
pub struct Scope {
    pub tenant: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
pub struct SnapshotItem {
    pub object: SnapshotRef,
    /// 执行前的描述；为空表示执行前不存在
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous: Option<Value>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
pub struct SnapshotRef {
    pub kind: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
}

/// 计划的状态：plan.schema.yaml 的计划文档，加执行进度
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct PlanStatus {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<Scope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by: Option<Actor>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preconditions: Vec<Precondition>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<Change>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<Step>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub impact: Option<Impact>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<Cost>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub risk: Option<Risk>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rollback: Option<Rollback>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval: Option<Approval>,
    /// 计划状态，取值见契约 enums.yaml 的 plan_status
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rollback_of: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rollback_plan: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub snapshot: Vec<SnapshotItem>,
}

impl PlanStatus {
    pub fn state(&self) -> &str {
        self.status.as_deref().unwrap_or("draft")
    }
}

/// 计划结束、不会再变化的状态
pub fn is_final(state: &str) -> bool {
    matches!(state, "succeeded" | "rejected" | "expired" | "superseded" | "rolled_back" | "frozen" | "failed")
}

/// 生成计划编号：plan- 加 12 位小写字母和数字
pub fn new_plan_id(random: u64) -> String {
    const ALPHA: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut n = random;
    let mut s = String::with_capacity(12);
    for _ in 0..12 {
        s.push(ALPHA[(n % 36) as usize] as char);
        n /= 36;
        if n == 0 {
            n = random.rotate_left(17) | 1;
        }
    }
    format!("plan-{s}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_match_contract_pattern() {
        for r in [0u64, 1, u64::MAX, 123456789] {
            let id = new_plan_id(r);
            assert!(id.len() == 17 && id[5..].chars().all(|c| c.is_ascii_digit() || c.is_ascii_lowercase()), "{id}");
        }
    }

    #[test]
    fn status_matches_crd_fields() {
        // 状态的每个字段都必须在 CRD 里声明，否则会被 K8s 剪掉
        let crd = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../contract/crds/plans.fuheng.dev.yaml")).unwrap();
        let st = PlanStatus { id: Some("x".into()), snapshot: vec![SnapshotItem::default()], ..Default::default() };
        let v = serde_json::to_value(&st).unwrap();
        for k in v.as_object().unwrap().keys() {
            assert!(crd.contains(&format!("{k}:")), "CRD 的 status 里没有 {k}");
        }
        for k in ["stepStartedAt", "rollbackPlan", "rollbackOf", "cumulativeScore", "approvedHash", "idempotencyKey"] {
            assert!(crd.contains(&format!("{k}:")), "CRD 里没有 {k}");
        }
    }
}
