// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! fuheng console：最简审批页。只监听本机，以当前 kubeconfig 的身份（必须是人）批准或驳回计划。
//! 页面展示由平台生成的计划内容和哈希，批准时提交页面上看到的哈希，批的就是这一份（架构文档 10.4）。
//!
//! 同一台机器上的其他进程（包括 AI 助手）也能连 127.0.0.1，所以页面不能谁连上都给看、给批：
//! - 启动时生成一次性的登录链接，只打印在终端里；打开后换成会话 Cookie（HttpOnly、SameSite=Strict），
//!   链接随即作废。没有会话的请求一律拒绝，拿不到页面里的表单令牌；
//! - 只认 Host 为 127.0.0.1 或 localhost 加本端口的请求（防 DNS 重绑定），提交时核对 Origin。
//!
//! 这防不住能读取人的 kubeconfig 的进程：它可以自己启动审批页，或直接写批准。
//! 所以 AI 助手必须以单独的系统用户运行，读不到管理员的 kubeconfig（见 fuheng agent create 的提示）。

use std::{
    collections::HashSet,
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use anyhow::{Result, bail};
use axum::{
    Form, Router,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use fuheng_api::plan::Plan;
use kube::{
    Client, ResourceExt,
    api::{Api, ListParams},
};
use serde::Deserialize;

use crate::plans;

const COOKIE: &str = "fuheng_console";

struct App {
    client: Client,
    user: String,
    port: u16,
    /// 防跨站提交：每次启动随机生成，只出现在本页的表单里
    csrf: String,
    /// 一次性登录令牌：只打印在终端里，用过即作废
    login: Mutex<Option<String>>,
    /// 已登录的会话
    sessions: Mutex<HashSet<String>>,
}

fn random_hex() -> String {
    format!("{:032x}{:032x}", rand::random::<u128>(), rand::random::<u128>())
}

/// 请求的 Host 是不是本机地址加本端口
fn host_ok(headers: &HeaderMap, port: u16) -> bool {
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or_default();
    host == format!("127.0.0.1:{port}") || host == format!("localhost:{port}")
}

/// 提交时的 Origin（浏览器会带上）必须是本页；没有 Origin 的不是浏览器表单提交，也拒绝
fn origin_ok(headers: &HeaderMap, port: u16) -> bool {
    let origin = headers.get(header::ORIGIN).and_then(|h| h.to_str().ok()).unwrap_or_default();
    origin == format!("http://127.0.0.1:{port}") || origin == format!("http://localhost:{port}")
}

fn session_of(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == COOKIE)
        .map(|(_, v)| v.to_string())
}

/// 每个请求先核对 Host；除登录链接外都要有会话，提交还要核对 Origin
async fn guard(State(app): State<Arc<App>>, req: Request, next: Next) -> Response {
    let headers = req.headers();
    if !host_ok(headers, app.port) {
        return (StatusCode::FORBIDDEN, "只接受本机地址的访问").into_response();
    }
    if req.uri().path().starts_with("/login/") {
        return next.run(req).await;
    }
    let signed_in = session_of(headers).is_some_and(|s| app.sessions.lock().unwrap().contains(&s));
    if !signed_in {
        return (
            StatusCode::UNAUTHORIZED,
            page("需要登录", "<p>请用启动审批页时终端里显示的登录链接打开。链接只能用一次；已经用过的话，请重新运行 fuheng console。</p>"),
        )
            .into_response();
    }
    if req.method() == axum::http::Method::POST && !origin_ok(headers, app.port) {
        return (StatusCode::FORBIDDEN, "提交来源不对：只接受本页发出的表单").into_response();
    }
    next.run(req).await
}

/// 打开一次性登录链接：令牌对上就作废它，发会话 Cookie
async fn login(State(app): State<Arc<App>>, Path(token): Path<String>) -> Response {
    let ok = {
        let mut l = app.login.lock().unwrap();
        if l.as_deref() == Some(token.as_str()) {
            *l = None;
            true
        } else {
            false
        }
    };
    if !ok {
        return (StatusCode::FORBIDDEN, page("链接已失效", "<p>登录链接不对或已经用过。如果不是你本人打开的，说明有别的进程抢先用了它：请关掉审批页，检查本机上运行的程序后重新运行 fuheng console。</p>"))
            .into_response();
    }
    let sid = random_hex();
    app.sessions.lock().unwrap().insert(sid.clone());
    let cookie = format!("{COOKIE}={sid}; Path=/; HttpOnly; SameSite=Strict");
    ([(header::SET_COOKIE, cookie)], Redirect::to("/")).into_response()
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

const STYLE: &str = "body{font-family:system-ui,'PingFang SC','Microsoft YaHei',sans-serif;max-width:960px;margin:24px auto;padding:0 16px;color:#111418}\
h1{font-size:20px}table{border-collapse:collapse;width:100%}td,th{border-bottom:1px solid #ddd;padding:6px 8px;text-align:left;font-size:14px}\
pre{background:#f6f7f8;padding:12px;white-space:pre-wrap}.wait{color:#C8332B;font-weight:600}\
button{padding:6px 16px;margin-right:8px}input[type=text]{width:60%}";

fn page(title: &str, body: &str) -> Html<String> {
    Html(format!(
        "<!doctype html><html lang=\"zh-CN\"><meta charset=\"utf-8\"><title>{t} · 符衡</title><style>{STYLE}</style><body>{body}</body></html>",
        t = esc(title)
    ))
}

fn fail(e: impl std::fmt::Display) -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, page("出错", &format!("<p>出错：{}</p><p><a href=\"/\">返回</a></p>", esc(&e.to_string()))))
        .into_response()
}

