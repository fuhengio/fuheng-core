// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 审计记录（契约 records.schema.yaml 的 auditRecord）与它在集群里的存放方式。
//!
//! M1 评审 G-04：审计原先只在内核日志里，Pod 重建就没了。现在写进 fuheng-system 里的 ConfigMap 滚动归档：
//! 分段按租户划分（平台级操作单独一段），每段由若干个分卷组成，每个分卷最多 PER_FILE 条，
//! 只保留最近 KEEP_FILES 个分卷，更早的整卷删除。每条记录带上一条记录的哈希，删改中间的记录会让哈希链断开。
//! 契约要求审计放在独立的审计存储里；在审计总线就绪前，ConfigMap 是实现方登记的过渡做法。
//!
//! 哈希的计算方法契约尚未定义（README"已知缺口"），这里的做法是：
//! 去掉 hash 字段后按键名排序序列化成紧凑 JSON，取 SHA-256，写成 sha256:<十六进制>。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 存放审计分卷的命名空间
pub const NAMESPACE: &str = "fuheng-system";
/// 分卷上的标签：所属分段
pub const SEGMENT_LABEL: &str = "fuheng.dev/audit-segment";
/// 每个分卷最多存多少条
pub const PER_FILE: usize = 200;
/// 每个分段保留最近多少个分卷
pub const KEEP_FILES: u64 = 50;
/// 分段里第一条记录的 prevHash
pub const GENESIS: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000000";
/// 准入策略在集群管理员直接写入的对象上打的注解，值为"写入者 操作"（CREATE 或 UPDATE）（契约 KN-16）
pub const EMERGENCY_ANNOTATION: &str = "fuheng.dev/emergency-write";

/// 分段名：租户级为 t.<租户>，平台级为 platform
pub fn segment(tenant: Option<&str>) -> String {
    match tenant {
        Some(t) if !t.is_empty() => format!("t.{t}"),
        _ => "platform".into(),
    }
}

/// 分卷的 ConfigMap 名
pub fn file_name(segment: &str, n: u64) -> String {
    format!("fuheng-audit-{}-{n:06}", segment.replace('.', "-"))
}

/// 由分卷名取出卷号
pub fn file_no(name: &str) -> Option<u64> {
    name.rsplit_once('-').and_then(|(_, n)| n.parse().ok())
}

