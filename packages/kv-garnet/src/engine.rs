// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 缓存的托管方式：每个 Data 一个独立的 Garnet 实例。
//!
//! 对外与 kv-hosted 完全一致：放在项目命名空间、连接信息的键相同、shared 也落成独立实例、
//! 新建时业务账号先关着、Start 时打开并用业务账号验证读写。应用拿到的环境变量只有地址和口令不同。

use std::{collections::HashMap, time::Duration};

use fuheng_api::naming::project_namespace;
use fuheng_proto::v0::{self as pb, error::Code, health_response::Status as HStatus};
use fuheng_provider_kit::{Engine, Job, Kit, OpError, Placement, k8s, resp::Conn};

use crate::cluster::{self, ADMIN_USER, APP_RULES, Account, ClusterSpec};

pub const PROVIDER: &str = "kv-garnet";
const READY_TIMEOUT: Duration = Duration::from_secs(5 * 60);

pub struct Garnet;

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

/// 已有实例上开关业务账号：在线状态和 ACL 文件都改，实例重启后保持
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

/// 账号开关：ACL GETUSER 的回复里 flags 一项含 on 或 off（Garnet 与 Redis 的回复结构不同，取文本判断）
fn account_state(getuser: &str) -> Option<bool> {
    let words: Vec<&str> = getuser.split(' ').collect();
    if words.is_empty() || words == [""] {
        return None;
    }
    Some(!words.contains(&"off"))
}

#[tonic::async_trait]
impl Engine for Garnet {
    fn describe(&self) -> pb::DescribeResponse {
        pb::DescribeResponse {
            provider: PROVIDER.into(),
            capability: "data.kv".into(),
            contract_version: "v0".into(),
            conformance_level: "hosted".into(),
            engine_versions: vec![format!("garnet {}", cluster::ENGINE_VERSION)],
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

    /// 应用按协议声明引擎时写的是 redis 的版本；Garnet 兼容 Redis 7 以下的常用命令
    fn validate(&self, job: &Job) -> Result<(), OpError> {
        if let Some(e) = job.spec.get("engine").filter(|e| !e.is_null()) {
            let name = e["name"].as_str().unwrap_or_default();
            let version = e["version"].as_str().unwrap_or_default();
            let ok = match name {
                "garnet" => version.is_empty() || version.starts_with(cluster::ENGINE_VERSION),
                "redis" | "valkey" => ["6", "7"].iter().any(|v| version.starts_with(v)) || name == "valkey" && version.starts_with('8'),
                _ => false,
            };
            if !ok {
                return Err(OpError::new(
                    Code::InvalidArgument,
                    format!("只提供兼容 Redis 7 协议的 Garnet {}，不支持 {name} {version}", cluster::ENGINE_VERSION),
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
        // 新实例的业务账号先关着，Start 时再打开；已有实例（如轮换口令）保持当前的开关状态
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
            // 保留数据：禁止登录，停掉计算部分，数据卷和 ACL 文件留下
            let _ = toggle(kit, p, false).await;
        }
        cluster::remove(&kit.client, &p.namespace, &p.cluster, keep_data).await
    }

    async fn health(&self, kit: &Kit, p: &Placement) -> Result<(HStatus, String), String> {
        let mut c = admin(kit, p, Duration::from_secs(3)).await.map_err(|e| e.message)?;
        let r = c.call(&["ACL", "GETUSER", &p.username]).await?;
        match account_state(&r.text()) {
            None => Err(format!("账号 {} 不存在", p.username)),
            Some(false) => Ok((HStatus::Degraded, "实例已停止（账号禁止登录）".into())),
            Some(true) => Ok((HStatus::Healthy, String::new())),
        }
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
    fn same_placement_as_the_valkey_package() {
        let p = placement_for(&j(serde_json::json!({ "instance": "shared" })));
        assert!(p.dedicated);
        assert_eq!(p.namespace, "f-acme-shop-dev");
        assert!(p.cluster.starts_with("kv-") && p.cluster.len() == 11);
    }

    #[test]
    fn engine_versions() {
        assert!(Garnet.validate(&j(serde_json::json!({ "engine": { "name": "redis", "version": "7.2" } }))).is_ok());
        assert!(Garnet.validate(&j(serde_json::json!({ "engine": { "name": "garnet", "version": "2" } }))).is_ok());
        assert!(Garnet.validate(&j(serde_json::json!({ "engine": { "name": "redis", "version": "5.0" } }))).is_err());
        assert!(Garnet.validate(&j(serde_json::json!({ "engine": { "name": "memcached", "version": "1" } }))).is_err());
    }

    #[test]
    fn account_state_from_getuser_text() {
        // Garnet 的回复：flags 后面是一个数组
        assert_eq!(account_state("flags on passwords #ab commands +@all -@admin"), Some(true));
        assert_eq!(account_state("flags off passwords #ab commands +@all"), Some(false));
        assert_eq!(account_state(""), None);
    }
}
