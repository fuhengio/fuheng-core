// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 生命周期接口的托管级实现骨架。
//!
//! 实现 Describe、Install、Configure、Start、Stop、Uninstall、Health、GetOperation，
//! 以及全量 Backup、Restore、VerifyBackup（备份的存放与核对见 [`crate::backup`]，引擎相关部分由 [`Engine`] 实现）；
//! 其余方法按契约 L9 明确返回不支持。会改变状态的方法都是异步（L1）、幂等（L2）、
//! 同一实例串行（L10），操作记录写入 ConfigMap，重启后续跑（L3）。
//! 引擎相关的部分（建集群、建账号、健康检查）由各能力包实现 [`Engine`]。

use std::{collections::HashMap, path::Path, sync::Arc};

use fuheng_api::naming::{project_namespace, tenant_namespace};
use fuheng_proto::v0::{
    self as pb, error::Code, health_response::Status as HStatus, operation::State, provider_lifecycle_server::ProviderLifecycleServer,
};
use kube::Client;
use tonic::{Request, Response, Status};
use tracing::{info, warn};

use crate::{
    auth::Auth,
    backup,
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
    /// 访问协议（如 postgres、redis），记进备份清单
    fn protocol(&self) -> &'static str {
        ""
    }
    /// 全量备份：把实例 p 的数据写到 out 文件。备份期间实例照常读写，失败不影响实例（契约 Backup）
    async fn backup(&self, _kit: &Kit, _op: &str, _p: &Placement, _out: &Path) -> Result<(), OpError> {
        Err(OpError::new(Code::Unsupported, "这个能力包不支持 Backup"))
    }
    /// 把备份内容恢复到实例 p，覆盖其数据：先恢复到旁边的临时位置，成功后一次性替换，失败时原数据不变（契约 L13）
    async fn restore(&self, _kit: &Kit, _op: &str, _p: &Placement, _file: &Path) -> Result<(), OpError> {
        Err(OpError::new(Code::Unsupported, "这个能力包不支持 Restore"))
    }
    /// 把备份恢复到以 scratch 命名的临时位置（放在来源实例 source 所在的集群里）、检查完整性，并删除临时位置。返回检查结论
    async fn verify(&self, _kit: &Kit, _op: &str, _source: &Placement, _file: &Path, _scratch: &str) -> Result<String, OpError> {
        Err(OpError::new(Code::Unsupported, "这个能力包不支持 VerifyBackup"))
    }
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
            "Backup" => {
                let p = self.known(&job.instance).await?;
                owned_by(&p, job)?;
                let dest = job.spec["destination"].as_str().unwrap_or_default();
                let dir = backup::destination_dir(dest, &job.tenant)?;
                Ok(format!("全量备份实例 {} 到 {}", job.instance, dir.display()))
            }
            "Restore" => {
                let (p, m, _) = self.restore_scope(job).await?;
                Ok(format!("用备份 {}（{}）覆盖实例 {} 所在 {} 的数据", m.id, m.created_at, job.instance, p.database))
            }
            "VerifyBackup" => {
                let (m, _) = self.backup_of(job).await?;
                Ok(format!("把备份 {}（{}）恢复到临时位置检查后删除", m.id, m.created_at))
            }
            other => Err(OpError::new(Code::Unsupported, format!("托管级提供者不支持 {other}"))),
        }
    }

    /// 按编号找备份并核对归属与来源（契约 L12、BK-07），先于读取内容
    async fn backup_of(&self, job: &Job) -> Result<(backup::Manifest, std::path::PathBuf), OpError> {
        let id = job.spec["backup_id"].as_str().unwrap_or_default();
        let (m, dir) = backup::find(id).await?;
        let d = self.engine.describe();
        backup::check_owner(&m, &job.tenant, &d.provider, "")?;
        if m.capability != d.capability {
            return Err(OpError::new(Code::PreconditionFailed, format!("备份 {id} 属于 {}，不是 {}", m.capability, d.capability)));
        }
        Ok((m, dir))
    }

    /// Restore 的目标实例与备份：目标是 target_instance_id（不为空时）或 instance 本身，都须属于请求租户（契约 L13）
    async fn restore_scope(&self, job: &Job) -> Result<(Placement, backup::Manifest, std::path::PathBuf), OpError> {
        if job.spec.get("point_in_time").is_some_and(|v| !v.is_null()) {
            return Err(OpError::new(Code::Unsupported, "托管级不支持时间点恢复"));
        }
        let source = self.known(&job.instance).await?;
        owned_by(&source, job)?;
        let target = job.spec["target"].as_str().filter(|t| !t.is_empty()).map(String::from);
        let p = match &target {
            Some(t) => {
                let p = self.known(t).await?;
                owned_by(&p, &Job { instance: t.clone(), ..job.clone() })?;
                p
            }
            None => source,
        };
        let (m, dir) = self.backup_of(job).await?;
        Ok((p, m, dir))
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
            "Backup" => {
                let p = self.known(&job.instance).await?;
                owned_by(&p, job)?;
                let dest = job.spec["destination"].as_str().unwrap_or_default();
                let dir = backup::destination_dir(dest, &job.tenant)?;
                tokio::fs::create_dir_all(&dir).await.map_err(|e| OpError::retryable(Code::Unavailable, format!("建备份目录失败：{e}")))?;
                // 编号记在操作的步骤里：适配器重启后续跑时沿用，不会产生第二个编号
                let prior =
                    kit.store.get(op).await.and_then(|o| o.completed_substeps.iter().find_map(|s| s.strip_prefix("id:").map(String::from)));
                let id = match prior {
                    Some(id) => id,
                    None => {
                        let id = backup::new_id();
                        kit.step(op, &format!("id:{id}")).await;
                        id
                    }
                };
                let part = dir.join(format!(".{id}.part"));
                if let Err(e) = self.engine.backup(kit, op, &p, &part).await {
                    let _ = tokio::fs::remove_file(&part).await;
                    return Err(e);
                }
                let content = backup::content_path(&dir, &id);
                tokio::fs::rename(&part, &content)
                    .await
                    .map_err(|e| OpError::retryable(Code::Unavailable, format!("保存备份失败：{e}")))?;
                let (sha256, size) = backup::digest(&content).await?;
                let d = self.engine.describe();
                let created = backup::rfc3339(crate::store::unix_now());
                let m = backup::Manifest {
                    id: id.clone(),
                    tenant: job.tenant.clone(),
                    instance: job.instance.clone(),
                    provider: d.provider,
                    engine_version: d.engine_versions.first().cloned().unwrap_or_default(),
                    capability: d.capability,
                    protocol: self.engine.protocol().to_string(),
                    sha256: sha256.clone(),
                    size_bytes: size,
                    created_at: created.clone(),
                    unusable: None,
                };
                backup::write_manifest(&dir, &m).await?;
                kit.step(op, "saved").await;
                Ok(HashMap::from([
                    ("backup_id".into(), id),
                    ("size_bytes".into(), size.to_string()),
                    ("sha256".into(), sha256),
                    ("created_at".into(), created),
                ]))
            }
            "Restore" => {
                let (p, m, dir) = self.restore_scope(job).await?;
                let file = backup::check_content(&m, &dir).await?;
                kit.step(op, "checked").await;
                self.engine.restore(kit, op, &p, &file).await?;
                Ok(HashMap::from([("backup_id".into(), m.id), ("restored_to".into(), p.database)]))
            }
            "VerifyBackup" => {
                let (mut m, dir) = self.backup_of(job).await?;
                let file = match backup::check_content(&m, &dir).await {
                    Ok(f) => f,
                    Err(e) => {
                        // 内容损坏：备份标为不可用（契约 VerifyBackup 的失败语义）
                        m.unusable = Some(e.message.clone());
                        backup::write_manifest(&dir, &m).await?;
                        return Err(e);
                    }
                };
                let Some(source) = kit.store.placement(&m.instance).await else {
                    return Err(OpError::new(
                        Code::PreconditionFailed,
                        format!("备份 {} 的来源实例 {} 已不存在，无处做验证", m.id, m.instance),
                    ));
                };
                let scratch = job.spec["scratch"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| format!("v{}", short_hash(op, 10)));
                let detail = self.engine.verify(kit, op, &source, &file, &scratch).await?;
                Ok(HashMap::from([("backup_id".into(), m.id), ("result".into(), "passed".into()), ("detail".into(), detail)]))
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

    async fn backup(&self, r: Request<pb::BackupRequest>) -> Result<Response<pb::Operation>, Status> {
        self.auth.check(r.metadata()).await?;
        let r = r.into_inner();
        let ctx = match ctx_of(&r.context) {
            Ok(c) => c,
            Err(op) => return Ok(Response::new(*op)),
        };
        if !r.r#type.is_empty() && r.r#type != "full" {
            return Ok(Response::new(fuheng_proto::failed(
                new_id(),
                Code::Unsupported,
                format!("托管级只提供全量备份，不支持 {}", r.r#type),
                false,
            )));
        }
        let mut j = job("Backup", &ctx, &instance_of(&r.instance));
        j.spec = serde_json::json!({ "destination": r.destination });
        Ok(Response::new(self.submit(&ctx, j).await))
    }
    async fn restore(&self, r: Request<pb::RestoreRequest>) -> Result<Response<pb::Operation>, Status> {
        self.auth.check(r.metadata()).await?;
        let r = r.into_inner();
        let ctx = match ctx_of(&r.context) {
            Ok(c) => c,
            Err(op) => return Ok(Response::new(*op)),
        };
        let mut j = job("Restore", &ctx, &instance_of(&r.instance));
        j.spec = serde_json::json!({
            "backup_id": r.backup_id,
            "target": r.target_instance_id,
            "point_in_time": r.point_in_time.map(|t| t.seconds),
        });
        Ok(Response::new(self.submit(&ctx, j).await))
    }
    async fn verify_backup(&self, r: Request<pb::VerifyBackupRequest>) -> Result<Response<pb::Operation>, Status> {
        self.auth.check(r.metadata()).await?;
        let r = r.into_inner();
        let ctx = match ctx_of(&r.context) {
            Ok(c) => c,
            Err(op) => return Ok(Response::new(*op)),
        };
        // 不针对某个实例：按备份编号串行
        let mut j = job("VerifyBackup", &ctx, &format!("verify:{}", r.backup_id));
        j.spec = serde_json::json!({ "backup_id": r.backup_id, "scratch": r.scratch_instance_id });
        Ok(Response::new(self.submit(&ctx, j).await))
    }
    // 以下方法托管级不提供（契约 L9）。async_trait 不展开宏，只能逐个写出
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
