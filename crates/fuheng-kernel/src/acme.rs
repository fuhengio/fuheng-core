// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 公共证书机构（ACME，RFC 8555）签发的证书，用 HTTP-01 验证。
//!
//! 部署参数（ConfigMap `fuheng-config`，由 `fuheng install --acme-*` 写入）：
//! - `acmeDirectory`：证书机构的目录地址，如 Let's Encrypt。没有这一项就不走 ACME，全部用平台证书；
//! - `acmeEmail`：联系邮箱，可选；
//! - `acmeCaCert`：证书机构自己的根证书（PEM），只在测试用的证书机构（如 Pebble）不受公共信任时填写。
//!
//! 流程：内核下单 → 把验证令牌写进 ConfigMap `fuheng-acme-challenges` → 入口网关在 80 端口的
//! `/.well-known/acme-challenge/<令牌>` 应答 → 证书机构验证通过 → 内核提交密钥、取回证书、写入证书 Secret。
//! 内部域名（`.local` 等）公共证书机构签不了，仍由平台证书机构签发（见 `ca.rs`）。

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Mutex, OnceLock},
    time::Duration,
};

use fuheng_api::{KERNEL_MANAGER, labels};
use instant_acme::{
    Account, AccountCredentials, AuthorizationStatus, ChallengeType, Identifier, NewAccount, NewOrder, OrderStatus, RetryPolicy,
};
use k8s_openapi::api::core::v1::{ConfigMap, Secret};
use kube::{
    Client,
    api::{Api, ObjectMeta, Patch, PatchParams},
};
use serde_json::json;
use tracing::{info, warn};

use crate::{ca::CA_NAMESPACE, common::Error};

/// 网关读取的验证令牌表：键是令牌，值是应答内容
pub const CHALLENGES: &str = "fuheng-acme-challenges";
const ACCOUNT_SECRET: &str = "fuheng-acme-account";
/// 申请失败后多久再试：Let's Encrypt 对同一域名每小时只允许 5 次验证失败
const RETRY_AFTER_SECS: i64 = 15 * 60;
/// 公共证书机构签不了的内部域名后缀
const INTERNAL_SUFFIXES: &[&str] = &[".local", ".localhost", ".internal", ".test", ".lan", ".home.arpa", ".invalid", ".example"];

#[derive(Clone, Debug, PartialEq)]
pub struct AcmeConfig {
    pub directory: String,
    pub email: Option<String>,
    pub ca_cert: Option<String>,
}

impl AcmeConfig {
    pub fn from_data(d: &BTreeMap<String, String>) -> Option<Self> {
        let get = |k: &str| d.get(k).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        Some(AcmeConfig { directory: get("acmeDirectory")?, email: get("acmeEmail"), ca_cert: get("acmeCaCert") })
    }
}

/// 这个域名能不能向公共证书机构申请：要求是公网可解析的域名，内部后缀和 IP 地址不行
pub fn eligible(host: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    h.contains('.') && h.parse::<std::net::IpAddr>().is_err() && !INTERNAL_SUFFIXES.iter().any(|s| h.ends_with(s) || h == s[1..])
}

fn failures() -> &'static Mutex<HashMap<String, (i64, String)>> {
    static F: OnceLock<Mutex<HashMap<String, (i64, String)>>> = OnceLock::new();
    F.get_or_init(Default::default)
}

/// 最近一次失败还在等待期内：返回失败原因
pub fn backing_off(host: &str, now: i64) -> Option<String> {
    let f = failures().lock().ok()?;
    f.get(host).filter(|(t, _)| now - t < RETRY_AFTER_SECS).map(|(t, m)| format!("{m}（{} 分钟后重试）", (RETRY_AFTER_SECS - (now - t)) / 60 + 1))
}

fn record_failure(host: &str, now: i64, msg: &str) {
    if let Ok(mut f) = failures().lock() {
        f.insert(host.to_string(), (now, msg.to_string()));
    }
}

fn clear_failure(host: &str) {
    if let Ok(mut f) = failures().lock() {
        f.remove(host);
    }
}

#[derive(thiserror::Error, Debug)]
#[error("{0}")]
pub struct AcmeError(String);

fn err(what: &str) -> impl FnOnce(instant_acme::Error) -> AcmeError + '_ {
    move |e| {
        // 连同底层原因一起写出（如"client error (Connect)"背后的 TLS 或网络错误）
        let mut msg = format!("{what}：{e}");
        let mut src = std::error::Error::source(&e);
        while let Some(s) = src {
            msg.push_str(&format!("：{s}"));
            src = s.source();
        }
        AcmeError(msg)
    }
}

impl From<kube::Error> for AcmeError {
    fn from(e: kube::Error) -> Self {
        AcmeError(format!("K8s 调用失败：{e}"))
    }
}

/// 读取部署参数里的 ACME 设置
pub async fn config(client: &Client) -> Result<Option<AcmeConfig>, Error> {
    let cm = Api::<ConfigMap>::namespaced(client.clone(), CA_NAMESPACE).get_opt(crate::route::CONFIG).await?;
    Ok(cm.and_then(|c| c.data).and_then(|d| AcmeConfig::from_data(&d)))
}

