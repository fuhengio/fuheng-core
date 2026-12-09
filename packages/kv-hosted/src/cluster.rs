// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! Valkey 实例：一个 StatefulSet（单副本，AOF 持久化）加一个 Service。
//!
//! 配置文件放在 Secret 里，只含口令的 SHA-256 摘要：默认账号关闭，管理员账号给能力包用，
//! 业务账号给应用用。改口令、开关登录时先在线执行 ACL SETUSER，再更新配置文件，重启后保持一致。

use std::collections::BTreeMap;

use fuheng_api::labels;
use fuheng_provider_kit::{OpError, k8s};
use k8s_openapi::{
    api::{
        apps::v1::{StatefulSet, StatefulSetSpec},
        core::v1::{
            Container, ContainerPort, ExecAction, PersistentVolumeClaim, PersistentVolumeClaimSpec, PodSecurityContext, PodSpec,
            PodTemplateSpec, Probe, ResourceRequirements, Secret, SecretVolumeSource, Service, ServicePort, ServiceSpec, Volume,
            VolumeMount, VolumeResourceRequirements,
        },
    },
    apimachinery::pkg::{
        api::resource::Quantity,
        apis::meta::v1::{LabelSelector, ObjectMeta},
    },
};
use kube::{
    Client,
    api::{Api, Patch, PatchParams},
};
use sha2::{Digest, Sha256};

/// 默认镜像（Valkey，BSD 许可，兼容 Redis 协议）；私有化或离线部署时用环境变量 KV_IMAGE 指向内部镜像仓库
/// 请求里没写资源时的默认规格；Describe 里按同样的值声明（契约 L11）
pub const DEFAULT_CPU: &str = "20m";
pub const DEFAULT_MEMORY: &str = "64Mi";
pub const DEFAULT_STORAGE: &str = "512Mi";
pub const IMAGE: &str = "docker.io/valkey/valkey:8-alpine";
pub const ENGINE_VERSION: &str = "8";
pub const PORT: i32 = 6379;
pub const MANAGER: &str = "fuheng-kv-hosted";
pub const ADMIN_USER: &str = "fuheng-admin";
pub const CLUSTER_LABEL: &str = "fuheng.dev/kv-cluster";

pub fn image() -> String {
    std::env::var("KV_IMAGE").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| IMAGE.to_string())
}

/// 镜像里 valkey 用户的 uid 与 gid（官方 alpine 镜像为 999、1000）；换镜像时用 KV_UID、KV_GID 指定
fn id_from(var: &str, default: i64) -> i64 {
    std::env::var(var).ok().and_then(|s| s.parse().ok()).unwrap_or(default)
}

pub struct ClusterSpec {
    pub namespace: String,
    pub name: String,
    pub tenant: String,
    pub cpu: String,
    pub memory: String,
    pub storage: String,
}

/// 业务账号的设定
pub struct Account<'a> {
    pub user: &'a str,
    pub password: &'a str,
    pub enabled: bool,
}

fn labels_of(c: &ClusterSpec) -> BTreeMap<String, String> {
    BTreeMap::from([
        (CLUSTER_LABEL.into(), c.name.clone()),
        (labels::MANAGED_BY.into(), MANAGER.into()),
        (labels::NAME.into(), "valkey".into()),
        (labels::TENANT.into(), c.tenant.clone()),
    ])
}

fn meta(c: &ClusterSpec, name: &str) -> ObjectMeta {
    ObjectMeta { name: Some(name.into()), namespace: Some(c.namespace.clone()), labels: Some(labels_of(c)), ..Default::default() }
}