async fn index(State(app): State<Arc<App>>) -> Response {
    let plans = match Api::<Plan>::all(app.client.clone()).list(&ListParams::default()).await {
        Ok(l) => l.items,
        Err(e) => return fail(e),
    };
    let mut rows: Vec<(bool, String, String)> = plans
        .iter()
        .map(|p| {
            let st = p.status.clone().unwrap_or_default();
            let waiting = st.state() == "pending_approval" && p.spec.approval.is_none();
            let changes = st.changes.iter().map(|c| c.summary.clone()).collect::<Vec<_>>().join("；");
            let by = st.created_by.as_ref().map(|b| format!("{}{}", b.id, b.on_behalf_of.as_ref().map(|o| format!("（代表 {o}）")).unwrap_or_default())).unwrap_or_default();
            let row = format!(
                "<tr><td><a href=\"/plan/{ns}/{id}\">{id}</a></td><td{cls}>{state}</td><td>{by}</td><td>{created}</td><td>{changes}</td></tr>",
                ns = esc(&p.namespace().unwrap_or_default()),
                id = esc(&p.name_any()),
                cls = if waiting { " class=\"wait\"" } else { "" },
                state = esc(st.state()),
                by = esc(&by),
                created = esc(st.created_at.as_deref().unwrap_or("")),
                changes = esc(&changes),
            );
            (waiting, st.created_at.clone().unwrap_or_default(), row)
        })
        .collect();
    // 等待批准的排前面，其余按时间倒序
    rows.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    let pending = rows.iter().filter(|r| r.0).count();
    let body = format!(
        "<h1>符衡 · 计划审批</h1><p>当前身份：{}。等待批准：{pending} 个。</p>\
         <table><tr><th>计划</th><th>状态</th><th>提交者</th><th>生成时间</th><th>变更</th></tr>{}</table>",
        esc(&app.user),
        rows.into_iter().map(|r| r.2).collect::<String>()
    );
    page("计划审批", &body).into_response()
}