async fn builder(cfg: &AcmeConfig) -> Result<instant_acme::AccountBuilder, AcmeError> {
    Ok(Account::builder_with_http(Box::new(http_client(cfg.ca_cert.as_deref())?)))
}

/// 访问证书机构的 HTTPS 客户端。内核镜像里没有系统根证书，信任编进内核的公共根证书（Mozilla 列表），
/// 另加配置里的证书机构根证书（测试用的证书机构）。
/// instant-acme 自带的 builder_with_root 只取文件里的第一张证书，不能用来装整个列表
fn http_client(
    extra: Option<&str>,
) -> Result<hyper_util::client::legacy::Client<hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>, instant_acme::BodyWrapper<bytes::Bytes>>, AcmeError>
{
    use rustls::pki_types::{CertificateDer, pem::PemObject};
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned());
    if let Some(pem) = extra {
        let certs: Vec<CertificateDer> = CertificateDer::pem_slice_iter(pem.as_bytes())
            .collect::<Result<_, _>>()
            .map_err(|e| AcmeError(format!("证书机构根证书无效：{e}")))?;
        if certs.is_empty() {
            return Err(AcmeError("证书机构根证书无效：没有找到证书".into()));
        }
        for c in certs {
            roots.add(c).map_err(|e| AcmeError(format!("证书机构根证书无效：{e}")))?;
        }
    }
    let tls = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| AcmeError(format!("TLS 配置失败：{e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let https = hyper_rustls::HttpsConnectorBuilder::new().with_tls_config(tls).https_only().enable_http1().enable_http2().build();
    Ok(hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new()).build(https))
}

/// 取回已注册的账户；没有、换了证书机构或 fresh 为 true（证书机构那边已没有这个账户）时注册新账户，凭据存进 Secret
async fn account(client: &Client, cfg: &AcmeConfig, fresh: bool) -> Result<Account, AcmeError> {
    let secrets: Api<Secret> = Api::namespaced(client.clone(), CA_NAMESPACE);
    if !fresh && let Some(s) = secrets.get_opt(ACCOUNT_SECRET).await? {
        let d = s.data.unwrap_or_default();
        let get = |k: &str| d.get(k).map(|b| String::from_utf8_lossy(&b.0).to_string());
        if get("directory").as_deref() == Some(cfg.directory.as_str())
            && let Some(c) = get("credentials")
            && let Ok(creds) = serde_json::from_str::<AccountCredentials>(&c)
        {
            return builder(cfg).await?.from_credentials(creds).await.map_err(err("恢复 ACME 账户失败"));
        }
    }
    let contact = cfg.email.as_ref().map(|e| format!("mailto:{e}"));
    let contacts: Vec<&str> = contact.iter().map(String::as_str).collect();
    let (acct, creds) = builder(cfg)
        .await?
        .create(&NewAccount { contact: &contacts, terms_of_service_agreed: true, only_return_existing: false }, cfg.directory.clone(), None)
        .await
        .map_err(err("注册 ACME 账户失败"))?;
    let s = Secret {
        metadata: ObjectMeta {
            name: Some(ACCOUNT_SECRET.into()),
            namespace: Some(CA_NAMESPACE.into()),
            labels: Some(BTreeMap::from([(labels::MANAGED_BY.into(), KERNEL_MANAGER.into())])),
            ..Default::default()
        },
        string_data: Some(BTreeMap::from([
            ("directory".into(), cfg.directory.clone()),
            ("credentials".into(), serde_json::to_string(&creds).map_err(|e| AcmeError(e.to_string()))?),
        ])),
        type_: Some("Opaque".into()),
        ..Default::default()
    };
    secrets.patch(ACCOUNT_SECRET, &PatchParams::apply(KERNEL_MANAGER).force(), &Patch::Apply(&s)).await?;
    info!(directory = %cfg.directory, "已注册 ACME 账户");
    Ok(acct)
}

/// 增删验证令牌（值为 None 时删除）
async fn set_challenge(client: &Client, token: &str, value: Option<&str>) -> Result<(), AcmeError> {
    let cms: Api<ConfigMap> = Api::namespaced(client.clone(), CA_NAMESPACE);
    cms.patch(CHALLENGES, &PatchParams::default(), &Patch::Merge(json!({ "data": { token: value } }))).await?;
    Ok(())
}

