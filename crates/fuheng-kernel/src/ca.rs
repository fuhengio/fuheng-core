// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 平台证书机构：给 tls.mode 为 auto、又不能向公共证书机构申请的域名（内网、开发环境）签发证书。
//! 根证书和私钥放在 fuheng-system 的 Secret fuheng-ca 里，首次需要时生成，有效期 10 年。
//! 公网域名走 ACME（在云服务器上实现），不经这里。

use std::collections::BTreeMap;

use fuheng_api::{KERNEL_MANAGER, labels};
use k8s_openapi::api::core::v1::Secret;
use kube::{
    Client,
    api::{Api, ObjectMeta, Patch, PatchParams},
};
use rcgen::{BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose};

use crate::common::Error;

pub const CA_NAMESPACE: &str = "fuheng-system";
pub const CA_SECRET: &str = "fuheng-ca";
/// 签发的证书有效期（天）与提前续期的天数
pub const LEAF_DAYS: i64 = 90;
pub const RENEW_BEFORE_DAYS: i64 = 30;

#[derive(thiserror::Error, Debug)]
#[error("证书生成失败：{0}")]
pub struct CertError(String);

impl From<rcgen::Error> for CertError {
    fn from(e: rcgen::Error) -> Self {
        CertError(e.to_string())
    }
}

fn at(secs: i64) -> Result<time::OffsetDateTime, CertError> {
    time::OffsetDateTime::from_unix_timestamp(secs).map_err(|e| CertError(e.to_string()))
}

/// 生成根证书：(证书 PEM, 私钥 PEM)
pub fn new_ca(now: i64) -> Result<(String, String), CertError> {
    let key = KeyPair::generate()?;
    let mut p = CertificateParams::new(Vec::<String>::new())?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "Fuheng Platform CA");
    dn.push(DnType::OrganizationName, "Fuheng");
    p.distinguished_name = dn;
    p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign, KeyUsagePurpose::DigitalSignature];
    p.not_before = at(now - 3600)?;
    p.not_after = at(now + 10 * 365 * 86400)?;
    let cert = p.self_signed(&key)?;
    Ok((cert.pem(), key.serialize_pem()))
}

/// 用根证书给域名签发证书：(证书链 PEM, 私钥 PEM, 到期时间秒)
pub fn issue(ca_cert: &str, ca_key: &str, host: &str, now: i64) -> Result<(String, String, i64), CertError> {
    let ca_key = KeyPair::from_pem(ca_key)?;
    let issuer = Issuer::from_ca_cert_pem(ca_cert, ca_key)?;
    let key = KeyPair::generate()?;
    let mut p = CertificateParams::new(vec![host.to_string()])?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, host);
    p.distinguished_name = dn;
    p.key_usages = vec![KeyUsagePurpose::DigitalSignature, KeyUsagePurpose::KeyEncipherment];
    p.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let not_after = now + LEAF_DAYS * 86400;
    p.not_before = at(now - 3600)?;
    p.not_after = at(not_after)?;
    let cert = p.signed_by(&key, &issuer)?;
    // 证书链：叶子证书在前，根证书在后
    Ok((format!("{}{}", cert.pem(), ca_cert), key.serialize_pem(), not_after))
}

/// 取平台根证书，不存在则生成
pub async fn ensure(client: &Client, now: i64) -> Result<Result<(String, String), CertError>, Error> {
    let api: Api<Secret> = Api::namespaced(client.clone(), CA_NAMESPACE);
    if let Some(s) = api.get_opt(CA_SECRET).await? {
        let d = s.data.unwrap_or_default();
        let get = |k: &str| d.get(k).map(|b| String::from_utf8_lossy(&b.0).to_string());
        if let (Some(c), Some(k)) = (get("tls.crt"), get("tls.key")) {
            return Ok(Ok((c, k)));
        }
    }
    let (cert, key) = match new_ca(now) {
        Ok(v) => v,
        Err(e) => return Ok(Err(e)),
    };
    let s = Secret {
        metadata: ObjectMeta {
            name: Some(CA_SECRET.into()),
            namespace: Some(CA_NAMESPACE.into()),
            labels: Some(BTreeMap::from([(labels::MANAGED_BY.into(), KERNEL_MANAGER.into())])),
            ..Default::default()
        },
        type_: Some("kubernetes.io/tls".into()),
        string_data: Some(BTreeMap::from([("tls.crt".into(), cert.clone()), ("tls.key".into(), key.clone())])),
        ..Default::default()
    };
    // 不加 force：两个协调同时生成时，后到的写入失败并在重试时读到先生成的那份
    api.patch(CA_SECRET, &PatchParams::apply(KERNEL_MANAGER), &Patch::Apply(&s)).await?;
    Ok(Ok((cert, key)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issues_leaf_signed_by_ca() {
        let now = 1_796_000_000;
        let (ca, key) = new_ca(now).unwrap();
        assert!(ca.starts_with("-----BEGIN CERTIFICATE-----"));
        let (chain, leaf_key, not_after) = issue(&ca, &key, "web-shop-dev.acme.fuheng.local", now).unwrap();
        assert_eq!(chain.matches("BEGIN CERTIFICATE").count(), 2, "证书链含叶子和根");
        assert!(leaf_key.contains("PRIVATE KEY"));
        assert_eq!(not_after - now, LEAF_DAYS * 86400);
    }
}
