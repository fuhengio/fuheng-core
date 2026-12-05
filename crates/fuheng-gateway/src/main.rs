// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 符衡入口网关基础版。
//!
//! 监听 HTTP 与 HTTPS，按 Route 的 status（内核解析好的域名、后端、证书）转发到集群内的服务；
//! HTTPS 按域名（SNI）选证书；启用 TLS 的入口把 HTTP 请求重定向到 HTTPS；按入口限流。
//! HTTP 上应答公共证书机构的 HTTP-01 验证（令牌由内核写在 ConfigMap fuheng-acme-challenges 里）。

mod fair;
mod table;

use std::{
    collections::HashMap,
    convert::Infallible,
    net::SocketAddr,
    sync::{Arc, RwLock},
    time::Duration,
};

use anyhow::Result;
use bytes::Bytes;
use fuheng_api::Route;
use futures::{FutureExt, StreamExt};
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::{
    Request, Response, StatusCode,
    body::Incoming,
    header::{self, HeaderValue},
    service::service_fn,
};
use hyper_util::{
    client::legacy::{Client as HttpClient, connect::HttpConnector},
    rt::{TokioExecutor, TokioIo},
};
use k8s_openapi::api::core::v1::{ConfigMap, Secret};
use kube::{
    Api, Client,
    runtime::{reflector, watcher},
};
use rustls::{
    ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    server::{ClientHello, ResolvesServerCert},
    sign::CertifiedKey,
};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tracing::{info, warn};

use table::Table;

type Body = BoxBody<Bytes, hyper::Error>;

/// 按域名选证书
#[derive(Debug, Default)]
struct Certs(RwLock<HashMap<String, Arc<CertifiedKey>>>);

impl ResolvesServerCert for Certs {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let name = hello.server_name()?.to_ascii_lowercase();
        self.0.read().ok()?.get(&name).cloned()
    }
}

/// 内核写入验证令牌的 ConfigMap
const CHALLENGES: (&str, &str) = ("fuheng-system", "fuheng-acme-challenges");
const CHALLENGE_PREFIX: &str = "/.well-known/acme-challenge/";

struct State {
    table: RwLock<Arc<Table>>,
    /// HTTP-01 验证：令牌 → 应答内容
    challenges: RwLock<HashMap<String, String>>,
    certs: Arc<Certs>,
    client: HttpClient<HttpConnector, Body>,
    fair: fair::Fairness,
}

fn text(status: StatusCode, msg: &str) -> Response<Body> {
    let mut r = Response::new(Full::new(Bytes::from(msg.to_string())).map_err(|never| match never {}).boxed());
    *r.status_mut() = status;
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
    r
}

/// 握手或转发超过这个时长记一条警告
const SLOW: Duration = Duration::from_secs(1);

/// 逐跳头部不转发（RFC 9110 7.6.1）
const HOP_BY_HOP: &[&str] =
    &["connection", "keep-alive", "proxy-authenticate", "proxy-authorization", "te", "trailer", "transfer-encoding", "upgrade"];

