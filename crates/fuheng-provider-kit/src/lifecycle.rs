// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 生命周期接口的托管级实现骨架。
//!
//! 实现 Describe、Install、Configure、Start、Stop、Uninstall、Health、GetOperation；
//! 其余方法按契约 L9 明确返回不支持。会改变状态的方法都是异步（L1）、幂等（L2）、
//! 同一实例串行（L10），操作记录写入 ConfigMap，重启后续跑（L3）。
//! 引擎相关的部分（建集群、建账号、健康检查）由各能力包实现 [`Engine`]。

use std::{collections::HashMap, sync::Arc};

use fuheng_api::naming::{project_namespace, tenant_namespace};
use fuheng_proto::v0::{
    self as pb, error::Code, health_response::Status as HStatus, operation::State, provider_lifecycle_server::ProviderLifecycleServer,
};
use kube::Client;
use tonic::{Request, Response, Status};
use tracing::{info, warn};

use crate::{
    auth::Auth,
    k8s::{read_account, short_hash},
    store::{Admit, Job, OpError, OpRecord, Placement, Store, new_id},
};

/// 能力包共用的运行环境
pub struct Kit {
    pub client: Client,
    pub store: Store,
}

impl Kit {
    /// 记下操作完成了哪一步（进度，也便于排查）
    pub async fn step(&self, op: &str, name: &str) {
        self.store.step(op, name).await;
    }
}

/// 一种引擎的托管方式
#[tonic::async_trait]
pub trait Engine: Send + Sync + 'static {
    /// 能力包名称、能力、引擎版本等
    fn describe(&self) -> pb::DescribeResponse;
    /// 新实例应落的位置（账号名稍后从凭证里填）
    fn placement_for(&self, job: &Job) -> Placement;
    /// 返回给内核的连接信息（不含口令）
    fn outputs(&self, p: &Placement) -> HashMap<String, String>;
    /// Install、Configure 之前的参数检查（如引擎版本）
    fn validate(&self, _job: &Job) -> Result<(), OpError> {
        Ok(())
    }
    /// 建好集群和账号，可重复执行。p.username 已是凭证里的账号
    async fn install(&self, kit: &Kit, op: &str, job: &Job, p: &Placement, password: &str) -> Result<(), OpError>;
    /// 允许登录并验证账号能用
    async fn start(&self, kit: &Kit, p: &Placement, password: &str) -> Result<(), OpError>;
    /// 禁止登录，数据保留
    async fn stop(&self, kit: &Kit, p: &Placement) -> Result<(), OpError>;
    /// 移除实例；keep_data 时只禁止登录、停掉计算部分
    async fn uninstall(&self, kit: &Kit, p: &Placement, keep_data: bool) -> Result<(), OpError>;
    /// 健康检查，须在几秒内返回
    async fn health(&self, kit: &Kit, p: &Placement) -> Result<(HStatus, String), String>;
}

pub struct Provider<E> {
    kit: Arc<Kit>,
    engine: Arc<E>,
    auth: Arc<Auth>,
}

impl<E> Clone for Provider<E> {
    fn clone(&self) -> Self {
        Provider { kit: self.kit.clone(), engine: self.engine.clone(), auth: self.auth.clone() }
    }
}

fn ctx_of(ctx: &Option<pb::OperationContext>) -> Result<pb::OperationContext, Box<pb::Operation>> {
    let c = ctx.clone().unwrap_or_default();
    if c.idempotency_key.is_empty() {
        return Err(Box::new(fuheng_proto::failed(new_id(), Code::InvalidArgument, "缺少幂等键".into(), false)));
    }
    if c.tenant.is_empty() && !c.platform {
        return Err(Box::new(fuheng_proto::failed(new_id(), Code::InvalidArgument, "缺少租户".into(), false)));
    }
    Ok(c)
}

