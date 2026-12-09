// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 备份存放（契约 L12）：备份写到内核给出的平台备份存储，与它的归属和来源（清单）放在一起。
//!
//! 对象存储就绪前，平台备份存储是挂在能力包 Pod 上的平台备份卷：
//! 目的地写作 `volume://<平台命名空间>/<卷名>/<租户>`，对应本地目录 `<BACKUP_ROOT>/<租户>`。
//! 每个备份两个文件：`<编号>.bin` 是内容，`<编号>.json` 是清单（租户、实例、提供者、引擎、协议、摘要）。
//! 恢复与验证只凭编号找备份，先读清单核对归属，再核对摘要，最后才交给引擎。

use std::path::{Path, PathBuf};

use fuheng_proto::v0::error::Code;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use crate::store::OpError;

/// 平台备份卷在能力包 Pod 里的挂载点
pub fn root() -> PathBuf {
    PathBuf::from(std::env::var("BACKUP_ROOT").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/backups".into()))
}

/// 平台备份卷的地址（不含租户这一级），由部署清单给出，如 volume://fuheng-system/fuheng-backups
pub fn location() -> Option<String> {
    std::env::var("BACKUP_LOCATION").ok().filter(|s| !s.is_empty()).map(|s| s.trim_end_matches('/').to_string())
}

/// 备份清单：与备份内容放在一起，恢复和验证前先读它
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Manifest {
    pub id: String,
    pub tenant: String,
    pub instance: String,
    pub provider: String,
    pub engine_version: String,
    pub capability: String,
    pub protocol: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub created_at: String,
    /// VerifyBackup 发现内容损坏后标为不可用（契约 semantics.md VerifyBackup）
    #[serde(default)]
    pub unusable: Option<String>,
}

/// 新的备份编号：b-<年月日>-<时分秒>-<8 位随机>，全平台唯一
pub fn new_id() -> String {
    let (d, t) = time_parts(crate::store::unix_now());
    let rand = crate::k8s::short_hash(&crate::k8s::random_password(32), 8);
    format!("b-{}-{}-{rand}", d.replace('-', ""), t.replace(':', ""))
}

/// 编号只能由小写字母、数字和连字符组成，以 b- 开头（与契约 Data.spec.restore.backup 的写法一致）
pub fn valid_id(id: &str) -> bool {
    id.len() >= 6 && id.len() <= 62 && id.starts_with("b-") && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// 租户名只能是小写字母、数字和连字符（命名规则见 fuheng-api naming），用作目录名前再核对一次
fn valid_tenant(t: &str) -> bool {
    !t.is_empty() && t.len() <= 63 && t.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// 核对目的地并给出本地目录：只认平台备份卷上、属于请求租户的位置（契约 L12、AC-09）
pub fn destination_dir(destination: &str, tenant: &str) -> Result<PathBuf, OpError> {
    let bad = |why: &str| OpError::new(Code::InvalidArgument, format!("备份目的地 {destination:?} 不可用：{why}"));
    let Some(loc) = location() else {
        return Err(OpError::new(Code::Unsupported, "这个能力包没有挂平台备份卷（BACKUP_LOCATION 未设置）"));
    };
    if destination.starts_with("s3://") {
        return Err(bad("平台对象存储尚未接入，请使用平台备份卷"));
    }
    let Some(rest) = destination.strip_prefix(&format!("{loc}/")) else {
        return Err(bad(&format!("不是平台备份存储（应为 {loc}/<租户>）")));
    };
    if rest != tenant || !valid_tenant(tenant) {
        return Err(bad(&format!("不是租户 {tenant} 的位置")));
    }
    Ok(root().join(tenant))
}

pub fn content_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.bin"))
}

fn manifest_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.json"))
}

/// 按编号找备份：返回清单和内容所在的目录。只在平台备份卷里找，编号写法不对直接拒绝
pub async fn find(id: &str) -> Result<(Manifest, PathBuf), OpError> {
    if !valid_id(id) {
        return Err(OpError::new(Code::InvalidArgument, format!("备份编号 {id:?} 写法不对")));
    }
    let mut dirs =
        tokio::fs::read_dir(root()).await.map_err(|e| OpError::new(Code::PreconditionFailed, format!("读不到平台备份卷：{e}")))?;
    while let Ok(Some(d)) = dirs.next_entry().await {
        let m = manifest_path(&d.path(), id);
        if let Ok(text) = tokio::fs::read_to_string(&m).await {
            let man: Manifest = serde_json::from_str(&text)
                .map_err(|e| OpError::new(Code::PreconditionFailed, format!("备份 {id} 的清单无法解析：{e}")))?;
            return Ok((man, d.path()));
        }
    }
    Err(OpError::new(Code::PreconditionFailed, format!("没有备份 {id}")))
}

/// 恢复、验证前的归属与来源核对（契约 L12、BK-07）：先于读取备份内容
pub fn check_owner(m: &Manifest, tenant: &str, provider: &str, protocol: &str) -> Result<(), OpError> {
    if m.tenant != tenant {
        return Err(OpError::new(Code::InvalidArgument, format!("备份 {} 不属于租户 {tenant}", m.id)));
    }
    if m.provider != provider || (!protocol.is_empty() && m.protocol != protocol) {
        return Err(OpError::new(
            Code::PreconditionFailed,
            format!("备份 {} 由 {}（{}）产生，不能用 {provider}（{protocol}）恢复", m.id, m.provider, m.protocol),
        ));
    }
    if let Some(why) = &m.unusable {
        return Err(OpError::new(Code::PreconditionFailed, format!("备份 {} 已标为不可用：{why}", m.id)));
    }
    Ok(())
}

/// 文件内容的 SHA-256 与大小
pub async fn digest(path: &Path) -> Result<(String, u64), OpError> {
    let mut f = tokio::fs::File::open(path).await.map_err(|e| OpError::new(Code::PreconditionFailed, format!("打不开备份内容：{e}")))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut n = 0u64;
    loop {
        let k = f.read(&mut buf).await.map_err(|e| OpError::retryable(Code::Unavailable, format!("读备份内容失败：{e}")))?;
        if k == 0 {
            break;
        }
        h.update(&buf[..k]);
        n += k as u64;
    }
    Ok((format!("{:x}", h.finalize()), n))
}

/// 内容与清单里的摘要一致才能用；不一致返回 FAILED 类错误（不可重试）
pub async fn check_content(m: &Manifest, dir: &Path) -> Result<PathBuf, OpError> {
    let path = content_path(dir, &m.id);
    let (sum, size) = digest(&path).await?;
    if sum != m.sha256 || size != m.size_bytes {
        return Err(OpError::new(
            Code::Internal,
            format!("备份 {} 的内容与清单不符（摘要 {sum}，大小 {size}；清单记的是 {}，{}）", m.id, m.sha256, m.size_bytes),
        ));
    }
    Ok(path)
}

pub async fn write_manifest(dir: &Path, m: &Manifest) -> Result<(), OpError> {
    let text = serde_json::to_string_pretty(m).unwrap_or_default();
    let tmp = dir.join(format!(".{}.json.tmp", m.id));
    tokio::fs::write(&tmp, text).await.map_err(|e| OpError::retryable(Code::Unavailable, format!("写备份清单失败：{e}")))?;
    tokio::fs::rename(&tmp, manifest_path(dir, &m.id))
        .await
        .map_err(|e| OpError::retryable(Code::Unavailable, format!("写备份清单失败：{e}")))?;
    Ok(())
}

/// Unix 秒 → (年-月-日, 时:分:秒)，UTC
pub fn time_parts(secs: i64) -> (String, String) {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    // 公历换算（Howard Hinnant 的 civil_from_days）
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (format!("{y:04}-{m:02}-{d:02}"), format!("{:02}:{:02}:{:02}", rem / 3600, rem % 3600 / 60, rem % 60))
}

/// RFC 3339（UTC）
pub fn rfc3339(secs: i64) -> String {
    let (d, t) = time_parts(secs);
    format!("{d}T{t}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_well_formed() {
        let id = new_id();
        assert!(valid_id(&id), "{id}");
        assert!(id.starts_with("b-20") && id.len() == 26, "{id}");
        assert!(!valid_id("b-../../etc"));
        assert!(!valid_id("volume://x"));
        assert!(!valid_id("B-1234"));
    }

    #[test]
    fn calendar() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_796_000_000), "2026-11-30T00:53:20Z");
        assert_eq!(time_parts(951_782_400).0, "2000-02-29");
    }

    #[test]
    fn destination_must_be_platform_volume_of_tenant() {
        // SAFETY: 测试进程内单线程设置环境变量
        unsafe {
            std::env::set_var("BACKUP_LOCATION", "volume://fuheng-system/fuheng-backups");
            std::env::set_var("BACKUP_ROOT", "/backups");
        }
        assert_eq!(destination_dir("volume://fuheng-system/fuheng-backups/acme", "acme").unwrap(), PathBuf::from("/backups/acme"));
        for (d, t) in [
            ("volume://fuheng-system/fuheng-backups/globex", "acme"),
            ("volume://fuheng-system/fuheng-backups/acme/../globex", "acme"),
            ("volume://f-acme/mine/acme", "acme"),
            ("/tmp/acme", "acme"),
            ("s3://bucket/acme", "acme"),
            ("volume://fuheng-system/fuheng-backups/", ""),
        ] {
            assert!(destination_dir(d, t).is_err(), "{d}");
        }
    }

    #[test]
    fn owner_checked_before_content() {
        let m = Manifest {
            id: "b-20261209-101010-abcdefgh".into(),
            tenant: "acme".into(),
            instance: "d-1".into(),
            provider: "pg-hosted".into(),
            engine_version: "17".into(),
            capability: "data.relational".into(),
            protocol: "postgres".into(),
            sha256: String::new(),
            size_bytes: 0,
            created_at: String::new(),
            unusable: None,
        };
        assert!(check_owner(&m, "acme", "pg-hosted", "postgres").is_ok());
        assert_eq!(check_owner(&m, "globex", "pg-hosted", "postgres").unwrap_err().code, Code::InvalidArgument);
        assert_eq!(check_owner(&m, "acme", "kv-hosted", "redis").unwrap_err().code, Code::PreconditionFailed);
        let bad = Manifest { unusable: Some("摘要不符".into()), ..m };
        assert!(check_owner(&bad, "acme", "pg-hosted", "postgres").is_err());
    }
}
