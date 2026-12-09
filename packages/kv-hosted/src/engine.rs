// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 缓存的托管方式：每个 Data 一个独立的小实例（空闲时几 MB）。
//!
//! 不做共用实例：缓存没有"库"，共用时只能靠键前缀隔离，老应用（如沿用固定键名的系统）
//! 做不到，所以 shared 也落成独立实例，在连接信息里写明 mode=dedicated。

use std::{collections::HashMap, time::Duration};

use fuheng_api::naming::project_namespace;
use fuheng_proto::v0::{self as pb, error::Code, health_response::Status as HStatus};
use fuheng_provider_kit::{Engine, Job, Kit, OpError, Placement, k8s, resp::Conn};

use crate::cluster::{self, ADMIN_USER, APP_RULES, Account, ClusterSpec};

pub const PROVIDER: &str = "kv-hosted";
const READY_TIMEOUT: Duration = Duration::from_secs(5 * 60);

pub struct Valkey;

pub fn placement_for(job: &Job) -> Placement {
    Placement {
        dedicated: true,
        namespace: project_namespace(&job.tenant, &job.project, &job.env),
        cluster: format!("kv-{}", k8s::short_hash(&job.instance, 8)),
        database: String::new(),
        username: String::new(),
        secret_ref: job.secret_ref.clone(),
        tenant: job.tenant.clone(),
    }
}

fn spec_of(job: &Job, p: &Placement) -> ClusterSpec {
    let res = |k: &str, d: &str| job.resources.get(k).cloned().unwrap_or_else(|| d.to_string());
    ClusterSpec {
        namespace: p.namespace.clone(),
        name: p.cluster.clone(),
        tenant: job.tenant.clone(),
        cpu: res("cpu", cluster::DEFAULT_CPU),
        memory: res("memory", cluster::DEFAULT_MEMORY),
        storage: job
            .spec
            .pointer("/targets/size")
            .and_then(|v| v.as_str())
            .map(String::from)
            .unwrap_or_else(|| res("storage", cluster::DEFAULT_STORAGE)),
    }
}

