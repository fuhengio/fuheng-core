// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 生命周期接口的实现（托管级）。
//!
//! 实现 Describe、Install、Configure、Start、Stop、Uninstall、Health、GetOperation；
//! 其余方法按契约 L9 明确返回不支持。会改变状态的方法都是异步（L1）、幂等（L2）、
//! 同一实例串行（L10），操作记录写入 ConfigMap，重启后续跑（L3）。

use std::{collections::HashMap, sync::Arc, time::Duration};

use fuheng_api::naming::{project_namespace, tenant_namespace};
use fuheng_proto::v0::{self as pb, error::Code, health_response::Status as HStatus, operation::State};
use k8s_openapi::api::core::v1::Secret;
use kube::{Api, Client};
use sha2::{Digest, Sha256};
use tonic::{Request, Response, Status};
use tracing::{info, warn};

use crate::{
    cluster::{self, ClusterSpec},
    sql,
    store::{Admit, Job, OpError, OpRecord, Placement, Store},
};

pub const PROVIDER: &str = "pg-hosted";
const INSTALL_TIMEOUT: Duration = Duration::from_secs(9 * 60);

#[derive(Clone)]
pub struct Provider {
    pub client: Client,
    pub store: Arc<Store>,
}

fn short_hash(s: &str, n: usize) -> String {
    Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>()[..n].to_string()
}

/// 由请求算出实例应落的位置（账号名稍后从凭证里读）
fn placement_for(job: &Job) -> Placement {
    // 值为 null 的字段视同没写
    let dedicated =
        job.spec.get("instance").and_then(|v| v.as_str()) == Some("dedicated") || job.spec.get("engine").is_some_and(|v| !v.is_null());
    let (namespace, cluster) = if dedicated {
        (project_namespace(&job.tenant, &job.project, &job.env), format!("pg-{}", short_hash(&job.instance, 8)))
    } else {
        (tenant_namespace(&job.tenant), "pg-shared".to_string())
    };
    Placement {
        dedicated,
        namespace,
        cluster,
        database: format!("db_{}", short_hash(&job.instance, 12)),
        username: String::new(),
        secret_ref: job.secret_ref.clone(),
    }
}

fn outputs(p: &Placement) -> HashMap<String, String> {
    HashMap::from([
        ("host".into(), p.host()),
        ("port".into(), cluster::PORT.to_string()),
        ("database".into(), p.database.clone()),
        ("username".into(), p.username.clone()),
        ("mode".into(), if p.dedicated { "dedicated" } else { "shared" }.into()),
    ])
}

fn ctx_of(ctx: &Option<pb::OperationContext>) -> Result<pb::OperationContext, Box<pb::Operation>> {
    let c = ctx.clone().unwrap_or_default();
    if c.idempotency_key.is_empty() {
        return Err(Box::new(fuheng_proto::failed(crate::store::new_id(), Code::InvalidArgument, "缺少幂等键".into(), false)));
    }
    if c.tenant.is_empty() && !c.platform {
        return Err(Box::new(fuheng_proto::failed(crate::store::new_id(), Code::InvalidArgument, "缺少租户".into(), false)));
    }
    Ok(c)
}

