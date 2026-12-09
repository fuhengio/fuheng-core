// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! PostgreSQL 的托管方式：共用集群里分库，或每个实例一个独立集群。

use std::{collections::HashMap, path::Path, time::Duration};

use fuheng_api::naming::{project_namespace, tenant_namespace};
use fuheng_proto::v0::{self as pb, error::Code, health_response::Status as HStatus};
use fuheng_provider_kit::{Engine, Job, Kit, OpError, Placement, k8s};

use crate::{
    cluster::{self, ClusterSpec},
    sql,
};

pub const PROVIDER: &str = "pg-hosted";
const INSTALL_TIMEOUT: Duration = Duration::from_secs(9 * 60);

pub struct Postgres;

/// 由请求算出实例应落的位置
pub fn placement_for(job: &Job) -> Placement {
    // 值为 null 的字段视同没写
    let dedicated =
        job.spec.get("instance").and_then(|v| v.as_str()) == Some("dedicated") || job.spec.get("engine").is_some_and(|v| !v.is_null());
    let (namespace, cluster) = if dedicated {
        (project_namespace(&job.tenant, &job.project, &job.env), format!("pg-{}", k8s::short_hash(&job.instance, 8)))
    } else {
        (tenant_namespace(&job.tenant), "pg-shared".to_string())
    };
    Placement {
        dedicated,
        namespace,
        cluster,
        database: format!("db_{}", k8s::short_hash(&job.instance, 12)),
        username: String::new(),
        secret_ref: job.secret_ref.clone(),
        tenant: job.tenant.clone(),
    }
}

async fn admin(kit: &Kit, p: &Placement, timeout: Duration) -> Result<tokio_postgres::Client, OpError> {
    let pw = k8s::admin_password(&kit.client, &p.namespace, &p.cluster).await?;
    sql::wait_admin(&p.host(), &pw, timeout).await
}

#[tonic::async_trait]
impl Engine for Postgres {
    fn describe(&self) -> pb::DescribeResponse {
        pb::DescribeResponse {
            provider: PROVIDER.into(),
            capability: "data.relational".into(),
            contract_version: "v0".into(),
            conformance_level: "hosted".into(),
            engine_versions: vec![cluster::ENGINE_VERSION.into()],
            actions: vec![],
            supported_methods: [
                "Describe",
                "Install",
                "Configure",
                "Start",
                "Stop",
                "Uninstall",
                "Health",
                "GetOperation",
                "Backup",
                "Restore",
                "VerifyBackup",
            ]
            .map(String::from)
            .to_vec(),
            default_resources: [("dedicated", cluster::DEDICATED_STORAGE), ("shared", cluster::SHARED_STORAGE)]
                .map(|(placement, storage)| pb::DefaultResources {
                    placement: placement.into(),
                    cpu: cluster::DEFAULT_CPU.into(),
                    memory: cluster::DEFAULT_MEMORY.into(),
                    storage: storage.into(),
                })
                .to_vec(),
        }
    }

    fn placement_for(&self, job: &Job) -> Placement {
        placement_for(job)
    }

    fn outputs(&self, p: &Placement) -> HashMap<String, String> {
        HashMap::from([
            ("host".into(), p.host()),
            ("port".into(), cluster::PORT.to_string()),
            ("database".into(), p.database.clone()),
            ("username".into(), p.username.clone()),
            ("mode".into(), if p.dedicated { "dedicated" } else { "shared" }.into()),
        ])
    }

    fn validate(&self, job: &Job) -> Result<(), OpError> {
        match job.spec.pointer("/engine/version").and_then(|v| v.as_str()) {
            Some(v) if v != cluster::ENGINE_VERSION => {
                Err(OpError::new(Code::InvalidArgument, format!("只提供 PostgreSQL {}，不支持 {v}", cluster::ENGINE_VERSION)))
            }
            _ => Ok(()),
        }
    }