async fn handle(state: Arc<State>, mut req: Request<Incoming>, https: bool, peer: SocketAddr) -> Result<Response<Body>, Infallible> {
    let path_q = req.uri().path_and_query().map(|p| p.as_str().to_string()).unwrap_or_else(|| "/".into());
    if req.uri().path() == "/.fuheng/healthz" {
        return Ok(text(StatusCode::OK, "ok"));
    }
    // 证书机构的验证请求走 HTTP，不能被重定向到 HTTPS；任何域名都要应答（入口可能刚建好还没进转发表）
    if !https && let Some(token) = req.uri().path().strip_prefix(CHALLENGE_PREFIX) {
        let answer = state.challenges.read().expect("验证令牌").get(token).cloned();
        return Ok(match answer {
            Some(a) => {
                info!(token, "应答证书机构的验证");
                let mut r = text(StatusCode::OK, &a);
                r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
                r
            }
            None => text(
                StatusCode::NOT_FOUND,
                "没有这个验证令牌
",
            ),
        });
    }
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(String::from)
        .or_else(|| req.uri().host().map(String::from))
        .unwrap_or_default();
    let host = host.rsplit_once(':').map(|(h, _)| h.to_string()).unwrap_or(host).to_ascii_lowercase();
    let table = state.table.read().expect("转发表").clone();
    let Some(entry) = table.lookup(&host, req.uri().path()).cloned() else {
        return Ok(text(StatusCode::NOT_FOUND, &format!("符衡入口网关：没有找到 {host} 对应的入口\n")));
    };
    if entry.tls && !https {
        let mut r = text(StatusCode::PERMANENT_REDIRECT, "");
        if let Ok(v) = HeaderValue::from_str(&format!("https://{host}{path_q}")) {
            r.headers_mut().insert(header::LOCATION, v);
        }
        return Ok(r);
    }
    if entry.limiter.as_ref().is_some_and(|l| !l.allow()) {
        return Ok(text(StatusCode::TOO_MANY_REQUESTS, "请求过于频繁，请稍后再试\n"));
    }
    // 按租户公平分配：网关吃紧时，超出份额的租户排队（H5）
    if !state.fair.admit(&entry.tenant).await {
        return Ok(text(StatusCode::SERVICE_UNAVAILABLE, "该应用当前请求过多，请稍后再试\n"));
    }
    let Ok(uri) = format!("http://{}{path_q}", entry.backend).parse() else {
        return Ok(text(StatusCode::BAD_REQUEST, "请求地址不合法\n"));
    };
    *req.uri_mut() = uri;
    let h = req.headers_mut();
    for name in HOP_BY_HOP {
        h.remove(*name);
    }
    let xff = match h.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        Some(prev) => format!("{prev}, {}", peer.ip()),
        None => peer.ip().to_string(),
    };
    if let Ok(v) = HeaderValue::from_str(&xff) {
        h.insert("x-forwarded-for", v);
    }
    h.insert("x-forwarded-proto", HeaderValue::from_static(if https { "https" } else { "http" }));
    if let Ok(v) = HeaderValue::from_str(&host) {
        h.insert("x-forwarded-host", v);
    }
    let started = std::time::Instant::now();
    // GET、HEAD 不带请求体且可重复：连不上后端（例如连到正在退出的 Pod）时换一条连接重试一次
    let idempotent = matches!(*req.method(), hyper::Method::GET | hyper::Method::HEAD);
    let res = if idempotent {
        let (parts, _) = req.into_parts();
        let empty = || http_body_util::Empty::<Bytes>::new().map_err(|never| match never {}).boxed();
        let first = state.client.request(Request::from_parts(parts.clone(), empty())).await;
        match first {
            Err(e) if e.is_connect() => {
                tracing::debug!(route = %entry.route, error = %e, "连接后端失败，重试一次");
                state.client.request(Request::from_parts(parts, empty())).await
            }
            other => other,
        }
    } else {
        state.client.request(req.map(|b| b.boxed())).await
    };
    let spent = started.elapsed();
    state.fair.record(&entry.tenant, spent);
    if spent > SLOW {
        warn!(route = %entry.route, backend = %entry.backend, ms = spent.as_millis() as u64, "转发慢");
    }
    match res {
        Ok(resp) => Ok(resp.map(|b| b.boxed())),
        Err(e) => {
            warn!(route = %entry.route, backend = %entry.backend, error = %e, "后端不可达");
            Ok(text(StatusCode::BAD_GATEWAY, "后端服务暂不可达\n"))
        }
    }
}

async fn serve(listener: TcpListener, state: Arc<State>, tls: Option<TlsAcceptor>) {
    loop {
        let Ok((stream, peer)) = listener.accept().await else { continue };
        let state = state.clone();
        let tls = tls.clone();
        tokio::spawn(async move {
            let https = tls.is_some();
            let svc = service_fn(move |req| handle(state.clone(), req, https, peer));
            let builder = hyper::server::conn::http1::Builder::new();
            let res = match tls {
                Some(acc) => {
                    // 握手慢或失败时记一笔，便于区分"网关没收到/没处理"和"后端慢"
                    let t0 = std::time::Instant::now();
                    let r = tokio::time::timeout(Duration::from_secs(10), acc.accept(stream)).await;
                    let spent = t0.elapsed();
                    match r {
                        Ok(Ok(s)) => {
                            if spent > SLOW {
                                warn!(%peer, ms = spent.as_millis() as u64, "TLS 握手慢");
                            }
                            builder.serve_connection(TokioIo::new(s), svc).await
                        }
                        Ok(Err(e)) => {
                            tracing::debug!(%peer, error = %e, "TLS 握手失败");
                            return;
                        }
                        Err(_) => {
                            warn!(%peer, "TLS 握手 10 秒未完成");
                            return;
                        }
                    }
                }
                None => builder.serve_connection(TokioIo::new(stream), svc).await,
            };
            if let Err(e) = res {
                tracing::debug!(error = %e, "连接结束");
            }
        });
    }
}

