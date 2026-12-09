// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 备份与恢复的内核一侧（契约 K11、L12、KN-19）。
//!
//! - 备份属于调整类动作 backup.create：不走计划，频率受限（每个对象每小时最多 2 次）。人或 Agent 用
//!   `fuheng backup` 在 Data 所在命名空间的请求表（ConfigMap fuheng-requests）里留下请求，内核在对象健康时取走并执行；
//!   目的地是平台备份存储里该租户的位置，成功后记入 Data 状态的 backups。
//! - 验证（VerifyBackup）同样经请求表发起，结论记到对应备份的 verified。
//! - 恢复属于 data.restore，是对期望状态的修改：描述里的 restore.backup 经计划、人确认后，内核调用一次 Restore，
//!   结果记入状态的 restored；同一个值只恢复一次。

use std::collections::BTreeMap;

use fuheng_api::data::{BackupRecord, Data, DataStatus};
use k8s_openapi::api::core::v1::ConfigMap;
use kube::{
    Api, Client, ResourceExt,
    api::{Patch, PatchParams},
};
use serde_json::json;

use crate::common::Error;

/// 请求表：Data 所在命名空间里的 ConfigMap。键 `backup.<Data 名>` 的值是请求编号；
/// 键 `verify.<Data 名>` 的值是 `<备份编号> <请求编号>`。内核取走请求时删掉对应的键
pub const REQUESTS: &str = "fuheng-requests";
/// 平台备份存储（对象存储就绪前为平台备份卷，见 D-0007）。前缀之后接租户
pub const DEFAULT_LOCATION: &str = "volume://fuheng-system/fuheng-backups";
/// 状态里最多记几条备份
pub const KEEP: usize = 20;
/// backup.create 的频率上限（契约 action-classes.yaml bounds.max_per_object_per_hour）
pub const MAX_PER_HOUR: usize = 2;

pub fn destination(tenant: &str) -> String {
    let loc = std::env::var("BACKUP_LOCATION").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| DEFAULT_LOCATION.into());
    format!("{}/{tenant}", loc.trim_end_matches('/'))
}

pub fn backup_key(data: &str) -> String {
    format!("backup.{data}")
}

pub fn verify_key(data: &str) -> String {
    format!("verify.{data}")
}

/// 这个 Data 在请求表里的请求：(备份请求编号, (要验证的备份, 请求编号))
pub async fn requests(client: &Client, data: &Data) -> Result<(Option<String>, Option<(String, String)>), Error> {
    let ns = data.namespace().unwrap_or_default();
    let Some(cm) = Api::<ConfigMap>::namespaced(client.clone(), &ns).get_opt(REQUESTS).await? else {
        return Ok((None, None));
    };
    let d = cm.data.unwrap_or_default();
    let name = data.name_any();
    let b = d.get(&backup_key(&name)).cloned().filter(|v| !v.is_empty());
    let v = d.get(&verify_key(&name)).and_then(|v| v.split_once(' ').map(|(a, b)| (a.to_string(), b.to_string())));
    Ok((b, v))
}

/// 取走（删掉）一条请求
pub async fn take(client: &Client, data: &Data, key: &str) -> Result<(), Error> {
    let ns = data.namespace().unwrap_or_default();
    let api = Api::<ConfigMap>::namespaced(client.clone(), &ns);
    api.patch(REQUESTS, &PatchParams::default(), &Patch::Merge(json!({ "data": { key: null } }))).await?;
    Ok(())
}

/// 时间串（RFC 3339）早于 now 多少秒；解析不了的按很久以前
fn age_secs(at: &str, now: i64) -> i64 {
    at.parse::<k8s_openapi::jiff::Timestamp>().map(|t| now - t.as_second()).unwrap_or(i64::MAX)
}

/// 最近一小时内的备份次数已到上限
pub fn over_limit(backups: &[BackupRecord], now: i64) -> bool {
    backups.iter().filter(|b| age_secs(&b.created_at, now) < 3600).count() >= MAX_PER_HOUR
}