    async fn install(&self, kit: &Kit, op: &str, job: &Job, p: &Placement, password: &str) -> Result<(), OpError> {
        let spec = ClusterSpec {
            namespace: p.namespace.clone(),
            name: p.cluster.clone(),
            tenant: job.tenant.clone(),
            cpu: p.dedicated.then(|| job.resources.get("cpu").cloned()).flatten(),
            memory: p.dedicated.then(|| job.resources.get("memory").cloned()).flatten(),
            storage: job
                .resources
                .get("storage")
                .cloned()
                .unwrap_or_else(|| if p.dedicated { cluster::DEDICATED_STORAGE } else { cluster::SHARED_STORAGE }.into()),
        };
        let admin_pw = cluster::ensure(&kit.client, &spec).await?;
        kit.step(op, "cluster").await;
        // 等就绪期间顺带换掉停在旧版本、起不来的 Pod，否则改回正确规格的回滚也会卡住
        let admin = fuheng_provider_kit::k8s::wait_replacing_stuck(
            &kit.client,
            &p.namespace,
            &p.cluster,
            sql::wait_admin(&p.host(), &admin_pw, INSTALL_TIMEOUT),
        )
        .await?;
        kit.step(op, "ready").await;
        sql::ensure_role_and_db(&admin, &p.username, password, &p.database).await?;
        kit.step(op, "database").await;
        Ok(())
    }

    async fn start(&self, kit: &Kit, p: &Placement, password: &str) -> Result<(), OpError> {
        let admin = admin(kit, p, Duration::from_secs(120)).await?;
        sql::set_login(&admin, &p.username, true).await?;
        sql::verify_user(&p.host(), &p.username, password, &p.database).await
    }

    async fn stop(&self, kit: &Kit, p: &Placement) -> Result<(), OpError> {
        let admin = admin(kit, p, Duration::from_secs(60)).await?;
        sql::set_login(&admin, &p.username, false).await
    }

    async fn uninstall(&self, kit: &Kit, p: &Placement, keep_data: bool) -> Result<(), OpError> {
        if keep_data {
            // 保留数据：禁止登录；独立集群停掉计算部分，数据卷留下
            if let Ok(admin) = admin(kit, p, Duration::from_secs(30)).await {
                sql::set_login(&admin, &p.username, false).await?;
            }
            if p.dedicated {
                cluster::remove(&kit.client, &p.namespace, &p.cluster, true).await?;
            }
        } else if p.dedicated {
            cluster::remove(&kit.client, &p.namespace, &p.cluster, false).await?;
        } else {
            let admin = admin(kit, p, Duration::from_secs(60)).await?;
            sql::drop_db_and_role(&admin, &p.username, &p.database).await?;
        }
        Ok(())
    }

    async fn health(&self, kit: &Kit, p: &Placement) -> Result<(HStatus, String), String> {
        let admin = admin(kit, p, Duration::from_secs(3)).await.map_err(|e| e.message)?;
        let row = admin
            .query_opt(
                "SELECT r.rolcanlogin FROM pg_database d JOIN pg_roles r ON r.rolname = $2 WHERE d.datname = $1",
                &[&p.database, &p.username],
            )
            .await
            .map_err(|e| e.to_string())?;
        match row.map(|r| r.get::<_, bool>(0)) {
            None => Err(format!("库 {} 或账号 {} 不存在", p.database, p.username)),
            Some(false) => Ok((HStatus::Degraded, "实例已停止（账号禁止登录）".to_string())),
            Some(true) => Ok((HStatus::Healthy, String::new())),
        }
    }

