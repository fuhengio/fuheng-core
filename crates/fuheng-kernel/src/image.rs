// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 镜像按摘要固定（契约 KN-18，H3 A5）。
//!
//! 描述里只写标签的镜像，运行成功后记下实际摘要（App 状态的 images）；此后工作负载一律写成
//! `引用@摘要`。标签在仓库里被重新指向，只改配置的变更、删 Pod 重建、回滚到用过的版本都还是原来的内容。
//! 要换成标签的新内容，须改用新标签或在引用里写明摘要。
//!
//! 计划生成时，能读到镜像仓库的，顺带核对标签现在指向的摘要；与记下的不同就在计划里写明。

use std::time::Duration;

use bytes::Bytes;
use fuheng_api::app::ImageRecord;
use http_body_util::Empty;
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use k8s_openapi::api::core::v1::Pod;

/// 每个应用最多记几条
pub const KEEP: usize = 10;
/// 核对镜像仓库的总时限：读不到就算了，不拖慢计划生成
const REGISTRY_TIMEOUT: Duration = Duration::from_secs(5);
const MANIFEST_TYPES: &str = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, \
     application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";

/// 引用本身带摘要
pub fn has_digest(image: &str) -> bool {
    image.contains("@sha256:")
}

/// 工作负载里实际写的镜像：带摘要的原样；只有标签、且记过它的摘要的，写成 `引用@摘要`
pub fn pinned(image: &str, records: &[ImageRecord]) -> String {
    if has_digest(image) {
        return image.to_string();
    }
    match records.iter().find(|r| r.r#ref == image) {
        Some(r) => format!("{image}@{}", r.digest),
        None => image.to_string(),
    }
}

