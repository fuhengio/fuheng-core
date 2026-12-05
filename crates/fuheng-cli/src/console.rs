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

const STYLE: &str = "body{font-family:system-ui,'PingFang SC','Microsoft YaHei',sans-serif;max-width:860px;margin:24px auto;padding:0 16px;color:#111418;line-height:1.7}\
h1{font-size:22px}h2{font-size:17px;margin-top:28px}table{border-collapse:collapse;width:100%}td,th{border-bottom:1px solid #ddd;padding:6px 8px;text-align:left;font-size:14px}\
pre{background:#f6f7f8;padding:12px;white-space:pre-wrap;font-size:13px}.wait{color:#C8332B;font-weight:600}\
.card{border:1px solid #ddd;border-radius:8px;padding:12px 16px;margin:12px 0}.card.todo{border-color:#C8332B}\
.plain{white-space:pre-wrap;font-size:16px}.muted{color:#667;font-size:13px}\
button{padding:10px 24px;margin-right:12px;font-size:16px;border-radius:6px;border:1px solid #999;cursor:pointer}\
button.yes{background:#1f7a3a;color:#fff;border-color:#1f7a3a}input[type=text]{width:70%;padding:6px}\
details{margin-top:24px}summary{cursor:pointer;color:#667}";

fn page(title: &str, body: &str) -> Html<String> {
    page_with(title, body, "")
}

/// head 里可以附加内容，如进行中时自动刷新
fn page_with(title: &str, body: &str, head: &str) -> Html<String> {
    Html(format!(
        "<!doctype html><html lang=\"zh-CN\"><meta charset=\"utf-8\">{head}<title>{t} · 符衡</title><style>{STYLE}</style><body>{body}</body></html>",
        t = esc(title)
    ))
}

/// 提交者的大白话：AI 助手提交的写明代表谁
fn by_plain(st: &fuheng_api::plan::PlanStatus) -> String {
    match &st.created_by {
        Some(b) if b.kind == "agent" || b.id.starts_with("system:serviceaccount:") => {
            format!("AI 助手{}", b.on_behalf_of.as_ref().map(|o| format!("（替 {o} 办）")).unwrap_or_default())
        }
        Some(b) => b.id.clone(),
        None => String::new(),
    }
}

/// 生成时间说成“几分钟前”，避开时区
fn time_plain(t: &str) -> String {
    use k8s_openapi::jiff::Timestamp;
    let Ok(at) = t.parse::<Timestamp>() else { return t.to_string() };
    let secs = Timestamp::now().as_second() - at.as_second();
    match secs {
        ..60 => "刚刚".into(),
        60..3600 => format!("{} 分钟前", secs / 60),
        3600..86400 => format!("{} 小时前", secs / 3600),
        _ => format!("{} 天前", secs / 86400),
    }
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
    let mut items: Vec<(bool, String, String)> = plans
        .iter()
        .map(|p| {
            let st = p.status.clone().unwrap_or_default();
            let waiting = st.state() == "pending_approval" && p.spec.approval.is_none();
            let link = format!("/plan/{}/{}", esc(&p.namespace().unwrap_or_default()), esc(&p.name_any()));
            let html = if waiting {
                format!(
                    "<div class=\"card todo\"><div class=\"plain\">{}</div>\
                     <p class=\"muted\">{} 提交，{}</p><p><a href=\"{link}\"><button class=\"yes\" type=\"button\">查看并确认</button></a></p></div>",
                    esc(&plans::plain_summary(p)),
                    esc(&by_plain(&st)),
                    esc(&time_plain(st.created_at.as_deref().unwrap_or(""))),
                )
            } else {
                let what = st
                    .changes
                    .iter()
                    .map(|c| c.object.name.clone())
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>()
                    .join("、");
                let env = st.scope.as_ref().and_then(|s| s.env.as_deref()).map(plans::env_plain).unwrap_or("");
                let env = env.split('（').next().unwrap_or("");
                format!(
                    "<tr><td>{}</td><td>{}{}</td><td>{}</td><td><a href=\"{link}\">详情</a></td></tr>",
                    esc(&time_plain(st.created_at.as_deref().unwrap_or(""))),
                    esc(env),
                    if what.is_empty() { String::new() } else { format!("：{}", esc(&what)) },
                    esc(plans::state_plain(st.state())),
                )
            };
            (waiting, st.created_at.clone().unwrap_or_default(), html)
        })
        .collect();
    items.sort_by(|a, b| b.1.cmp(&a.1));
    let todo: String = items.iter().filter(|r| r.0).map(|r| r.2.clone()).collect();
    let done: String = items.iter().filter(|r| !r.0).take(30).map(|r| r.2.clone()).collect();
    let todo = if todo.is_empty() {
        "<p>现在没有要你确认的事。AI 助手准备好新的改动后，会出现在这里（页面每 10 秒自动刷新）。</p>".to_string()
    } else {
        todo
    };
    let body = format!(
        "<h1>符衡 · 等你确认的事</h1><p class=\"muted\">AI 助手做的改动里，需要你点头的会出现在这里。只有你能同意，AI 助手不能替你同意。</p>\
         <h2>等你确认</h2>{todo}<h2>最近的记录</h2><table><tr><th>时间</th><th>内容</th><th>结果</th><th></th></tr>{done}</table>\
         <p class=\"muted\">当前登录身份：{}</p>",
        esc(&app.user)
    );
    page_with("等你确认的事", &body, "<meta http-equiv=\"refresh\" content=\"10\">").into_response()
}