/// 读证书 Secret 并转成 rustls 能用的形式
fn certified(secret: &Secret) -> Option<Arc<CertifiedKey>> {
    let d = secret.data.as_ref()?;
    let crt = &d.get("tls.crt")?.0;
    let key = &d.get("tls.key")?.0;
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(crt).filter_map(|c| c.ok()).collect();
    let key = PrivateKeyDer::from_pem_slice(key).ok()?;
    let signing = rustls::crypto::ring::sign::any_supported_type(&key).ok()?;
    Some(Arc::new(CertifiedKey::new(certs, signing)))
}

/// 监听的事件是否意味着本地缓存已是完整、最新的 Route 列表
///
/// 初次列出（以及断线重连后的重新列出）期间，对象先进缓冲，收到 InitDone 才一起写进缓存；
/// 只在带对象的事件上重建会错过 InitDone，网关重启后转发表一直是空的（2026-12-02 云上测量时发现）
fn store_settled(ev: &watcher::Event<Route>) -> bool {
    matches!(ev, watcher::Event::InitDone | watcher::Event::Apply(_) | watcher::Event::Delete(_))
}

/// Route 有变化时重建转发表，并按需加载证书；另外每分钟核对一次，证书续签后也能换上
async fn sync(client: Client, state: Arc<State>) {
    let (reader, writer) = reflector::store::<Route>();
    let stream = reflector(writer, watcher(Api::<Route>::all(client.clone()), watcher::Config::default()));
    let mut stream = std::pin::pin!(stream);
    let mut resync = tokio::time::interval(Duration::from_secs(60));
    let mut loaded: HashMap<(String, String), String> = HashMap::new(); // Secret → resourceVersion
    loop {
        tokio::select! {
            ev = stream.next() => match ev {
                None => break,
                Some(Err(e)) => {
                    warn!(error = %e, "监听 Route 出错，稍后重试");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
                Some(Ok(ev)) if !store_settled(&ev) => continue,
                Some(Ok(_)) => {}
            },
            // 缓存还没完成初次列出时不重建，免得用空表覆盖
            _ = resync.tick() => if reader.wait_until_ready().now_or_never().is_none() { continue },
        }
        let routes: Vec<Route> = reader.state().iter().map(|r| (**r).clone()).collect();
        let old = state.table.read().expect("转发表").clone();
        let table = Table::build(&routes, &old);
        let mut certs = HashMap::new();
        for (host, entries) in &table.by_host {
            let Some((ns, name)) = entries.iter().find_map(|e| e.tls_secret.clone()) else { continue };
            match Api::<Secret>::namespaced(client.clone(), &ns).get_opt(&name).await {
                Ok(Some(s)) => match certified(&s) {
                    Some(ck) => {
                        let rv = s.metadata.resource_version.clone().unwrap_or_default();
                        if loaded.get(&(ns.clone(), name.clone())) != Some(&rv) {
                            info!(%host, secret = %format!("{ns}/{name}"), "已加载证书");
                            loaded.insert((ns.clone(), name.clone()), rv);
                        }
                        certs.insert(host.clone(), ck);
                    }
                    None => warn!(%host, "证书无法解析"),
                },
                Ok(None) => warn!(%host, "证书 Secret 不存在"),
                Err(e) => warn!(%host, error = %e, "读取证书失败"),
            }
        }
        let hosts = table.by_host.len();
        *state.certs.0.write().expect("证书表") = certs;
        *state.table.write().expect("转发表") = Arc::new(table);
        tracing::debug!(hosts, "转发表已更新");
    }
}

/// 跟踪内核写入的验证令牌
async fn sync_challenges(client: Client, state: Arc<State>) {
    let api: Api<ConfigMap> = Api::namespaced(client, CHALLENGES.0);
    let cfg = watcher::Config::default().fields(&format!("metadata.name={}", CHALLENGES.1));
    let mut stream = std::pin::pin!(watcher(api, cfg));
    while let Some(ev) = stream.next().await {
        let data = match ev {
            Ok(watcher::Event::Apply(cm) | watcher::Event::InitApply(cm)) => cm.data.unwrap_or_default(),
            Ok(watcher::Event::Delete(_)) => Default::default(),
            Ok(_) => continue,
            Err(e) => {
                warn!(error = %e, "监听验证令牌出错，稍后重试");
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        *state.challenges.write().expect("验证令牌") = data.into_iter().collect();
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,kube=warn".into()))
        .with_target(false)
        .init();
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = Client::try_default().await?;
    let certs = Arc::new(Certs::default());
    let state = Arc::new(State {
        table: RwLock::new(Arc::new(Table::default())),
        challenges: RwLock::new(HashMap::new()),
        certs: certs.clone(),
        client: {
            // 连接后端最多等 1 秒：连到已经不在的 Pod 时尽快失败，由上面的重试换一条连接
            let mut conn = HttpConnector::new();
            conn.set_connect_timeout(Some(Duration::from_secs(1)));
            conn.set_nodelay(true);
            HttpClient::builder(TokioExecutor::new()).pool_idle_timeout(Duration::from_secs(30)).build(conn)
        },
        fair: fair::Fairness::new(fair::Config::from_env()),
    });
    // 周期性统计各租户速率与转发耗时，吃紧时给超出份额的租户限速
    let ticker = state.clone();
    tokio::spawn(async move {
        let mut iv = tokio::time::interval(ticker.fair.config().tick);
        let mut last = Vec::new();
        loop {
            iv.tick().await;
            let t = ticker.fair.tick(std::time::Instant::now());
            let now: Vec<String> = t.limited.iter().map(|(n, _)| n.clone()).collect();
            if now != last {
                info!(saturated = t.saturated, limited = ?t.limited, "按租户限速变化");
                last = now;
            }
        }
    });
    let mut cfg = ServerConfig::builder().with_no_client_auth().with_cert_resolver(certs);
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(cfg));

    let http_port: u16 = std::env::var("HTTP_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(8080);
    let https_port: u16 = std::env::var("HTTPS_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(8443);
    let http = TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], http_port))).await?;
    let https = TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], https_port))).await?;
    info!(http_port, https_port, version = env!("CARGO_PKG_VERSION"), "符衡入口网关已启动");
    // 三个循环各自成任务：转发表重建（读证书、解析）期间不耽误接入新连接
    tokio::spawn(sync_challenges(client.clone(), state.clone()));
    let mut sync_task = tokio::spawn(sync(client, state.clone()));
    let mut http_task = tokio::spawn(serve(http, state.clone(), None));
    let mut https_task = tokio::spawn(serve(https, state, Some(acceptor)));
    tokio::select! {
        r = &mut sync_task => warn!(?r, "转发表同步结束"),
        r = &mut http_task => warn!(?r, "HTTP 接入结束"),
        r = &mut https_task => warn!(?r, "HTTPS 接入结束"),
        _ = tokio::signal::ctrl_c() => info!("入口网关退出"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebuilds_after_initial_list_and_on_changes() {
        let r: Route = serde_json::from_value(serde_json::json!({
            "apiVersion": "fuheng.dev/v0", "kind": "Route", "metadata": { "name": "web", "namespace": "ns" },
            "spec": { "type": "http", "target": { "app": "web", "port": "http" } }
        }))
        .unwrap();
        assert!(store_settled(&watcher::Event::InitDone), "初次列出完成后必须重建（重启后转发表不能是空的）");
        assert!(store_settled(&watcher::Event::Apply(r.clone())));
        assert!(store_settled(&watcher::Event::Delete(r.clone())));
        assert!(!store_settled(&watcher::Event::InitApply(r)), "列出过程中缓存还不完整");
        assert!(!store_settled(&watcher::Event::Init));
    }
}