fn valid_digest(d: &str) -> bool {
    d.strip_prefix("sha256:").is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

/// 容器状态里的 imageID（如 docker.io/library/nginx@sha256:…）取出摘要；只有本地镜像编号、没有仓库摘要的不算
pub fn digest_of_image_id(id: &str) -> Option<String> {
    let (_, d) = id.rsplit_once('@')?;
    valid_digest(d).then(|| d.to_string())
}

/// 当前这一版（容器镜像写的正是 `rendered`）的就绪 Pod 实际运行的摘要；各 Pod 不一致或还没有就绪的返回 None
pub fn observed_digest(rendered: &str, pods: &[Pod]) -> Option<String> {
    let mut seen: Option<String> = None;
    for p in pods.iter().filter(|p| p.metadata.deletion_timestamp.is_none()) {
        let current = p.spec.as_ref().is_some_and(|s| s.containers.iter().any(|c| c.name == "app" && c.image.as_deref() == Some(rendered)));
        if !current {
            continue;
        }
        let statuses = p.status.as_ref().and_then(|s| s.container_statuses.clone()).unwrap_or_default();
        let Some(cs) = statuses.into_iter().find(|c| c.name == "app" && c.ready) else { continue };
        let d = digest_of_image_id(&cs.image_id)?;
        match &seen {
            Some(s) if *s != d => return None,
            _ => seen = Some(d),
        }
    }
    seen
}

/// 记下一条：同一引用同一摘要的不变；否则放到最前（替换同一引用的旧记录），最多留 KEEP 条
pub fn record(records: &[ImageRecord], image: &str, digest: &str, now: &str) -> Vec<ImageRecord> {
    if records.iter().any(|r| r.r#ref == image && r.digest == digest) {
        return records.to_vec();
    }
    let mut out = vec![ImageRecord { r#ref: image.to_string(), digest: digest.to_string(), first_seen: Some(now.to_string()) }];
    out.extend(records.iter().filter(|r| r.r#ref != image).cloned());
    out.truncate(KEEP);
    out
}

/// 拆开镜像引用：(仓库地址, 仓库内路径, 标签)。带摘要的不需要核对，返回 None
pub fn parse_ref(image: &str) -> Option<(String, String, String)> {
    if has_digest(image) {
        return None;
    }
    let (host, rest) = match image.split_once('/') {
        Some((h, r)) if h.contains('.') || h.contains(':') || h == "localhost" => (h.to_string(), r.to_string()),
        _ => ("docker.io".to_string(), image.to_string()),
    };
    // 标签在最后一段的冒号后面；最后一段没有冒号的是 latest
    let (repo, tag) = match rest.rsplit_once(':') {
        Some((r, t)) if !t.contains('/') => (r.to_string(), t.to_string()),
        _ => (rest.clone(), "latest".to_string()),
    };
    let (host, repo) = if host == "docker.io" {
        ("registry-1.docker.io".to_string(), if repo.contains('/') { repo } else { format!("library/{repo}") })
    } else {
        (host, repo)
    };
    Some((host, repo, tag))
}

type Https = Client<hyper_rustls::HttpsConnector<HttpConnector>, Empty<Bytes>>;

fn https_client() -> Result<Https, String> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned());
    let tls = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS 配置失败：{e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let https = hyper_rustls::HttpsConnectorBuilder::new().with_tls_config(tls).https_only().enable_http1().build();
    Ok(Client::builder(hyper_util::rt::TokioExecutor::new()).build(https))
}

/// `WWW-Authenticate: Bearer realm="…",service="…",scope="…"` 拆成键值
fn bearer_params(h: &str) -> Vec<(String, String)> {
    let Some(rest) = h.strip_prefix("Bearer ") else { return Vec::new() };
    rest.split(',')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().trim_matches('"').to_string()))
        .collect()
}

async fn anonymous_token(client: &Https, challenge: &str) -> Result<String, String> {
    let p = bearer_params(challenge);
    let get = |k: &str| p.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let realm = get("realm").ok_or("仓库要求登录")?;
    let mut url = realm;
    let query: Vec<String> = ["service", "scope"].iter().filter_map(|k| get(k).map(|v| format!("{k}={v}"))).collect();
    if !query.is_empty() {
        url = format!("{url}?{}", query.join("&"));
    }
    let uri: hyper::Uri = url.parse().map_err(|e| format!("认证地址无效：{e}"))?;
    let resp = client.get(uri).await.map_err(|e| format!("取匿名令牌失败：{e}"))?;
    if !resp.status().is_success() {
        return Err(format!("取匿名令牌失败：{}", resp.status()));
    }
    let body = http_body_util::BodyExt::collect(resp.into_body()).await.map_err(|e| e.to_string())?.to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
    v["token"].as_str().or(v["access_token"].as_str()).map(String::from).ok_or_else(|| "认证服务没有返回令牌".into())
}

async fn head_manifest(client: &Https, url: &str, token: Option<&str>) -> Result<hyper::Response<hyper::body::Incoming>, String> {
    let mut req = hyper::Request::head(url).header(hyper::header::ACCEPT, MANIFEST_TYPES);
    if let Some(t) = token {
        req = req.header(hyper::header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let req = req.body(Empty::<Bytes>::new()).map_err(|e| e.to_string())?;
    client.request(req).await.map_err(|e| format!("连不上镜像仓库：{e}"))
}

async fn lookup(image: &str) -> Result<String, String> {
    let (host, repo, tag) = parse_ref(image).ok_or("引用带摘要，不需要核对")?;
    let client = https_client()?;
    let url = format!("https://{host}/v2/{repo}/manifests/{tag}");
    let mut resp = head_manifest(&client, &url, None).await?;
    if resp.status() == hyper::StatusCode::UNAUTHORIZED {
        let challenge = resp.headers().get(hyper::header::WWW_AUTHENTICATE).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
        let token = anonymous_token(&client, &challenge).await?;
        resp = head_manifest(&client, &url, Some(&token)).await?;
    }
    if !resp.status().is_success() {
        return Err(format!("镜像仓库返回 {}", resp.status()));
    }
    let d = resp.headers().get("docker-content-digest").and_then(|v| v.to_str().ok()).unwrap_or_default();
    if valid_digest(d) { Ok(d.to_string()) } else { Err("镜像仓库没有给出摘要".into()) }
}

/// 标签现在在仓库里指向的摘要；读不到（私有仓库、仓库不可达、超时）返回说明
pub async fn registry_digest(image: &str) -> Result<String, String> {
    tokio::time::timeout(REGISTRY_TIMEOUT, lookup(image)).await.unwrap_or_else(|_| Err("核对镜像仓库超时".into()))
}

/// 计划里要写明的提醒：标签已被重新指向。`records` 是现有 App 状态里的记录
pub async fn retag_note(image: &str, records: &[ImageRecord]) -> Option<String> {
    let rec = records.iter().find(|r| r.r#ref == image && !has_digest(image))?;
    let now = registry_digest(image).await.ok()?;
    (now != rec.digest).then(|| {
        format!(
            "镜像标签 {image} 已被重新指向：本平台运行过的是 {}，仓库里现在是 {}。本计划仍按运行过的 {} 发布；要用新内容，请改用新标签或在 image 里写明摘要",
            short(&rec.digest),
            short(&now),
            short(&rec.digest)
        )
    })
}

fn short(d: &str) -> &str {
    &d[..d.len().min(19)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const A: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn rec(r: &str, d: &str) -> ImageRecord {
        ImageRecord { r#ref: r.into(), digest: d.into(), first_seen: None }
    }

    #[test]
    fn pins_recorded_tags_only() {
        let recs = vec![rec("web:stable", A)];
        assert_eq!(pinned("web:stable", &recs), format!("web:stable@{A}"));
        assert_eq!(pinned("web:v2", &recs), "web:v2");
        let explicit = format!("web:stable@{B}");
        assert_eq!(pinned(&explicit, &recs), explicit);
    }

    #[test]
    fn reads_repo_digest_from_image_id() {
        assert_eq!(digest_of_image_id(&format!("docker.io/library/nginx@{A}")), Some(A.to_string()));
        // 只有本地镜像编号的不算仓库摘要
        assert_eq!(digest_of_image_id(A), None);
        assert_eq!(digest_of_image_id("x@sha256:short"), None);
    }

    fn pod(image: &str, ready: bool, id: &str) -> Pod {
        serde_json::from_value(json!({
            "metadata": { "name": "p" },
            "spec": { "containers": [ { "name": "app", "image": image } ] },
            "status": { "containerStatuses": [ { "name": "app", "image": image, "imageID": id, "ready": ready, "restartCount": 0 } ] }
        }))
        .unwrap()
    }

    #[test]
    fn observes_only_the_current_version() {
        let old = pod("web:v1", true, &format!("r/web@{B}"));
        let new = pod("web:v2", true, &format!("r/web@{A}"));
        let starting = pod("web:v2", false, "");
        assert_eq!(observed_digest("web:v2", &[old.clone(), new.clone(), starting]), Some(A.to_string()));
        assert_eq!(observed_digest("web:v3", &[old, new.clone()]), None);
        // 同一版本的副本拉到了不同内容（标签恰在滚动中途被改）：不记
        let other = pod("web:v2", true, &format!("r/web@{B}"));
        assert_eq!(observed_digest("web:v2", &[new, other]), None);
    }

    #[test]
    fn records_newest_first_and_bounded() {
        let mut recs = Vec::new();
        for i in 0..12 {
            recs = record(&recs, &format!("web:v{i}"), A, "t");
        }
        assert_eq!(recs.len(), KEEP);
        assert_eq!(recs[0].r#ref, "web:v11");
        // 同一引用同一摘要：不变
        assert_eq!(record(&recs, "web:v11", A, "t2"), recs);
        // 同一引用换了摘要（写明摘要以外的途径不会发生，防御）：替换并提前
        let r = record(&recs, "web:v5", B, "t3");
        assert_eq!((r[0].r#ref.as_str(), r[0].digest.as_str()), ("web:v5", B));
        assert_eq!(r.iter().filter(|x| x.r#ref == "web:v5").count(), 1);
    }

    #[test]
    fn parses_references() {
        assert_eq!(parse_ref("nginx:1.27"), Some(("registry-1.docker.io".into(), "library/nginx".into(), "1.27".into())));
        assert_eq!(parse_ref("bitnami/redis"), Some(("registry-1.docker.io".into(), "bitnami/redis".into(), "latest".into())));
        assert_eq!(parse_ref("ghcr.io/a/b:v1"), Some(("ghcr.io".into(), "a/b".into(), "v1".into())));
        assert_eq!(parse_ref("reg.local:5000/h3/web"), Some(("reg.local:5000".into(), "h3/web".into(), "latest".into())));
        assert_eq!(parse_ref(&format!("nginx@{A}")), None);
    }

    #[test]
    fn parses_bearer_challenge() {
        let p = bearer_params(
            r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/nginx:pull""#,
        );
        assert_eq!(p[0], ("realm".into(), "https://auth.docker.io/token".into()));
        assert_eq!(p[2], ("scope".into(), "repository:library/nginx:pull".into()));
    }
}