/// 以管理员身份连上；新建的实例要先拉镜像、启动
async fn admin(kit: &Kit, p: &Placement, timeout: Duration) -> Result<Conn, OpError> {
    let pw = k8s::admin_password(&kit.client, &p.namespace, &p.cluster).await?;
    let start = std::time::Instant::now();
    loop {
        match Conn::connect(&p.host(), cluster::PORT as u16, ADMIN_USER, &pw).await {
            Ok(c) => return Ok(c),
            Err(e) if start.elapsed() < timeout => {
                tracing::debug!(host = %p.host(), error = %e, "等待缓存实例就绪");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(e) => {
                return Err(OpError::retryable(Code::DeadlineExceeded, format!("缓存实例在 {} 秒内没有就绪：{e}", timeout.as_secs())));
            }
        }
    }
}

fn op_err(e: String) -> OpError {
    OpError::retryable(Code::Unavailable, e)
}

/// 在线设定业务账号：reset 清掉旧口令，再设新口令与权限
async fn set_user(c: &mut Conn, a: &Account<'_>) -> Result<(), OpError> {
    let pass = format!(">{}", a.password);
    let mut args = vec!["ACL", "SETUSER", a.user, "reset", if a.enabled { "on" } else { "off" }, pass.as_str()];
    args.extend(APP_RULES);
    c.ok(&args).await.map_err(op_err)?;
    Ok(())
}

/// 已有实例上开关业务账号：在线状态和配置文件都改，实例重启后保持
async fn toggle(kit: &Kit, p: &Placement, enabled: bool) -> Result<(), OpError> {
    let (user, password) = k8s::read_account(&kit.client, &p.secret_ref).await?;
    let mut c = admin(kit, p, Duration::from_secs(60)).await?;
    let acct = Account { user: &user, password: &password, enabled };
    set_user(&mut c, &acct).await?;
    let spec = cluster::current_spec(&kit.client, &p.namespace, &p.cluster).await?;
    cluster::write_config(&kit.client, &spec, &acct).await?;
    if !enabled {
        // 断开该账号已有的连接
        let _ = c.call(&["CLIENT", "KILL", "USER", &user]).await;
    }
    Ok(())
}

#[tonic::async_trait]
impl Engine for Valkey {
    fn describe(&self) -> pb::DescribeResponse {
        pb::DescribeResponse {
            provider: PROVIDER.into(),
            capability: "data.kv".into(),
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
            // 缓存一律是独立实例
            default_resources: vec![pb::DefaultResources {
                placement: "dedicated".into(),
                cpu: cluster::DEFAULT_CPU.into(),
                memory: cluster::DEFAULT_MEMORY.into(),
                storage: cluster::DEFAULT_STORAGE.into(),
            }],
        }
    }

    fn placement_for(&self, job: &Job) -> Placement {
        placement_for(job)
    }

    fn outputs(&self, p: &Placement) -> HashMap<String, String> {
        HashMap::from([
            ("host".into(), p.host()),
            ("port".into(), cluster::PORT.to_string()),
            ("database".into(), String::new()),
            ("username".into(), p.username.clone()),
            ("mode".into(), "dedicated".into()),
        ])
    }

    fn validate(&self, job: &Job) -> Result<(), OpError> {
        if let Some(e) = job.spec.get("engine").filter(|e| !e.is_null()) {
            let name = e["name"].as_str().unwrap_or_default();
            let version = e["version"].as_str().unwrap_or_default();
            if !matches!(name, "valkey" | "redis") || !version.starts_with(cluster::ENGINE_VERSION) && !version.starts_with('7') {
                return Err(OpError::new(
                    Code::InvalidArgument,
                    format!("只提供兼容 Redis 7 协议的 Valkey {}，不支持 {name} {version}", cluster::ENGINE_VERSION),
                ));
            }
        }
        Ok(())
    }

    async fn install(&self, kit: &Kit, op: &str, job: &Job, p: &Placement, password: &str) -> Result<(), OpError> {
        if !cluster::valid_user(&p.username) {
            return Err(OpError::new(Code::InvalidArgument, format!("账号名 {} 只能含字母、数字、下划线和连字符", p.username)));
        }
        let spec = spec_of(job, p);
        // 新实例的业务账号先关着，Start 时再打开（与 PostgreSQL 包一致：建好不等于开放）；
        // 已有实例（如轮换口令）保持当前的开关状态
        let enabled = cluster::enabled_in_config(&kit.client, &p.namespace, &p.cluster, &p.username).await?;
        let acct = Account { user: &p.username, password, enabled };
        cluster::write_config(&kit.client, &spec, &acct).await?;
        cluster::ensure(&kit.client, &spec).await?;
        kit.step(op, "cluster").await;
        // 等就绪期间换掉停在旧版本、起不来的 Pod
        let mut c =
            fuheng_provider_kit::k8s::wait_replacing_stuck(&kit.client, &p.namespace, &p.cluster, admin(kit, p, READY_TIMEOUT)).await?;
        kit.step(op, "ready").await;
        set_user(&mut c, &acct).await?;
        kit.step(op, "account").await;
        Ok(())
    }

    async fn start(&self, kit: &Kit, p: &Placement, password: &str) -> Result<(), OpError> {
        toggle(kit, p, true).await?;
        // 用业务账号验证能读写
        let mut c = Conn::connect(&p.host(), cluster::PORT as u16, &p.username, password)
            .await
            .map_err(|e| OpError::retryable(Code::Unavailable, format!("业务账号无法登录：{e}")))?;
        c.ok(&["PING"]).await.map_err(op_err)?;
        Ok(())
    }

    async fn stop(&self, kit: &Kit, p: &Placement) -> Result<(), OpError> {
        toggle(kit, p, false).await
    }

    async fn uninstall(&self, kit: &Kit, p: &Placement, keep_data: bool) -> Result<(), OpError> {
        if keep_data {
            // 保留数据：禁止登录，停掉计算部分，数据卷和配置留下
            let _ = toggle(kit, p, false).await;
        }
        cluster::remove(&kit.client, &p.namespace, &p.cluster, keep_data).await
    }

    async fn health(&self, kit: &Kit, p: &Placement) -> Result<(HStatus, String), String> {
        let mut c = admin(kit, p, Duration::from_secs(3)).await.map_err(|e| e.message)?;
        let r = c.call(&["ACL", "GETUSER", &p.username]).await?;
        let flags = r.text();
        if flags.is_empty() {
            return Err(format!("账号 {} 不存在", p.username));
        }
        if flags.split(' ').any(|f| f == "off") {
            return Ok((HStatus::Degraded, "实例已停止（账号禁止登录）".into()));
        }
        Ok((HStatus::Healthy, String::new()))
    }
    fn protocol(&self) -> &'static str {
        "redis"
    }

    async fn backup(&self, kit: &Kit, op: &str, p: &Placement, out: &std::path::Path) -> Result<(), OpError> {
        let mut c = admin(kit, p, Duration::from_secs(60)).await?;
        let n = fuheng_provider_kit::kvdump::backup(&mut c, out).await?;
        kit.step(op, &format!("dumped:{n}")).await;
        Ok(())
    }

    async fn restore(&self, kit: &Kit, op: &str, p: &Placement, file: &std::path::Path) -> Result<(), OpError> {
        let mut c = admin(kit, p, Duration::from_secs(60)).await?;
        let n = fuheng_provider_kit::kvdump::restore(&mut c, file).await?;
        kit.step(op, &format!("swapped:{n}")).await;
        Ok(())
    }

    async fn verify(&self, kit: &Kit, _op: &str, source: &Placement, file: &std::path::Path, _scratch: &str) -> Result<String, OpError> {
        let mut c = admin(kit, source, Duration::from_secs(60)).await?;
        fuheng_provider_kit::kvdump::verify(&mut c, file, 9).await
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
            secret_ref: "f-acme-shop-dev/x".into(),
            resources: Default::default(),
            keep_data: true,
        }
    }

    #[test]
    fn always_its_own_instance_in_project_namespace() {
        let p = placement_for(&j(serde_json::json!({ "instance": "shared" })));
        assert!(p.dedicated);
        assert_eq!(p.namespace, "f-acme-shop-dev");
        assert!(p.cluster.starts_with("kv-") && p.cluster.len() == 11);
        assert_eq!(p.host(), format!("{}.f-acme-shop-dev.svc", p.cluster));
    }

    #[test]
    fn size_comes_from_targets() {
        let jb = j(serde_json::json!({ "targets": { "size": "1Gi" } }));
        let s = spec_of(&jb, &placement_for(&jb));
        assert_eq!((s.cpu.as_str(), s.memory.as_str(), s.storage.as_str()), ("20m", "64Mi", "1Gi"));
    }

    #[test]
    fn engine_versions() {
        assert!(Valkey.validate(&j(serde_json::json!({ "engine": { "name": "redis", "version": "7.2" } }))).is_ok());
        assert!(Valkey.validate(&j(serde_json::json!({ "engine": { "name": "valkey", "version": "8" } }))).is_ok());
        assert!(Valkey.validate(&j(serde_json::json!({ "engine": { "name": "redis", "version": "5.0" } }))).is_err());
        assert!(Valkey.validate(&j(serde_json::json!({ "engine": { "name": "memcached", "version": "1" } }))).is_err());
    }
}