fn secret_ref_of(mounts: &[pb::SecretMount]) -> String {
    mounts.iter().find(|m| m.name == "access").map(|m| m.r#ref.clone()).unwrap_or_default()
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

/// 实例只能由创建它的租户操作。旧版本登记的实例没有记租户，不核对
fn owned_by(p: &Placement, job: &Job) -> Result<(), OpError> {
    if !p.tenant.is_empty() && p.tenant != job.tenant {
        return Err(OpError::new(Code::InvalidArgument, format!("实例 {} 不属于租户 {}", job.instance, job.tenant)));
    }
    Ok(())
}

/// 凭证只能取自请求租户自己的命名空间：租户级（f-<租户>）或实例所在的项目环境
fn secret_in_scope(job: &Job) -> Result<(), OpError> {
    let ns = fuheng_api::keystore::parse_secret_ref(&job.secret_ref).map(|(ns, _)| ns).unwrap_or_default();
    let allowed = [tenant_namespace(&job.tenant), project_namespace(&job.tenant, &job.project, &job.env)];
    if !allowed.iter().any(|a| a == ns) {
        return Err(OpError::new(Code::InvalidArgument, format!("凭证 {} 不在租户 {} 的范围内", job.secret_ref, job.tenant)));
    }
    Ok(())
}

fn instance_of(i: &Option<pb::InstanceRef>) -> String {
    i.as_ref().map(|i| i.instance_id.clone()).unwrap_or_default()
}

impl<E: Engine> Provider<E> {
    async fn known(&self, instance: &str) -> Result<Placement, OpError> {
        self.kit
            .store
            .placement(instance)
            .await
            .ok_or_else(|| OpError::new(Code::PreconditionFailed, format!("实例 {instance} 不存在，请先 Install")))
    }

    /// 登记并在后台执行；返回登记结果对应的操作
    async fn submit(&self, ctx: &pb::OperationContext, job: Job) -> pb::Operation {
        let fp = short_hash(&serde_json::to_string(&job).unwrap_or_default(), 64);
        // 试运行：做与正式执行相同的校验，但不改变任何状态（契约 L5）
        if ctx.dry_run {
            return match self.preflight(&job).await {
                Ok(what) => {
                    let mut op = fuheng_proto::failed(new_id(), Code::Unspecified, String::new(), false);
                    op.state = State::Succeeded as i32;
                    op.error = None;
                    op.outputs = HashMap::from([("plan".into(), what)]);
                    op
                }
                Err(e) => fuheng_proto::failed(new_id(), e.code, e.message, e.retryable),
            };
        }
        match self.kit.store.admit(&ctx.idempotency_key, fp, job).await {
            Admit::Existing(op) => op,
            Admit::New(mut rec) => {
                rec.deadline = ctx.deadline.as_ref().map(|d| d.seconds);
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
            // 截止时间到了就停下并报告 DEADLINE_EXCEEDED（契约 L6）。各引擎的步骤可以原样重跑，所以重试与恢复都安全（L4）。
            // 适配器重启后续跑的操作按开始时间加默认超时计算
            let deadline = rec.deadline.unwrap_or(rec.started + crate::store::default_timeout_secs(&rec.job.method));
            let left = std::time::Duration::from_secs((deadline - crate::store::unix_now()).max(1) as u64);
            let res = match tokio::time::timeout(left, me.run(&id, &rec.job)).await {
                Ok(r) => r,
                Err(_) => Err(OpError::retryable(Code::DeadlineExceeded, format!("{} 超过截止时间，已停止", rec.job.method))),
            };
            match &res {
                Ok(_) => info!(op = %id, "执行成功"),
                Err(e) => warn!(op = %id, error = %e, "执行失败"),
            }
            me.kit.store.finish(&id, res).await;
        });
    }

    /// 试运行的校验：与 run 的前置检查一致，只读不写
    async fn preflight(&self, job: &Job) -> Result<String, OpError> {
        let kit = &*self.kit;
        let existing = kit.store.placement(&job.instance).await;
        match job.method.as_str() {
            "Install" | "Configure" => {
                if job.method == "Configure" && existing.is_none() {
                    return Err(OpError::new(Code::PreconditionFailed, "实例不存在，请先 Install"));
                }
                if let Some(old) = &existing {
                    owned_by(old, job)?;
                }
                secret_in_scope(job)?;
                self.engine.validate(job)?;
                let (user, _) = read_account(&kit.client, &job.secret_ref).await?;
                if let Some(old) = &existing
                    && !old.username.is_empty()
                    && old.username != user
                {
                    return Err(OpError::new(Code::InvalidArgument, "不能更换已有实例的账号名，只能更换口令"));
                }
                Ok(format!("{} 实例 {}（{}）", job.method, job.instance, if existing.is_some() { "更新已有实例" } else { "新建" }))
            }
            "Start" | "Stop" => {
                let p = self.known(&job.instance).await?;
                owned_by(&p, job)?;
                Ok(format!("{} 实例 {}", job.method, job.instance))
            }
            "Uninstall" => match &existing {
                None => Ok(format!("实例 {} 已不存在，无需操作", job.instance)),
                Some(p) => {
                    owned_by(p, job)?;
                    Ok(format!("移除实例 {}，{}", job.instance, if job.keep_data { "保留数据" } else { "连同数据" }))
                }
            },
            other => Err(OpError::new(Code::Unsupported, format!("托管级提供者不支持 {other}"))),
        }
    }

    async fn run(&self, op: &str, job: &Job) -> Result<HashMap<String, String>, OpError> {
        let kit = &*self.kit;
        match job.method.as_str() {
            "Install" | "Configure" => {
                let mut p = match (job.method.as_str(), kit.store.placement(&job.instance).await) {
                    ("Configure", None) => return Err(OpError::new(Code::PreconditionFailed, "实例不存在，请先 Install")),
                    (_, Some(old)) => {
                        owned_by(&old, job)?;
                        Placement { secret_ref: job.secret_ref.clone(), ..old }
                    }
                    (_, None) => Placement { tenant: job.tenant.clone(), ..self.engine.placement_for(job) },
                };
                secret_in_scope(job)?;
                self.engine.validate(job)?;
                let (user, password) = read_account(&kit.client, &job.secret_ref).await?;
                if !p.username.is_empty() && p.username != user {
                    return Err(OpError::new(Code::InvalidArgument, "不能更换已有实例的账号名，只能更换口令"));
                }
                p.username = user;
                self.engine.install(kit, op, job, &p, &password).await?;
                kit.store.set_placement(&job.instance, Some(p.clone())).await;
                Ok(self.engine.outputs(&p))
            }
            "Start" => {
                let p = self.known(&job.instance).await?;
                owned_by(&p, job)?;
                let (_, password) = read_account(&kit.client, &p.secret_ref).await?;
                self.engine.start(kit, &p, &password).await?;
                Ok(self.engine.outputs(&p))
            }
            "Stop" => {
                let p = self.known(&job.instance).await?;
                owned_by(&p, job)?;
                self.engine.stop(kit, &p).await?;
                Ok(self.engine.outputs(&p))
            }
            "Uninstall" => {
                let Some(p) = kit.store.placement(&job.instance).await else {
                    return Ok(HashMap::new()); // 已经不在了
                };
                owned_by(&p, job)?;
                self.engine.uninstall(kit, &p, job.keep_data).await?;
                kit.store.set_placement(&job.instance, None).await;
                Ok(HashMap::from([("kept_data".into(), job.keep_data.to_string())]))
            }
            other => Err(OpError::new(Code::Unsupported, format!("托管级提供者不支持 {other}"))),
        }
    }
}

#[tonic::async_trait]
impl<E: Engine> pb::provider_lifecycle_server::ProviderLifecycle for Provider<E> {
    async fn describe(&self, r: Request<pb::DescribeRequest>) -> Result<Response<pb::DescribeResponse>, Status> {
        self.auth.check(r.metadata()).await?;
        Ok(Response::new(self.engine.describe()))
    }

    async fn install(&self, r: Request<pb::InstallRequest>) -> Result<Response<pb::Operation>, Status> {
        self.auth.check(r.metadata()).await?;
        let r = r.into_inner();
        let ctx = match ctx_of(&r.context) {
            Ok(c) => c,
            Err(op) => return Ok(Response::new(*op)),
        };
        if r.instance_id.is_empty() {
            return Ok(Response::new(fuheng_proto::failed(new_id(), Code::InvalidArgument, "缺少实例编号".into(), false)));
        }
        let mut j = job("Install", &ctx, &r.instance_id);
        j.spec = r.spec.as_ref().map(fuheng_proto::struct_to_json).unwrap_or_default();
        j.secret_ref = secret_ref_of(&r.secrets);
        if j.secret_ref.is_empty() {
            return Ok(Response::new(fuheng_proto::failed(new_id(), Code::InvalidArgument, "缺少名为 access 的凭证挂载".into(), false)));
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
        self.auth.check(r.metadata()).await?;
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
        self.auth.check(r.metadata()).await?;
        let r = r.into_inner();
        let ctx = match ctx_of(&r.context) {
            Ok(c) => c,
            Err(op) => return Ok(Response::new(*op)),
        };
        Ok(Response::new(self.submit(&ctx, job("Start", &ctx, &instance_of(&r.instance))).await))
    }

    async fn stop(&self, r: Request<pb::StopRequest>) -> Result<Response<pb::Operation>, Status> {
        self.auth.check(r.metadata()).await?;
        let r = r.into_inner();
        let ctx = match ctx_of(&r.context) {
            Ok(c) => c,
            Err(op) => return Ok(Response::new(*op)),
        };
        Ok(Response::new(self.submit(&ctx, job("Stop", &ctx, &instance_of(&r.instance))).await))
    }

    async fn uninstall(&self, r: Request<pb::UninstallRequest>) -> Result<Response<pb::Operation>, Status> {
        self.auth.check(r.metadata()).await?;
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
        self.auth.check(r.metadata()).await?;
        let instance = instance_of(&r.into_inner().instance);
        let reply =
            |status: HStatus, detail: String| Ok(Response::new(pb::HealthResponse { status: status as i32, detail, replicas: vec![] }));
        let Some(p) = self.kit.store.placement(&instance).await else {
            return reply(HStatus::Unknown, format!("实例 {instance} 不存在"));
        };
        match tokio::time::timeout(std::time::Duration::from_secs(5), self.engine.health(&self.kit, &p)).await {
            Ok(Ok((s, d))) => reply(s, d),
            Ok(Err(e)) => reply(HStatus::Unhealthy, e),
            Err(_) => reply(HStatus::Unknown, "健康检查超时".into()),
        }
    }

    async fn get_operation(&self, r: Request<pb::GetOperationRequest>) -> Result<Response<pb::Operation>, Status> {
        self.auth.check(r.metadata()).await?;
        let id = r.into_inner().operation_id;
        self.kit.store.get(&id).await.map(Response::new).ok_or_else(|| Status::not_found(format!("没有操作 {id}")))
    }

    // 以下方法托管级不提供（契约 L9）。async_trait 不展开宏，只能逐个写出
    async fn backup(&self, _r: Request<pb::BackupRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(fuheng_proto::unsupported(new_id(), "Backup")))
    }
    async fn restore(&self, _r: Request<pb::RestoreRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(fuheng_proto::unsupported(new_id(), "Restore")))
    }
    async fn verify_backup(&self, _r: Request<pb::VerifyBackupRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(fuheng_proto::unsupported(new_id(), "VerifyBackup")))
    }
    async fn upgrade(&self, _r: Request<pb::UpgradeRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(fuheng_proto::unsupported(new_id(), "Upgrade")))
    }
    async fn rollback(&self, _r: Request<pb::RollbackRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(fuheng_proto::unsupported(new_id(), "Rollback")))
    }
    async fn scale(&self, _r: Request<pb::ScaleRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(fuheng_proto::unsupported(new_id(), "Scale")))
    }
    async fn execute_action(&self, _r: Request<pb::ExecuteActionRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(fuheng_proto::unsupported(new_id(), "ExecuteAction")))
    }
    async fn cancel_operation(&self, _r: Request<pb::CancelOperationRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(fuheng_proto::unsupported(new_id(), "CancelOperation")))
    }
    async fn create_branch(&self, _r: Request<pb::CreateBranchRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(fuheng_proto::unsupported(new_id(), "CreateBranch")))
    }
    async fn delete_branch(&self, _r: Request<pb::DeleteBranchRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(fuheng_proto::unsupported(new_id(), "DeleteBranch")))
    }
    async fn apply_tombstones(&self, _r: Request<pb::ApplyTombstonesRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(fuheng_proto::unsupported(new_id(), "ApplyTombstones")))
    }

    async fn describe_schema(&self, _r: Request<pb::DescribeSchemaRequest>) -> Result<Response<pb::DescribeSchemaResponse>, Status> {
        Err(Status::unimplemented("托管级提供者不支持 DescribeSchema"))
    }

    type SubscribeChangesStream = tokio_stream::Empty<Result<pb::ChangeEvent, Status>>;
    async fn subscribe_changes(&self, _r: Request<pb::SubscribeChangesRequest>) -> Result<Response<Self::SubscribeChangesStream>, Status> {
        Err(Status::unimplemented("托管级提供者不支持 SubscribeChanges"))
    }
}

