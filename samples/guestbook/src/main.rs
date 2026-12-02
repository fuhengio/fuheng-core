// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 示例留言板。
//!
//! - 留言存在 PostgreSQL，首页访问次数用缓存（Redis 协议）计数。
//! - 不用配置：从平台注入的 FUHENG_<名称>_URL 里按协议认出数据库和缓存，名称随便起；
//!   也可以用 DATABASE_URL、REDIS_URL 直接指定。
//! - 缓存连不上时页面照常工作，访问次数显示为"暂不可用"；数据库连不上时健康检查失败。

mod kv;

use std::{env, sync::Arc, time::Duration};

use axum::{
    Form, Router,
    extract::State,
    http::StatusCode,
    response::{Html, IntoResponse, Redirect},
    routing::get,
};
use serde::Deserialize;
use tokio::sync::Mutex;
use tokio_postgres::NoTls;
use tracing::{info, warn};

const VISITS_KEY: &str = "guestbook:visits";

struct App {
    db: Mutex<Option<tokio_postgres::Client>>,
    db_url: String,
    kv_url: Option<String>,
}

/// 按协议找连接串：先看直接指定的变量，再看平台注入的 FUHENG_*_URL
pub fn find_url(vars: &[(String, String)], direct: &str, schemes: &[&str]) -> Option<String> {
    if let Some((_, v)) = vars.iter().find(|(k, _)| k == direct) {
        return Some(v.clone());
    }
    let mut found: Vec<_> =
        vars.iter().filter(|(k, v)| k.starts_with("FUHENG_") && k.ends_with("_URL") && schemes.iter().any(|s| v.starts_with(s))).collect();
    found.sort();
    found.first().map(|(_, v)| v.clone())
}

fn escape(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '<' => "&lt;".into(),
            '>' => "&gt;".into(),
            '&' => "&amp;".into(),
            '"' => "&quot;".into(),
            '\'' => "&#39;".into(),
            c => c.to_string(),
        })
        .collect()
}

impl App {
    /// 取一个可用的数据库连接；断了就重连
    async fn db(&self) -> Result<tokio::sync::MutexGuard<'_, Option<tokio_postgres::Client>>, String> {
        let mut g = self.db.lock().await;
        if g.as_ref().is_none_or(|c| c.is_closed()) {
            let (client, conn) = tokio_postgres::connect(&self.db_url, NoTls).await.map_err(|e| format!("连不上数据库：{e}"))?;
            tokio::spawn(async move {
                if let Err(e) = conn.await {
                    warn!(error = %e, "数据库连接断开");
                }
            });
            client
                .batch_execute(
                    "CREATE TABLE IF NOT EXISTS messages (
                        id BIGSERIAL PRIMARY KEY,
                        name TEXT NOT NULL,
                        content TEXT NOT NULL,
                        created_at TIMESTAMPTZ NOT NULL DEFAULT now())",
                )
                .await
                .map_err(|e| format!("建表失败：{e}"))?;
            *g = Some(client);
        }
        Ok(g)
    }

    async fn count_visit(&self) -> Option<i64> {
        let url = self.kv_url.as_ref()?;
        match tokio::time::timeout(Duration::from_secs(2), kv::incr(url, VISITS_KEY)).await {
            Ok(Ok(n)) => Some(n),
            Ok(Err(e)) => {
                warn!(error = %e, "缓存不可用");
                None
            }
            Err(_) => {
                warn!("缓存应答超时");
                None
            }
        }
    }
}