    fn protocol(&self) -> &'static str {
        "postgres"
    }

    async fn backup(&self, kit: &Kit, op: &str, p: &Placement, out: &Path) -> Result<(), OpError> {
        // 在数据库容器里用 pg_dump 导出（本地套接字、postgres 身份），内容经 exec 流回能力包写到备份卷
        let pod = format!("{}-0", p.cluster);
        k8s::exec_with_files(
            &kit.client,
            &p.namespace,
            &pod,
            "postgres",
            &["pg_dump", "-U", "postgres", "-Fc", "-d", &p.database],
            None,
            Some(out),
        )
        .await?;
        kit.step(op, "dumped").await;
        Ok(())
    }

    async fn restore(&self, kit: &Kit, op: &str, p: &Placement, file: &Path) -> Result<(), OpError> {
        let admin = admin(kit, p, Duration::from_secs(60)).await?;
        let side = format!("{}_r{}", p.database, k8s::short_hash(op, 8));
        // 上一次在替换中途退出：原库已改名为旧库、新名还没就位，先改回去
        let exists = |name: String| {
            let admin = &admin;
            async move { admin.query_opt("SELECT 1 FROM pg_database WHERE datname = $1", &[&name]).await.map(|r| r.is_some()) }
        };
        let old = format!("{side}_old");
        if !exists(p.database.clone()).await? && exists(old.clone()).await? {
            admin.batch_execute(&format!("ALTER DATABASE {} RENAME TO {}", sql::ident(&old), sql::ident(&p.database))).await?;
            admin.batch_execute(&format!("ALTER DATABASE {} ALLOW_CONNECTIONS true", sql::ident(&p.database))).await?;
        }
        sql::drop_db(&admin, &side).await?;
        sql::create_private_db(&admin, &side, &p.username).await?;
        kit.step(op, "side").await;
        let pod = format!("{}-0", p.cluster);
        let cmd = ["pg_restore", "-U", "postgres", "--no-owner", "--no-acl", "--exit-on-error", "--role", &p.username, "-d", &side];
        if let Err(e) = k8s::exec_with_files(&kit.client, &p.namespace, &pod, "postgres", &cmd, Some(file), None).await {
            let _ = sql::drop_db(&admin, &side).await;
            return Err(e);
        }
        kit.step(op, "restored-aside").await;
        sql::swap_in(&admin, &p.database, &side, &p.username).await?;
        kit.step(op, "swapped").await;
        Ok(())
    }

    async fn verify(&self, kit: &Kit, _op: &str, source: &Placement, file: &Path, scratch: &str) -> Result<String, OpError> {
        let admin = admin(kit, source, Duration::from_secs(60)).await?;
        let clean: String = scratch.chars().filter(|c| c.is_ascii_alphanumeric()).take(40).collect::<String>().to_lowercase();
        let name = format!("fhv_{clean}");
        sql::drop_db(&admin, &name).await?;
        sql::create_private_db(&admin, &name, "postgres").await?;
        let pod = format!("{}-0", source.cluster);
        let cmd = ["pg_restore", "-U", "postgres", "--no-owner", "--no-acl", "--exit-on-error", "-d", &name];
        let res = k8s::exec_with_files(&kit.client, &source.namespace, &pod, "postgres", &cmd, Some(file), None).await;
        let counted = match &res {
            Ok(()) => {
                let pw = k8s::admin_password(&kit.client, &source.namespace, &source.cluster).await?;
                match sql::connect(&source.host(), "postgres", &pw, &name).await {
                    Ok(c) => c
                        .query_one("SELECT count(*) FROM pg_tables WHERE schemaname NOT IN ('pg_catalog', 'information_schema')", &[])
                        .await
                        .map(|r| r.get::<_, i64>(0))
                        .map_err(OpError::from),
                    Err(e) => Err(e.into()),
                }
            }
            Err(_) => Ok(0),
        };
        let _ = sql::drop_db(&admin, &name).await;
        res?;
        let n = counted?;
        Ok(format!("恢复到临时库 {name}：{n} 张表，pg_restore 无错误，临时库已删除"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn j(spec: serde_json::Value) -> Job {
        Job {
            method: "Install".into(),
            instance: "d-0000".into(),
            tenant: "acme".into(),
            project: "shop".into(),
            env: "dev".into(),
            spec,
            secret_ref: "f-acme/x".into(),
            resources: Default::default(),
            keep_data: true,
        }
    }

    #[test]
    fn shared_goes_to_tenant_cluster() {
        let p = placement_for(&j(serde_json::json!({ "instance": "shared" })));
        assert_eq!((p.dedicated, p.namespace.as_str(), p.cluster.as_str()), (false, "f-acme", "pg-shared"));
        assert!(p.database.starts_with("db_") && p.database.len() == 15);
        assert_eq!(p.host(), "pg-shared.f-acme.svc");
    }

    #[test]
    fn dedicated_or_engine_goes_to_own_cluster() {
        let p = placement_for(&j(serde_json::json!({ "instance": "dedicated" })));
        assert_eq!(p.namespace, "f-acme-shop-dev");
        assert!(p.dedicated && p.cluster.starts_with("pg-") && p.cluster != "pg-shared");
        assert!(placement_for(&j(serde_json::json!({ "engine": { "name": "postgresql", "version": "17" } }))).dedicated);
        assert!(!placement_for(&j(serde_json::json!({ "engine": null, "instance": null }))).dedicated, "null 视同没写");
    }

    #[test]
    fn rejects_other_engine_versions() {
        assert!(Postgres.validate(&j(serde_json::json!({ "engine": { "name": "postgresql", "version": "16" } }))).is_err());
        assert!(Postgres.validate(&j(serde_json::json!({ "engine": { "name": "postgresql", "version": "17" } }))).is_ok());
    }
}
