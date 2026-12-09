// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 在集群里建库、建账号、开关登录。标识符和字面量都经过转义，不拼接未处理的输入。

use std::time::Duration;

use fuheng_proto::v0::error::Code;
use tokio_postgres::{Client, Config, NoTls};

use fuheng_provider_kit::OpError;

pub async fn connect(host: &str, user: &str, password: &str, database: &str) -> Result<Client, tokio_postgres::Error> {
    let mut cfg = Config::new();
    cfg.host(host).port(crate::cluster::PORT as u16).user(user).password(password).dbname(database);
    cfg.connect_timeout(Duration::from_secs(5)).application_name("fuheng-pg-hosted");
    let (client, conn) = cfg.connect(NoTls).await?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    Ok(client)
}

/// 等到能以管理员身份连上；新建的集群要先拉镜像、初始化数据目录
pub async fn wait_admin(host: &str, admin_pw: &str, timeout: Duration) -> Result<Client, OpError> {
    let start = std::time::Instant::now();
    loop {
        match connect(host, "postgres", admin_pw, "postgres").await {
            Ok(c) => return Ok(c),
            Err(e) if start.elapsed() < timeout => {
                tracing::debug!(host, error = %e, "等待数据库就绪");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(e) => return Err(OpError::retryable(Code::DeadlineExceeded, format!("数据库在 {} 秒内没有就绪：{e}", timeout.as_secs()))),
        }
    }
}

pub fn ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

pub fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// 账号不存在则建（建时禁止登录，由 Start 打开），存在则只更新口令；库不存在则建，并只允许该账号连接
pub async fn ensure_role_and_db(admin: &Client, user: &str, password: &str, database: &str) -> Result<(), OpError> {
    let exists = admin.query_opt("SELECT 1 FROM pg_roles WHERE rolname = $1", &[&user]).await?.is_some();
    if exists {
        admin.batch_execute(&format!("ALTER ROLE {} WITH PASSWORD {}", ident(user), literal(password))).await?;
    } else {
        admin.batch_execute(&format!("CREATE ROLE {} WITH NOLOGIN PASSWORD {}", ident(user), literal(password))).await?;
    }
    let db_exists = admin.query_opt("SELECT 1 FROM pg_database WHERE datname = $1", &[&database]).await?.is_some();
    if !db_exists {
        admin.batch_execute(&format!("CREATE DATABASE {} OWNER {}", ident(database), ident(user))).await?;
    }
    // 共用集群里每个库只对自己的账号开放
    admin
        .batch_execute(&format!(
            "REVOKE ALL ON DATABASE {db} FROM PUBLIC; GRANT ALL ON DATABASE {db} TO {u}; ALTER DATABASE {db} OWNER TO {u}",
            db = ident(database),
            u = ident(user)
        ))
        .await?;
    Ok(())
}

pub async fn set_login(admin: &Client, user: &str, login: bool) -> Result<(), OpError> {
    let kw = if login { "LOGIN" } else { "NOLOGIN" };
    admin.batch_execute(&format!("ALTER ROLE {} WITH {kw}", ident(user))).await?;
    Ok(())
}

/// 以业务账号实际连一次，确认它能用
pub async fn verify_user(host: &str, user: &str, password: &str, database: &str) -> Result<(), OpError> {
    let c = connect(host, user, password, database)
        .await
        .map_err(|e| OpError::retryable(Code::Unavailable, format!("业务账号无法登录 {database}：{e}")))?;
    c.query_one("SELECT 1", &[]).await?;
    Ok(())
}

pub async fn drop_db_and_role(admin: &Client, user: &str, database: &str) -> Result<(), OpError> {
    admin.batch_execute(&format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", ident(database))).await?;
    // 同一账号可能还拥有别的库（多个 Data 共用一个凭证），那时保留账号
    let owns_more =
        admin.query_opt("SELECT 1 FROM pg_database d JOIN pg_roles r ON d.datdba = r.oid WHERE r.rolname = $1", &[&user]).await?.is_some();
    if !owns_more {
        admin.batch_execute(&format!("DROP ROLE IF EXISTS {}", ident(user))).await?;
    }
    Ok(())
}

pub async fn drop_db(admin: &Client, database: &str) -> Result<(), OpError> {
    admin.batch_execute(&format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", ident(database))).await?;
    Ok(())
}

/// 建一个只对 owner 开放的空库（恢复用的旁路库、验证用的临时库）
pub async fn create_private_db(admin: &Client, database: &str, owner: &str) -> Result<(), OpError> {
    admin.batch_execute(&format!("CREATE DATABASE {} OWNER {}", ident(database), ident(owner))).await?;
    admin.batch_execute(&format!("REVOKE ALL ON DATABASE {} FROM PUBLIC", ident(database))).await?;
    Ok(())
}

/// 用恢复好的旁路库 side 替换 database（契约 L13）：先禁止新连接、断开现有连接，改名换下旧库，
/// 把旁路库改成原名，最后删掉旧库。任一步失败都把名字改回去，原库保持原样
pub async fn swap_in(admin: &Client, database: &str, side: &str, owner: &str) -> Result<(), OpError> {
    let old = format!("{}_old", &side[..side.len().min(50)]);
    let db = ident(database);
    admin.batch_execute(&format!("ALTER DATABASE {db} ALLOW_CONNECTIONS false")).await?;
    let reopen = || async {
        let _ = admin.batch_execute(&format!("ALTER DATABASE {db} ALLOW_CONNECTIONS true")).await;
    };
    let kick = admin
        .execute("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1 AND pid <> pg_backend_pid()", &[&database])
        .await;
    if let Err(e) = kick {
        reopen().await;
        return Err(e.into());
    }
    if let Err(e) = admin.batch_execute(&format!("ALTER DATABASE {db} RENAME TO {}", ident(&old))).await {
        reopen().await;
        return Err(e.into());
    }
    if let Err(e) = admin.batch_execute(&format!("ALTER DATABASE {} RENAME TO {db}", ident(side))).await {
        let _ = admin.batch_execute(&format!("ALTER DATABASE {} RENAME TO {db}", ident(&old))).await;
        reopen().await;
        return Err(e.into());
    }
    // 新库已就位：开放给业务账号，旧库删除
    admin
        .batch_execute(&format!(
            "REVOKE ALL ON DATABASE {db} FROM PUBLIC; GRANT ALL ON DATABASE {db} TO {u}; ALTER DATABASE {db} OWNER TO {u}",
            u = ident(owner)
        ))
        .await?;
    admin.batch_execute(&format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", ident(&old))).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaping() {
        assert_eq!(ident(r#"a"b"#), r#""a""b""#);
        assert_eq!(literal("it's"), "'it''s'");
    }
}