async fn show(State(app): State<Arc<App>>, Path((ns, id)): Path<(String, String)>) -> Response {
    let p = match Api::<Plan>::namespaced(app.client.clone(), &ns).get(&id).await {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    let st = p.status.clone().unwrap_or_default();
    let waiting = st.state() == "pending_approval" && p.spec.approval.is_none();
    let mut body = format!(
        "<p><a href=\"/\">← 返回</a></p><h1>{}</h1><div class=\"card{}\"><div class=\"plain\">{}</div></div>",
        esc(plans::state_plain(st.state())),
        if waiting { " todo" } else { "" },
        esc(&plans::plain_summary(&p))
    );
    let mut head = "";
    if waiting {
        let hash = esc(st.hash.as_deref().unwrap_or(""));
        body.push_str(&format!(
            "<form method=\"post\" action=\"/plan/{ns}/{id}/decide\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\"><input type=\"hidden\" name=\"hash\" value=\"{hash}\">\
             <p>点“同意”，平台就会按上面说的去做；点“不同意”，什么都不会改。</p>\
             <p>备注（可以不填，会记在这次的记录里）：<input type=\"text\" name=\"comment\"></p>\
             <button class=\"yes\" name=\"decision\" value=\"approve\">同意，开始做</button><button name=\"decision\" value=\"reject\">不同意</button></form>",
            ns = esc(&ns),
            id = esc(&id),
            csrf = esc(&app.csrf),
        ));
    } else if matches!(st.state(), "draft" | "approved" | "executing" | "rolling_back")
        || (p.spec.approval.is_some() && st.state() == "pending_approval")
    {
        body.push_str("<p class=\"muted\">正在进行，页面每 5 秒自动刷新。做完后回到 AI 助手那里继续就行。</p>");
        head = "<meta http-equiv=\"refresh\" content=\"5\">";
    } else if st.state() == "succeeded" {
        body.push_str("<p>已经做好了。回到 AI 助手那里，它会告诉你怎么打开、怎么试。</p>");
    }
    body.push_str(&format!(
        "<details><summary>技术细节（给技术人员看，可以不看）</summary><pre>{}</pre>\
         <p class=\"muted\">同意即表示以 {} 的身份批准这一份计划（编号 {}，哈希 {}）。</p></details>",
        esc(&plans::format_plan(&p)),
        esc(&app.user),
        esc(&id),
        esc(st.hash.as_deref().unwrap_or("")),
    ));
    page_with(plans::state_plain(st.state()), &body, head).into_response()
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