/// 分卷里每条记录的键：补零的序号，按字典序即按时间先后
pub fn entry_key(seq: u64) -> String {
    format!("{seq:012}")
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Scope {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    /// 平台级操作写 platform
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Actor {
    /// human、agent 或 system
    #[serde(rename = "type")]
    pub kind: String,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_behalf_of: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Action {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct ObjectRef {
    pub kind: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct PlanRef {
    pub id: String,
    pub hash: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Record {
    pub api_version: String,
    pub kind: String,
    pub id: String,
    pub seq: u64,
    pub time: String,
    pub prev_hash: String,
    #[serde(default)]
    pub hash: String,
    pub scope: Scope,
    pub actor: Actor,
    pub action: Action,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object: Option<ObjectRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<PlanRef>,
    /// allowed、denied、succeeded、failed、queued
    pub result: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// 写入失败后在内核里缓冲、稍后补记的为 true
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub buffered: bool,
}

impl Record {
    /// 待写入的记录：编号、序号、时间、哈希由写入方补上
    pub fn new(scope: Scope, actor: Actor, action: &str, result: &str) -> Self {
        Record {
            api_version: crate::API_VERSION.into(),
            kind: "AuditRecord".into(),
            scope,
            actor,
            action: Action { name: action.into(), class: None },
            result: result.into(),
            ..Default::default()
        }
    }

    /// 所属分段
    pub fn segment(&self) -> String {
        segment(self.scope.tenant.as_deref())
    }

    /// 按上面约定的方法计算哈希
    pub fn compute_hash(&self) -> String {
        let mut v = serde_json::to_value(self).unwrap_or_default();
        if let Some(o) = v.as_object_mut() {
            o.remove("hash");
        }
        // serde_json 的对象按键名排序（未开启 preserve_order），序列化结果确定
        let bytes = serde_json::to_vec(&v).unwrap_or_default();
        let d = Sha256::digest(&bytes);
        format!("sha256:{}", d.iter().map(|b| format!("{b:02x}")).collect::<String>())
    }

    /// 接在上一条之后：补上序号、prevHash、编号和哈希
    pub fn seal(&mut self, seq: u64, prev_hash: &str) {
        self.seq = seq;
        self.prev_hash = prev_hash.into();
        self.id = format!("{}-{}", self.segment(), entry_key(seq));
        self.hash = self.compute_hash();
    }
}

/// 读出分卷里的记录（键为补零序号），按序号排序
pub fn records_of(data: &BTreeMap<String, String>) -> Vec<Record> {
    let mut out: Vec<Record> = data.values().filter_map(|v| serde_json::from_str(v).ok()).collect();
    out.sort_by_key(|r| r.seq);
    out
}

/// 核对一段连续的记录：每条的哈希对得上内容，且接在上一条之后。返回第一处问题
pub fn verify(records: &[Record]) -> Result<(), String> {
    for (i, r) in records.iter().enumerate() {
        if r.compute_hash() != r.hash {
            return Err(format!("第 {} 条（{}）的内容与哈希不符，可能被改过", r.seq, r.id));
        }
        if let Some(prev) = i.checked_sub(1).map(|j| &records[j]) {
            if r.seq != prev.seq + 1 {
                return Err(format!("第 {} 条之后缺了记录（下一条是第 {} 条）", prev.seq, r.seq));
            }
            if r.prev_hash != prev.hash {
                return Err(format!("第 {} 条没有接在第 {} 条之后，哈希链断开", r.seq, prev.seq));
            }
        } else if r.seq == 0 && r.prev_hash != GENESIS {
            return Err("分段的第一条记录的 prevHash 不对".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chain(n: u64) -> Vec<Record> {
        let mut prev = GENESIS.to_string();
        (0..n)
            .map(|i| {
                let mut r = Record::new(
                    Scope { tenant: Some("acme".into()), ..Default::default() },
                    Actor { kind: "human".into(), id: "alice".into(), on_behalf_of: None },
                    "plan.approve",
                    "allowed",
                );
                r.time = "2026-12-07T00:00:00Z".into();
                r.plan = Some(PlanRef { id: format!("plan-{i}"), hash: GENESIS.into() });
                r.seal(i, &prev);
                prev = r.hash.clone();
                r
            })
            .collect()
    }

    #[test]
    fn hash_chain_detects_edits_and_gaps() {
        let c = chain(4);
        assert_eq!(verify(&c), Ok(()));
        assert_eq!(c[2].id, "t.acme-000000000002");
        assert!(c[1].hash.starts_with("sha256:") && c[1].hash.len() == 71);
        let mut edited = c.clone();
        edited[1].actor.id = "mallory".into();
        assert!(verify(&edited).unwrap_err().contains("第 1 条"));
        let mut gap = c.clone();
        gap.remove(2);
        assert!(verify(&gap).unwrap_err().contains("缺了记录"));
        // 后半段单独核对也成立（较早的分卷已滚动删除）
        assert_eq!(verify(&c[2..]), Ok(()));
    }

    #[test]
    fn names_and_serialization() {
        assert_eq!(file_name(&segment(Some("acme")), 7), "fuheng-audit-t-acme-000007");
        assert_eq!(file_name(&segment(None), 1), "fuheng-audit-platform-000001");
        assert_eq!(file_no("fuheng-audit-t-acme-000007"), Some(7));
        let r = &chain(1)[0];
        let v = serde_json::to_value(r).unwrap();
        assert_eq!(v["kind"], "AuditRecord");
        assert_eq!(v["actor"]["type"], "human");
        assert!(v.get("buffered").is_none() && v.get("prevHash").is_some());
        let mut data = BTreeMap::new();
        data.insert(entry_key(r.seq), serde_json::to_string(r).unwrap());
        assert_eq!(records_of(&data), vec![r.clone()]);
    }
}