/// 申请证书。返回 (证书链 PEM, 私钥 PEM, 到期时间 Unix 秒)
pub async fn issue(client: &Client, cfg: &AcmeConfig, host: &str) -> Result<(String, String, i64), AcmeError> {
    let acct = account(client, cfg, false).await?;
    let ids = [Identifier::Dns(host.to_string())];
    let mut order = match acct.new_order(&NewOrder::new(&ids)).await {
        Ok(o) => o,
        // 证书机构那边已没有这个账户（被停用、测试用证书机构重启等）：重新注册后再下单
        Err(e) if e.to_string().contains("accountDoesNotExist") => {
            info!(directory = %cfg.directory, "证书机构那边已没有保存的 ACME 账户，重新注册");
            let acct = account(client, cfg, true).await?;
            acct.new_order(&NewOrder::new(&ids)).await.map_err(err("下单失败"))?
        }
        Err(e) => return Err(err("下单失败")(e)),
    };
    let mut tokens = Vec::new();
    let result = async {
        let mut authzs = order.authorizations();
        while let Some(a) = authzs.next().await {
            let mut a = a.map_err(err("读取授权失败"))?;
            match a.status {
                AuthorizationStatus::Valid => continue,
                AuthorizationStatus::Pending => {}
                other => return Err(AcmeError(format!("授权状态为 {other:?}，无法继续"))),
            }
            let mut ch = a.challenge(ChallengeType::Http01).ok_or_else(|| AcmeError("证书机构没有提供 HTTP-01 验证".into()))?;
            let token = ch.token.clone();
            set_challenge(client, &token, Some(ch.key_authorization().as_str())).await?;
            tokens.push(token);
            // 等网关从 ConfigMap 读到令牌
            tokio::time::sleep(Duration::from_secs(3)).await;
            ch.set_ready().await.map_err(err("通知证书机构验证失败"))?;
        }
        let policy = RetryPolicy::new().initial_delay(Duration::from_secs(1)).timeout(Duration::from_secs(90));
        let status = order.poll_ready(&policy).await.map_err(err("等待验证失败"))?;
        if status != OrderStatus::Ready {
            let why = order.state().error.as_ref().map(|e| format!("{e:?}")).unwrap_or_default();
            return Err(AcmeError(format!(
                "证书机构没有通过 {host} 的验证（{status:?}）。请确认域名解析到本平台的入口、80 端口可从公网访问 {why}"
            )));
        }
        let key = order.finalize().await.map_err(err("提交证书请求失败"))?;
        let chain = order.poll_certificate(&policy).await.map_err(err("取回证书失败"))?;
        let not_after = not_after(&chain).ok_or_else(|| AcmeError("取回的证书无法解析".into()))?;
        Ok((chain, key, not_after))
    }
    .await;
    for t in &tokens {
        if let Err(e) = set_challenge(client, t, None).await {
            warn!(error = %e, "清理验证令牌失败");
        }
    }
    result
}

/// 证书链第一张证书的到期时间
pub fn not_after(chain_pem: &str) -> Option<i64> {
    let (_, pem) = x509_parser::pem::parse_x509_pem(chain_pem.as_bytes()).ok()?;
    let cert = pem.parse_x509().ok()?;
    Some(cert.validity().not_after.timestamp())
}

/// 申请并记录结果：成功清除失败记录，失败记下时间以便退避
pub async fn issue_tracked(client: &Client, cfg: &AcmeConfig, host: &str, now: i64) -> Result<(String, String, i64), String> {
    match issue(client, cfg, host).await {
        Ok(v) => {
            clear_failure(host);
            info!(%host, "已从公共证书机构取得证书");
            Ok(v)
        }
        Err(e) => {
            let msg = format!("公共证书申请失败：{e}");
            warn!(%host, error = %e, "公共证书申请失败");
            record_failure(host, now, &msg);
            Err(msg)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_names_go_to_acme() {
        assert!(eligible("shop.example.com"));
        assert!(eligible("a.b.fuheng.io"));
        for h in ["web.acme.fuheng.local", "localhost", "x.internal", "10.0.0.1", "app.test", "intranet", "a.example"] {
            assert!(!eligible(h), "{h}");
        }
    }

    #[test]
    fn http_client_trusts_public_roots_and_extra_ca() {
        assert!(http_client(None).is_ok());
        let (ca, _) = crate::ca::new_ca(0).unwrap();
        assert!(http_client(Some(&ca)).is_ok());
        assert!(http_client(Some("不是证书")).is_err());
    }

    #[test]
    fn config_needs_directory() {
        assert_eq!(AcmeConfig::from_data(&BTreeMap::from([("baseDomain".into(), "x".into())])), None);
        let c = AcmeConfig::from_data(&BTreeMap::from([("acmeDirectory".into(), "https://acme/dir".into()), ("acmeEmail".into(), " ".into())]))
            .unwrap();
        assert_eq!(c.email, None);
    }

    #[test]
    fn backoff_after_failure() {
        record_failure("b.example.com", 1000, "失败");
        assert!(backing_off("b.example.com", 1000 + 60).is_some());
        assert!(backing_off("b.example.com", 1000 + RETRY_AFTER_SECS + 1).is_none());
        clear_failure("b.example.com");
        assert!(backing_off("b.example.com", 1001).is_none());
    }

    #[test]
    fn reads_expiry_from_chain() {
        let now = 1_800_000_000;
        let (ca_cert, ca_key) = crate::ca::new_ca(now).unwrap();
        let (chain, _, exp) = crate::ca::issue(&ca_cert, &ca_key, "x.example.com", now).unwrap();
        assert_eq!(not_after(&chain), Some(exp));
    }
}