/// 记下一次成功的备份（最近的在前，最多 KEEP 条）
pub fn push(backups: &[BackupRecord], outputs: &std::collections::HashMap<String, String>, instance: &str) -> Vec<BackupRecord> {
    let rec = BackupRecord {
        id: outputs.get("backup_id").cloned().unwrap_or_default(),
        created_at: outputs.get("created_at").cloned().unwrap_or_default(),
        size_bytes: outputs.get("size_bytes").and_then(|s| s.parse().ok()),
        sha256: outputs.get("sha256").cloned(),
        instance_id: Some(instance.to_string()),
        verified: Some("unknown".into()),
    };
    let rest = backups.iter().filter(|b| b.id != rec.id).cloned();
    let mut out: Vec<BackupRecord> = std::iter::once(rec.clone()).chain(rest).collect();
    out.truncate(KEEP);
    out
}

pub fn set_verified(backups: &[BackupRecord], id: &str, verdict: &str) -> Vec<BackupRecord> {
    backups.iter().map(|b| if b.id == id { BackupRecord { verified: Some(verdict.into()), ..b.clone() } } else { b.clone() }).collect()
}

/// 描述里要求恢复、还没恢复过的备份编号
pub fn pending_restore(data: &Data, cur: &DataStatus) -> Option<String> {
    let want = data.spec.restore.as_ref()?.backup.clone();
    (cur.restored.as_ref().map(|r| r.backup.as_str()) != Some(want.as_str())).then_some(want)
}

/// 计划阶段的核对：备份编号须出现在同一租户某个 Data 的状态里，且没被验证为不可用。
/// `all` 是租户下全部 Data 的状态（命名空间/名称 → 状态）
pub fn check_restore_source(backup: &str, all: &BTreeMap<String, DataStatus>) -> Result<(), String> {
    for (who, st) in all {
        if let Some(b) = st.backups.iter().find(|b| b.id == backup) {
            if b.verified.as_deref() == Some("failed") {
                return Err(format!("备份 {backup}（{who}）验证未通过，不能用于恢复"));
            }
            return Ok(());
        }
    }
    Err(format!("本租户的 Data 状态里没有备份 {backup}；请用 fuheng backups 查看可用的备份编号"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn rec(id: &str, at: &str) -> BackupRecord {
        BackupRecord { id: id.into(), created_at: at.into(), ..Default::default() }
    }

    #[test]
    fn rate_limited_per_hour() {
        let now = "2026-12-09T12:00:00Z".parse::<k8s_openapi::jiff::Timestamp>().unwrap().as_second();
        let one = vec![rec("b-1", "2026-12-09T11:30:00Z")];
        assert!(!over_limit(&one, now));
        let two = vec![rec("b-2", "2026-12-09T11:59:00Z"), rec("b-1", "2026-12-09T11:30:00Z")];
        assert!(over_limit(&two, now));
        let old = vec![rec("b-2", "2026-12-09T10:59:00Z"), rec("b-1", "2026-12-09T09:30:00Z")];
        assert!(!over_limit(&old, now));
    }

    #[test]
    fn records_newest_first_bounded() {
        let mut list = Vec::new();
        for i in 0..25 {
            let out = HashMap::from([("backup_id".to_string(), format!("b-{i:04}")), ("created_at".to_string(), "t".to_string())]);
            list = push(&list, &out, "d-1");
        }
        assert_eq!(list.len(), KEEP);
        assert_eq!(list[0].id, "b-0024");
        let v = set_verified(&list, "b-0010", "failed");
        assert_eq!(v.iter().find(|b| b.id == "b-0010").unwrap().verified.as_deref(), Some("failed"));
    }

    #[test]
    fn restore_source_must_be_known_and_usable() {
        let mut all = BTreeMap::new();
        all.insert(
            "ns/a".to_string(),
            DataStatus {
                backups: vec![rec("b-ok", "t"), BackupRecord { verified: Some("failed".into()), ..rec("b-bad", "t") }],
                ..Default::default()
            },
        );
        assert!(check_restore_source("b-ok", &all).is_ok());
        assert!(check_restore_source("b-bad", &all).unwrap_err().contains("验证未通过"));
        assert!(check_restore_source("b-none", &all).is_err());
    }

    #[test]
    fn destination_is_per_tenant() {
        assert_eq!(destination("acme"), "volume://fuheng-system/fuheng-backups/acme");
    }
}