async fn show(State(app): State<Arc<App>>, Path((ns, id)): Path<(String, String)>) -> Response {
    let p = match Api::<Plan>::namespaced(app.client.clone(), &ns).get(&id).await {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    let st = p.status.clone().unwrap_or_default();
    let mut body = format!("<p><a href=\"/\">← 全部计划</a></p><h1>计划 {}</h1><pre>{}</pre>", esc(&id), esc(&plans::format_plan(&p)));
    if let Some(r) = &p.spec.reason {
        body.push_str(&format!("<p>变更原因：{}</p>", esc(r)));
    }
    if st.state() == "pending_approval" && p.spec.approval.is_none() {
        let hash = esc(st.hash.as_deref().unwrap_or(""));
        body.push_str(&format!(
            "<form method=\"post\" action=\"/plan/{ns}/{id}/decide\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\"><input type=\"hidden\" name=\"hash\" value=\"{hash}\">\
             <p>批准即表示以 <b>{user}</b> 的身份同意执行上面这一份计划（哈希 {hash}）。</p>\
             <p>备注：<input type=\"text\" name=\"comment\"></p>\
             <button name=\"decision\" value=\"approve\">批准</button><button name=\"decision\" value=\"reject\">驳回</button></form>",
            ns = esc(&ns),
            id = esc(&id),
            csrf = esc(&app.csrf),
            user = esc(&app.user),
        ));
    }
    page(&format!("计划 {id}"), &body).into_response()
}

#[derive(Deserialize)]
struct DecideForm {
    csrf: String,
    hash: String,
    decision: String,
    #[serde(default)]
    comment: String,
}

async fn decide(State(app): State<Arc<App>>, Path((ns, id)): Path<(String, String)>, Form(f): Form<DecideForm>) -> Response {
    if f.csrf != app.csrf {
        return (StatusCode::FORBIDDEN, "表单已失效，请刷新页面后重试").into_response();
    }
    let p = match Api::<Plan>::namespaced(app.client.clone(), &ns).get(&id).await {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    // 页面打开之后计划若被重新生成，哈希会不同：不批没看过的内容
    if p.status.as_ref().and_then(|s| s.hash.as_deref()) != Some(f.hash.as_str()) {
        return fail("计划内容在你查看之后有变化，请重新打开后再批准");
    }
    let comment = (!f.comment.trim().is_empty()).then(|| f.comment.trim().to_string());
    if let Err(e) = plans::decide(&app.client, &p, &app.user, f.decision == "approve", comment).await {
        return fail(e);
    }
    Redirect::to(&format!("/plan/{ns}/{id}")).into_response()
}

pub async fn serve(client: Client, port: u16) -> Result<()> {
    let user = plans::whoami(&client).await?;
    if user.starts_with("system:serviceaccount:") {
        bail!("审批页只能由人使用，当前身份是服务账号 {user}");
    }
    let token = random_hex();
    let app = Arc::new(App {
        client,
        user: user.clone(),
        port,
        csrf: random_hex(),
        login: Mutex::new(Some(token.clone())),
        sessions: Mutex::new(HashSet::new()),
    });
    let router = Router::new()
        .route("/", get(index))
        .route("/login/{token}", get(login))
        .route("/plan/{ns}/{id}", get(show))
        .route("/plan/{ns}/{id}/decide", post(decide))
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app);
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!("审批页（身份 {user}，按 Ctrl+C 退出）。请在浏览器里打开下面的一次性登录链接，只能用一次：");
    println!("  http://{addr}/login/{token}");
    println!("不要把这个链接交给 AI 助手；AI 助手应以单独的系统用户运行，读不到本终端和管理员的 kubeconfig。");
    axum::serve(listener, router)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(pairs: &[(header::HeaderName, &str)]) -> HeaderMap {
        let mut m = HeaderMap::new();
        for (k, v) in pairs {
            m.append(k.clone(), v.parse().unwrap());
        }
        m
    }

    #[test]
    fn only_local_host_and_origin() {
        assert!(host_ok(&h(&[(header::HOST, "127.0.0.1:8080")]), 8080));
        assert!(host_ok(&h(&[(header::HOST, "localhost:8080")]), 8080));
        assert!(!host_ok(&h(&[(header::HOST, "evil.example:8080")]), 8080));
        assert!(!host_ok(&h(&[(header::HOST, "127.0.0.1:9090")]), 8080));
        assert!(!host_ok(&HeaderMap::new(), 8080));
        assert!(origin_ok(&h(&[(header::ORIGIN, "http://127.0.0.1:8080")]), 8080));
        assert!(!origin_ok(&h(&[(header::ORIGIN, "http://evil.example")]), 8080));
        assert!(!origin_ok(&HeaderMap::new(), 8080));
    }

    #[test]
    fn session_cookie_parsed() {
        assert_eq!(session_of(&h(&[(header::COOKIE, "a=1; fuheng_console=abc; b=2")])), Some("abc".into()));
        assert_eq!(session_of(&h(&[(header::COOKIE, "a=1")])), None);
    }
}