/// 启动能力包：载入操作记录、续跑未完成的操作、监听 gRPC 端口直到收到退出信号。
/// state 是存放操作记录的 ConfigMap 名，manager 是写 K8s 时的字段管理者名
pub async fn serve<E: Engine>(engine: E, state: &str, manager: &str, banner: &str) -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_target(false)
        .init();
    let client = Client::try_default().await?;
    let (store, resume) = Store::load(client.clone(), state, manager).await?;
    let auth = Arc::new(Auth::new(client.clone()));
    let provider = Provider { kit: Arc::new(Kit { client, store }), engine: Arc::new(engine), auth };
    // 适配器重启前没做完的操作接着做（契约 L3）；各步骤都可重复执行
    for rec in resume {
        info!(op = %rec.id, method = %rec.job.method, "续跑重启前未完成的操作");
        provider.spawn(rec);
    }
    let addr = std::env::var("LISTEN").unwrap_or_else(|_| "0.0.0.0:50051".into()).parse()?;
    info!(%addr, version = env!("CARGO_PKG_VERSION"), "{banner}已启动");
    tonic::transport::Server::builder()
        .add_service(ProviderLifecycleServer::new(provider))
        .serve_with_shutdown(addr, async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn j(tenant: &str, secret_ref: &str) -> Job {
        let ctx = pb::OperationContext { tenant: tenant.into(), project: "shop".into(), env: "dev".into(), ..Default::default() };
        let mut j = job("Install", &ctx, "d-1");
        j.secret_ref = secret_ref.into();
        j
    }

    #[test]
    fn only_owner_tenant_may_operate() {
        let p = |t: &str| Placement {
            dedicated: true,
            namespace: "f-acme-shop-dev".into(),
            cluster: "pg-1".into(),
            database: String::new(),
            username: String::new(),
            secret_ref: String::new(),
            tenant: t.into(),
        };
        assert!(owned_by(&p("acme"), &j("acme", "")).is_ok());
        assert!(owned_by(&p("acme"), &j("globex", "")).is_err());
        // 早期登记的实例没有租户，不核对
        assert!(owned_by(&p(""), &j("globex", "")).is_ok());
    }

    #[test]
    fn secret_must_be_in_tenant_scope() {
        assert!(secret_in_scope(&j("acme", "f-acme/fuheng-cred-x")).is_ok());
        assert!(secret_in_scope(&j("acme", "f-acme-shop-dev/x")).is_ok());
        assert!(secret_in_scope(&j("acme", "f-globex/fuheng-cred-x")).is_err());
        assert!(secret_in_scope(&j("acme", "f-acme-shop-prod/x")).is_err());
        assert!(secret_in_scope(&j("acme", "kube-system/x")).is_err());
        assert!(secret_in_scope(&j("acme", "garbage")).is_err());
    }
}