async fn index(State(app): State<Arc<App>>) -> impl IntoResponse {
    let visits = app.count_visit().await;
    let rows = match app.db().await {
        Ok(g) => match g
            .as_ref()
            .expect("已连接")
            .query("SELECT name, content, created_at::text FROM messages ORDER BY id DESC LIMIT 50", &[])
            .await
        {
            Ok(rows) => rows,
            Err(e) => return (StatusCode::SERVICE_UNAVAILABLE, Html(format!("<p>读取留言失败：{}</p>", escape(&e.to_string())))),
        },
        Err(e) => return (StatusCode::SERVICE_UNAVAILABLE, Html(format!("<p>{}</p>", escape(&e)))),
    };
    let list: String = rows
        .iter()
        .map(|r| {
            let (name, content, at): (String, String, String) = (r.get(0), r.get(1), r.get(2));
            format!("<li><b>{}</b> <small>{}</small><p>{}</p></li>", escape(&name), escape(at.get(..19).unwrap_or(&at)), escape(&content))
        })
        .collect();
    let visits = visits.map(|n| n.to_string()).unwrap_or_else(|| "暂不可用".into());
    let body = format!(
        r#"<!doctype html><html lang="zh-CN"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>访客留言</title>
<style>body{{font-family:system-ui,sans-serif;max-width:640px;margin:2rem auto;padding:0 1rem;color:#222}}
form{{display:grid;gap:.5rem;margin:1rem 0}}input,textarea,button{{font:inherit;padding:.5rem}}
ul{{list-style:none;padding:0}}li{{border-top:1px solid #ddd;padding:.5rem 0}}p{{margin:.25rem 0;white-space:pre-wrap}}
.visits{{color:#666}}</style></head><body>
<h1>访客留言</h1>
<p class="visits">本页已被访问 <b id="visits">{visits}</b> 次</p>
<form method="post" action="/messages">
<input name="name" placeholder="你的名字" maxlength="40" required>
<textarea name="content" placeholder="想说点什么" maxlength="500" rows="3" required></textarea>
<button type="submit">留言</button></form>
<ul id="messages">{list}</ul></body></html>"#
    );
    (StatusCode::OK, Html(body))
}

#[derive(Deserialize)]
struct NewMessage {
    name: String,
    content: String,
}

async fn post_message(State(app): State<Arc<App>>, Form(m): Form<NewMessage>) -> impl IntoResponse {
    let name: String = m.name.trim().chars().take(40).collect();
    let content: String = m.content.trim().chars().take(500).collect();
    if name.is_empty() || content.is_empty() {
        return (StatusCode::BAD_REQUEST, "名字和内容都要填").into_response();
    }
    let res = match app.db().await {
        Ok(g) => g
            .as_ref()
            .expect("已连接")
            .execute("INSERT INTO messages (name, content) VALUES ($1, $2)", &[&name, &content])
            .await
            .map_err(|e| e.to_string()),
        Err(e) => Err(e),
    };
    match res {
        Ok(_) => Redirect::to("/").into_response(),
        Err(e) => (StatusCode::SERVICE_UNAVAILABLE, format!("保存失败：{e}")).into_response(),
    }
}

async fn healthz(State(app): State<Arc<App>>) -> impl IntoResponse {
    match app.db().await {
        Ok(g) => match g.as_ref().expect("已连接").query_one("SELECT 1", &[]).await {
            Ok(_) => (StatusCode::OK, "ok".to_string()),
            Err(e) => (StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
        },
        Err(e) => (StatusCode::SERVICE_UNAVAILABLE, e),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_target(false)
        .init();
    let vars: Vec<(String, String)> = env::vars().collect();
    let db_url = find_url(&vars, "DATABASE_URL", &["postgresql://", "postgres://"])
        .ok_or_else(|| anyhow::anyhow!("没有找到数据库：请让应用依赖一个 PostgreSQL 的 Data，或设置 DATABASE_URL"))?;
    let kv_url = find_url(&vars, "REDIS_URL", &["redis://"]);
    if kv_url.is_none() {
        warn!("没有找到缓存（依赖一个 Redis 协议的 Data，或设置 REDIS_URL）；访问次数将显示为暂不可用");
    }
    let app = Arc::new(App { db: Mutex::new(None), db_url, kv_url });
    if let Err(e) = app.db().await {
        warn!(error = %e, "启动时连不上数据库，收到请求时再试");
    }
    let router = Router::new()
        .route("/", get(index))
        .route("/messages", axum::routing::post(post_message).get(|| async { Redirect::to("/") }))
        .route("/healthz", get(healthz))
        .with_state(app);
    let port = env::var("PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(8080u16);
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    info!(port, version = env!("CARGO_PKG_VERSION"), "示例留言板已启动");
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

    fn v(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn finds_injected_urls_by_scheme() {
        let vars = v(&[
            ("FUHENG_MSG_DB_URL", "postgresql://u:p@h:5432/d"),
            ("FUHENG_COUNTER_URL", "redis://u:p@k:6379/0"),
            ("FUHENG_MSG_DB_HOST", "h"),
        ]);
        assert_eq!(find_url(&vars, "DATABASE_URL", &["postgresql://"]).as_deref(), Some("postgresql://u:p@h:5432/d"));
        assert_eq!(find_url(&vars, "REDIS_URL", &["redis://"]).as_deref(), Some("redis://u:p@k:6379/0"));
        let direct = v(&[("REDIS_URL", "redis://x"), ("FUHENG_C_URL", "redis://y")]);
        assert_eq!(find_url(&direct, "REDIS_URL", &["redis://"]).as_deref(), Some("redis://x"));
        assert!(find_url(&v(&[]), "DATABASE_URL", &["postgresql://"]).is_none());
    }

    #[test]
    fn escapes_html() {
        assert_eq!(escape("<script>\"x\"&'"), "&lt;script&gt;&quot;x&quot;&amp;&#39;");
    }
}