fn sha(s: &str) -> String {
    Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// 账号名只允许字母、数字、下划线和连字符，避免写进配置文件时出现注入
pub fn valid_user(u: &str) -> bool {
    !u.is_empty()
        && u.len() <= 64
        && u.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && u != ADMIN_USER
        && u != "default"
}

/// 业务账号的权限：全部键与频道，常用命令都能用，管理类与危险命令不行
pub const APP_RULES: [&str; 5] = ["~*", "&*", "+@all", "-@admin", "-@dangerous"];

/// 配置文件内容。maxmemory 取内存上限的四分之三，给进程本身留余量
pub fn config(admin_pw: &str, app: &Account, memory_mi: i64) -> String {
    let max = (memory_mi * 3 / 4).max(8);
    let state = if app.enabled { "on" } else { "off" };
    format!(
        "port {PORT}\ndir /data\nappendonly yes\nappendfsync everysec\nmaxmemory {max}mb\nmaxmemory-policy volatile-lru\n\
         protected-mode no\nuser default off\nuser {ADMIN_USER} on #{} ~* &* +@all\nuser {} {state} #{} {}\n",
        sha(admin_pw),
        app.user,
        sha(app.password),
        APP_RULES.join(" ")
    )
}

fn mebibytes(s: &str) -> i64 {
    let (n, mul) = if let Some(n) = s.strip_suffix("Gi") {
        (n, 1024.0)
    } else if let Some(n) = s.strip_suffix("Mi") {
        (n, 1.0)
    } else {
        (s, 1.0 / 1048576.0)
    };
    (n.parse::<f64>().unwrap_or(64.0) * mul) as i64
}

/// 写配置文件（Secret）；返回管理员口令
pub async fn write_config(client: &Client, c: &ClusterSpec, app: &Account<'_>) -> Result<String, OpError> {
    k8s::ensure_namespace(client, &c.namespace, MANAGER).await?;
    let admin_pw = k8s::ensure_admin_secret(client, &c.namespace, &c.name, labels_of(c), MANAGER).await?;
    let secret = Secret {
        metadata: meta(c, &format!("{}-config", c.name)),
        string_data: Some(BTreeMap::from([("valkey.conf".into(), config(&admin_pw, app, mebibytes(&c.memory)))])),
        ..Default::default()
    };
    Api::<Secret>::namespaced(client.clone(), &c.namespace)
        .patch(&format!("{}-config", c.name), &PatchParams::apply(MANAGER).force(), &Patch::Apply(&secret))
        .await?;
    Ok(admin_pw)
}

/// 配置文件里业务账号当前是否开着；还没有配置文件时为 false
pub async fn enabled_in_config(client: &Client, namespace: &str, name: &str, user: &str) -> Result<bool, OpError> {
    let s = Api::<Secret>::namespaced(client.clone(), namespace).get_opt(&format!("{name}-config")).await?;
    let text =
        s.and_then(|s| s.data).and_then(|d| d.get("valkey.conf").map(|b| String::from_utf8_lossy(&b.0).to_string())).unwrap_or_default();
    Ok(text.lines().any(|l| l.starts_with(&format!("user {user} on "))))
}

/// 实例当前的规格（从 StatefulSet 读），改配置文件时沿用
pub async fn current_spec(client: &Client, namespace: &str, name: &str) -> Result<ClusterSpec, OpError> {
    let sts = Api::<StatefulSet>::namespaced(client.clone(), namespace).get_opt(name).await?;
    let res = sts
        .as_ref()
        .and_then(|s| s.spec.template.spec.as_ref())
        .and_then(|p| p.containers.first())
        .and_then(|c| c.resources.as_ref())
        .and_then(|r| r.requests.clone())
        .unwrap_or_default();
    let get = |k: &str, d: &str| res.get(k).map(|q| q.0.clone()).unwrap_or_else(|| d.into());
    let tenant = sts.as_ref().and_then(|s| s.metadata.labels.as_ref()).and_then(|l| l.get(labels::TENANT).cloned()).unwrap_or_default();
    Ok(ClusterSpec {
        namespace: namespace.into(),
        name: name.into(),
        tenant,
        cpu: get("cpu", DEFAULT_CPU),
        memory: get("memory", DEFAULT_MEMORY),
        storage: DEFAULT_STORAGE.into(),
    })
}

/// 建好实例（已存在则保持）
pub async fn ensure(client: &Client, c: &ClusterSpec) -> Result<(), OpError> {
    let pp = PatchParams::apply(MANAGER).force();
    let sel = BTreeMap::from([(CLUSTER_LABEL.to_string(), c.name.clone())]);
    let svc = Service {
        metadata: meta(c, &c.name),
        spec: Some(ServiceSpec {
            selector: Some(sel.clone()),
            ports: Some(vec![ServicePort { name: Some("redis".into()), port: PORT, ..Default::default() }]),
            ..Default::default()
        }),
        ..Default::default()
    };
    Api::<Service>::namespaced(client.clone(), &c.namespace).patch(&c.name, &pp, &Patch::Apply(&svc)).await?;

    let q = |s: &str| Quantity(s.into());
    // 用 TCP 端口探活：探针不需要口令
    let probe = Probe {
        exec: Some(ExecAction { command: Some(vec!["sh".into(), "-c".into(), format!("nc -z 127.0.0.1 {PORT}")]) }),
        period_seconds: Some(5),
        failure_threshold: Some(3),
        ..Default::default()
    };
    let (uid, gid) = (id_from("KV_UID", 999), id_from("KV_GID", 1000));
    let sts = StatefulSet {
        metadata: meta(c, &c.name),
        spec: StatefulSetSpec {
            replicas: Some(1),
            service_name: Some(c.name.clone()),
            selector: LabelSelector { match_labels: Some(sel), ..Default::default() },
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta { labels: Some(labels_of(c)), ..Default::default() }),
                spec: Some(PodSpec {
                    automount_service_account_token: Some(false),
                    enable_service_links: Some(false),
                    termination_grace_period_seconds: Some(10),
                    // 直接以 valkey 用户运行 valkey-server，不经过入口脚本切换用户
                    security_context: Some(PodSecurityContext {
                        run_as_user: Some(uid),
                        run_as_group: Some(gid),
                        run_as_non_root: Some(true),
                        fs_group: Some(gid),
                        ..Default::default()
                    }),
                    containers: vec![Container {
                        name: "valkey".into(),
                        image: Some(image()),
                        command: Some(vec!["valkey-server".into(), "/etc/valkey/valkey.conf".into()]),
                        ports: Some(vec![ContainerPort { name: Some("redis".into()), container_port: PORT, ..Default::default() }]),
                        startup_probe: Some(Probe { failure_threshold: Some(60), ..probe.clone() }),
                        readiness_probe: Some(probe.clone()),
                        liveness_probe: Some(Probe { period_seconds: Some(10), failure_threshold: Some(6), ..probe }),
                        resources: Some(ResourceRequirements {
                            requests: Some(BTreeMap::from([("cpu".into(), q(&c.cpu)), ("memory".into(), q(&c.memory))])),
                            limits: Some(BTreeMap::from([("memory".into(), q(&c.memory))])),
                            ..Default::default()
                        }),
                        volume_mounts: Some(vec![
                            VolumeMount { name: "data".into(), mount_path: "/data".into(), ..Default::default() },
                            VolumeMount {
                                name: "config".into(),
                                mount_path: "/etc/valkey".into(),
                                read_only: Some(true),
                                ..Default::default()
                            },
                        ]),
                        ..Default::default()
                    }],
                    volumes: Some(vec![Volume {
                        name: "config".into(),
                        secret: Some(SecretVolumeSource { secret_name: Some(format!("{}-config", c.name)), ..Default::default() }),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
            },
            volume_claim_templates: Some(vec![PersistentVolumeClaim {
                metadata: ObjectMeta { name: Some("data".into()), labels: Some(labels_of(c)), ..Default::default() },
                spec: Some(PersistentVolumeClaimSpec {
                    access_modes: Some(vec!["ReadWriteOnce".into()]),
                    resources: Some(VolumeResourceRequirements {
                        requests: Some(BTreeMap::from([("storage".into(), q(&c.storage))])),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            ..Default::default()
        },
        ..Default::default()
    };
    Api::<StatefulSet>::namespaced(client.clone(), &c.namespace).patch(&c.name, &pp, &Patch::Apply(&sts)).await?;
    Ok(())
}

/// 移除实例；keep_data 为 false 时连配置、口令和数据卷一起删除
pub async fn remove(client: &Client, namespace: &str, name: &str, keep_data: bool) -> Result<(), OpError> {
    k8s::remove_cluster(client, namespace, name, CLUSTER_LABEL, keep_data).await?;
    if !keep_data {
        match Api::<Secret>::namespaced(client.clone(), namespace).delete(&format!("{name}-config"), &Default::default()).await {
            Ok(_) => {}
            Err(kube::Error::Api(s)) if s.code == 404 => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_holds_only_hashes() {
        let c = config("adminpw", &Account { user: "u_orders", password: "s3cret", enabled: true }, 64);
        assert!(!c.contains("adminpw") && !c.contains("s3cret"));
        assert!(c.contains("user default off"));
        assert!(c.contains(&format!("user u_orders on #{}", sha("s3cret"))));
        assert!(c.contains("maxmemory 48mb"));
        let off = config("a", &Account { user: "u", password: "p", enabled: false }, 64);
        assert!(off.contains("user u off "));
    }

    #[test]
    fn user_names_are_safe() {
        assert!(valid_user("u_orders-1"));
        assert!(!valid_user("bad user"));
        assert!(!valid_user("x\nuser default on"));
        assert!(!valid_user(ADMIN_USER));
        assert!(!valid_user("default"));
    }

    #[test]
    fn memory_parsing() {
        assert_eq!(mebibytes("64Mi"), 64);
        assert_eq!(mebibytes("1Gi"), 1024);
    }
}