fn secret_ref_of(mounts: &[pb::SecretMount]) -> String {
    mounts.iter().find(|m| m.name == "access").map(|m| m.r#ref.clone()).unwrap_or_default()
}

impl Provider {
    async fn admin_password(&self, p: &Placement) -> Result<String, OpError> {
        let s = Api::<Secret>::namespaced(self.client.clone(), &p.namespace)
            .get_opt(&format!("{}-admin", p.cluster))
            .await?
            .ok_or_else(|| OpError::new(Code::PreconditionFailed, "集群的管理员口令不存在"))?;
        s.data
            .and_then(|d| d.get("password").map(|b| String::from_utf8_lossy(&b.0).to_string()))
            .ok_or_else(|| OpError::new(Code::Internal, "管理员口令为空"))
    }

    async fn admin(&self, p: &Placement, timeout: Duration) -> Result<tokio_postgres::Client, OpError> {
        let pw = self.admin_password(p).await?;
        sql::wait_admin(&p.host(), &pw, timeout).await
    }

    async fn known(&self, instance: &str) -> Result<Placement, OpError> {
        self.store
            .placement(instance)
            .await
            .ok_or_else(|| OpError::new(Code::PreconditionFailed, format!("实例 {instance} 不存在，请先 Install")))
    }

    /// 登记并在后台执行；返回登记结果对应的操作
    async fn submit(&self, ctx: &pb::OperationContext, job: Job) -> pb::Operation {
        let fp = short_hash(&serde_json::to_string(&job).unwrap_or_default(), 64);
        if ctx.dry_run {
            let mut op = fuheng_proto::failed(crate::store::new_id(), Code::Unspecified, String::new(), false);
            op.state = State::Succeeded as i32;
            op.error = None;
            op.outputs = HashMap::from([("plan".into(), format!("{} 实例 {}", job.method, job.instance))]);
            return op;
        }
        match self.store.admit(&ctx.idempotency_key, fp, job).await {
            Admit::Existing(op) => op,
            Admit::New(rec) => {
                let op = rec.to_pb();
                self.spawn(rec);
                op
            }
        }
    }

    pub fn spawn(&self, rec: OpRecord) {
        let me = self.clone();
        tokio::spawn(async move {
            let id = rec.id.clone();
            info!(op = %id, method = %rec.job.method, instance = %rec.job.instance, "开始执行");
            let res = me.run(&id, &rec.job).await;
            match &res {
                Ok(_) => info!(op = %id, "执行成功"),
                Err(e) => warn!(op = %id, error = %e, "执行失败"),
            }
            me.store.finish(&id, res).await;
        });
    }

    async fn run(&self, op: &str, job: &Job) -> Result<HashMap<String, String>, OpError> {
        match job.method.as_str() {
            "Install" | "Configure" => {
                let mut p = match (job.method.as_str(), self.store.placement(&job.instance).await) {
                    ("Configure", None) => return Err(OpError::new(Code::PreconditionFailed, "实例不存在，请先 Install")),
                    (_, Some(old)) => Placement { secret_ref: job.secret_ref.clone(), ..old },
                    (_, None) => placement_for(job),
                };
                if let Some(v) = job.spec.pointer("/engine/version").and_then(|v| v.as_str())
                    && v != cluster::ENGINE_VERSION
                {
                    return Err(OpError::new(Code::InvalidArgument, format!("只提供 PostgreSQL {}，不支持 {v}", cluster::ENGINE_VERSION)));
                }
                let (user, password) = cluster::read_account(&self.client, &job.secret_ref).await?;
                if !p.username.is_empty() && p.username != user {
                    return Err(OpError::new(Code::InvalidArgument, "不能更换已有实例的账号名，只能更换口令"));
                }
                p.username = user;
                let spec = ClusterSpec {
                    namespace: p.namespace.clone(),
                    name: p.cluster.clone(),
                    tenant: job.tenant.clone(),
                    cpu: p.dedicated.then(|| job.resources.get("cpu").cloned()).flatten(),
                    memory: p.dedicated.then(|| job.resources.get("memory").cloned()).flatten(),
                    storage: job.resources.get("storage").cloned().unwrap_or_else(|| if p.dedicated { "1Gi" } else { "2Gi" }.into()),
                };
                let admin_pw = cluster::ensure(&self.client, &spec).await?;
                self.store.step(op, "cluster").await;
                let admin = sql::wait_admin(&p.host(), &admin_pw, INSTALL_TIMEOUT).await?;
                self.store.step(op, "ready").await;
                sql::ensure_role_and_db(&admin, &p.username, &password, &p.database).await?;
                self.store.step(op, "database").await;
                self.store.set_placement(&job.instance, Some(p.clone())).await;
                Ok(outputs(&p))
            }
            "Start" => {
                let p = self.known(&job.instance).await?;
                let admin = self.admin(&p, Duration::from_secs(120)).await?;
                sql::set_login(&admin, &p.username, true).await?;
                let (user, password) = cluster::read_account(&self.client, &p.secret_ref).await?;
                sql::verify_user(&p.host(), &user, &password, &p.database).await?;
                Ok(outputs(&p))
            }
            "Stop" => {
                let p = self.known(&job.instance).await?;
                let admin = self.admin(&p, Duration::from_secs(60)).await?;
                sql::set_login(&admin, &p.username, false).await?;
                Ok(outputs(&p))
            }
            "Uninstall" => {
                let Some(p) = self.store.placement(&job.instance).await else {
                    return Ok(HashMap::new()); // 已经不在了
                };
                if job.keep_data {
                    // 保留数据：禁止登录；独立集群停掉计算部分，数据卷留下
                    if let Ok(admin) = self.admin(&p, Duration::from_secs(30)).await {
                        sql::set_login(&admin, &p.username, false).await?;
                    }
                    if p.dedicated {
                        cluster::remove(&self.client, &p.namespace, &p.cluster, true).await?;
                    }
                } else if p.dedicated {
                    cluster::remove(&self.client, &p.namespace, &p.cluster, false).await?;
                } else {
                    let admin = self.admin(&p, Duration::from_secs(60)).await?;
                    sql::drop_db_and_role(&admin, &p.username, &p.database).await?;
                }
                self.store.set_placement(&job.instance, None).await;
                Ok(HashMap::from([("kept_data".into(), job.keep_data.to_string())]))
            }
            other => Err(OpError::new(Code::Unsupported, format!("托管级提供者不支持 {other}"))),
        }
    }
}

fn job(method: &str, ctx: &pb::OperationContext, instance: &str) -> Job {
    Job {
        method: method.into(),
        instance: instance.into(),
        tenant: ctx.tenant.clone(),
        project: ctx.project.clone(),
        env: ctx.env.clone(),
        spec: serde_json::Value::Null,
        secret_ref: String::new(),
        resources: Default::default(),
        keep_data: true,
    }
}

fn instance_of(i: &Option<pb::InstanceRef>) -> String {
    i.as_ref().map(|i| i.instance_id.clone()).unwrap_or_default()
}

#[tonic::async_trait]
impl pb::provider_lifecycle_server::ProviderLifecycle for Provider {
    async fn describe(&self, _r: Request<pb::DescribeRequest>) -> Result<Response<pb::DescribeResponse>, Status> {
        Ok(Response::new(pb::DescribeResponse {
            provider: PROVIDER.into(),
            capability: "data.relational".into(),
            contract_version: "v0".into(),
            conformance_level: "hosted".into(),
            engine_versions: vec![cluster::ENGINE_VERSION.into()],
            actions: vec![],
            supported_methods: ["Describe", "Install", "Configure", "Start", "Stop", "Uninstall", "Health", "GetOperation"]
                .map(String::from)
                .to_vec(),
        }))
    }

    async fn install(&self, r: Request<pb::InstallRequest>) -> Result<Response<pb::Operation>, Status> {
        let r = r.into_inner();
        let ctx = match ctx_of(&r.context) {
            Ok(c) => c,
            Err(op) => return Ok(Response::new(*op)),
        };
        if r.instance_id.is_empty() {
            return Ok(Response::new(fuheng_proto::failed(crate::store::new_id(), Code::InvalidArgument, "缺少实例编号".into(), false)));
        }
        let mut j = job("Install", &ctx, &r.instance_id);
        j.spec = r.spec.as_ref().map(fuheng_proto::struct_to_json).unwrap_or_default();
        j.secret_ref = secret_ref_of(&r.secrets);
        if j.secret_ref.is_empty() {
            return Ok(Response::new(fuheng_proto::failed(
                crate::store::new_id(),
                Code::InvalidArgument,
                "缺少名为 access 的凭证挂载".into(),
                false,
            )));
        }
        if let Some(res) = &r.resources {
            for (k, v) in [("cpu", &res.cpu), ("memory", &res.memory), ("storage", &res.storage)] {
                if !v.is_empty() {
                    j.resources.insert(k.into(), v.clone());
                }
            }
        }
        Ok(Response::new(self.submit(&ctx, j).await))
    }

    async fn configure(&self, r: Request<pb::ConfigureRequest>) -> Result<Response<pb::Operation>, Status> {
        let r = r.into_inner();
        let ctx = match ctx_of(&r.context) {
            Ok(c) => c,
            Err(op) => return Ok(Response::new(*op)),
        };
        let mut j = job("Configure", &ctx, &instance_of(&r.instance));
        j.spec = r.spec.as_ref().map(fuheng_proto::struct_to_json).unwrap_or_default();
        j.secret_ref = secret_ref_of(&r.secrets);
        Ok(Response::new(self.submit(&ctx, j).await))
    }

    async fn start(&self, r: Request<pb::InstanceRequest>) -> Result<Response<pb::Operation>, Status> {
        let r = r.into_inner();
        let ctx = match ctx_of(&r.context) {
            Ok(c) => c,
            Err(op) => return Ok(Response::new(*op)),
        };
        Ok(Response::new(self.submit(&ctx, job("Start", &ctx, &instance_of(&r.instance))).await))
    }

    async fn stop(&self, r: Request<pb::StopRequest>) -> Result<Response<pb::Operation>, Status> {
        let r = r.into_inner();
        let ctx = match ctx_of(&r.context) {
            Ok(c) => c,
            Err(op) => return Ok(Response::new(*op)),
        };
        Ok(Response::new(self.submit(&ctx, job("Stop", &ctx, &instance_of(&r.instance))).await))
    }

    async fn uninstall(&self, r: Request<pb::UninstallRequest>) -> Result<Response<pb::Operation>, Status> {
        let r = r.into_inner();
        let ctx = match ctx_of(&r.context) {
            Ok(c) => c,
            Err(op) => return Ok(Response::new(*op)),
        };
        let mut j = job("Uninstall", &ctx, &instance_of(&r.instance));
        j.keep_data = r.keep_data;
        Ok(Response::new(self.submit(&ctx, j).await))
    }

    async fn health(&self, r: Request<pb::HealthRequest>) -> Result<Response<pb::HealthResponse>, Status> {
        let instance = instance_of(&r.into_inner().instance);
        let reply =
            |status: HStatus, detail: String| Ok(Response::new(pb::HealthResponse { status: status as i32, detail, replicas: vec![] }));
        let Some(p) = self.store.placement(&instance).await else {
            return reply(HStatus::Unknown, format!("实例 {instance} 不存在"));
        };
        let check = async {
            let admin = self.admin(&p, Duration::from_secs(3)).await.map_err(|e| e.message)?;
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
        };
        match tokio::time::timeout(Duration::from_secs(5), check).await {
            Ok(Ok((s, d))) => reply(s, d),
            Ok(Err(e)) => reply(HStatus::Unhealthy, e),
            Err(_) => reply(HStatus::Unknown, "健康检查超时".into()),
        }
    }

    async fn get_operation(&self, r: Request<pb::GetOperationRequest>) -> Result<Response<pb::Operation>, Status> {
        let id = r.into_inner().operation_id;
        self.store.get(&id).await.map(Response::new).ok_or_else(|| Status::not_found(format!("没有操作 {id}")))
    }

    // 以下方法托管级不提供（契约 L9）。async_trait 不展开宏，只能逐个写出
    async fn backup(&self, _r: Request<pb::BackupRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(fuheng_proto::unsupported(crate::store::new_id(), "Backup")))
    }
    async fn restore(&self, _r: Request<pb::RestoreRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(fuheng_proto::unsupported(crate::store::new_id(), "Restore")))
    }
    async fn verify_backup(&self, _r: Request<pb::VerifyBackupRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(fuheng_proto::unsupported(crate::store::new_id(), "VerifyBackup")))
    }
    async fn upgrade(&self, _r: Request<pb::UpgradeRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(fuheng_proto::unsupported(crate::store::new_id(), "Upgrade")))
    }
    async fn rollback(&self, _r: Request<pb::RollbackRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(fuheng_proto::unsupported(crate::store::new_id(), "Rollback")))
    }
    async fn scale(&self, _r: Request<pb::ScaleRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(fuheng_proto::unsupported(crate::store::new_id(), "Scale")))
    }
    async fn execute_action(&self, _r: Request<pb::ExecuteActionRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(fuheng_proto::unsupported(crate::store::new_id(), "ExecuteAction")))
    }
    async fn cancel_operation(&self, _r: Request<pb::CancelOperationRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(fuheng_proto::unsupported(crate::store::new_id(), "CancelOperation")))
    }
    async fn create_branch(&self, _r: Request<pb::CreateBranchRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(fuheng_proto::unsupported(crate::store::new_id(), "CreateBranch")))
    }
    async fn delete_branch(&self, _r: Request<pb::DeleteBranchRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(fuheng_proto::unsupported(crate::store::new_id(), "DeleteBranch")))
    }
    async fn apply_tombstones(&self, _r: Request<pb::ApplyTombstonesRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(fuheng_proto::unsupported(crate::store::new_id(), "ApplyTombstones")))
    }

    async fn describe_schema(&self, _r: Request<pb::DescribeSchemaRequest>) -> Result<Response<pb::DescribeSchemaResponse>, Status> {
        Err(Status::unimplemented("托管级提供者不支持 DescribeSchema"))
    }

    type SubscribeChangesStream = tokio_stream::Empty<Result<pb::ChangeEvent, Status>>;
    async fn subscribe_changes(&self, _r: Request<pb::SubscribeChangesRequest>) -> Result<Response<Self::SubscribeChangesStream>, Status> {
        Err(Status::unimplemented("托管级提供者不支持 SubscribeChanges"))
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
}
