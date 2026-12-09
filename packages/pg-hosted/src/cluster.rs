// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! PostgreSQL 集群在 K8s 里的对象：管理员口令、Service、StatefulSet。
//!
//! 共用模式（instance: shared）每个租户一个集群，放在租户命名空间，每个 Data 是其中一个库；
//! 独立模式（instance: dedicated）每个 Data 一个集群，放在 Data 所在的命名空间。

use std::collections::BTreeMap;

use fuheng_api::labels;
use k8s_openapi::{
    api::{
        apps::v1::{StatefulSet, StatefulSetSpec},
        core::v1::{
            Container, ContainerPort, EnvVar, EnvVarSource, ExecAction, PersistentVolumeClaim, PersistentVolumeClaimSpec,
            PodSecurityContext, PodSpec, PodTemplateSpec, Probe, ResourceRequirements, SecretKeySelector, Service, ServicePort,
            ServiceSpec, VolumeMount, VolumeResourceRequirements,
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

use fuheng_provider_kit::{OpError, k8s};

/// 默认的 PostgreSQL 镜像；私有化或离线部署时用环境变量 PG_IMAGE 指向内部镜像仓库
/// 请求里没写资源时的默认规格；Describe 里按同样的值声明（契约 L11）。CPU、内存两类实例相同，数据盘不同
pub const DEFAULT_CPU: &str = "50m";
pub const DEFAULT_MEMORY: &str = "256Mi";
pub const DEDICATED_STORAGE: &str = "1Gi";
pub const SHARED_STORAGE: &str = "2Gi";
pub const IMAGE: &str = "docker.io/library/postgres:17-alpine";

pub fn image() -> String {
    std::env::var("PG_IMAGE").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| IMAGE.to_string())
}
/// 镜像里 postgres 用户的 uid（官方 alpine 镜像为 70，Debian 镜像为 999）；换镜像时用 PG_UID 指定
pub fn run_as_uid() -> i64 {
    std::env::var("PG_UID").ok().and_then(|s| s.parse().ok()).unwrap_or(70)
}
pub const ENGINE_VERSION: &str = "17";
pub const PORT: i32 = 5432;
pub const MANAGER: &str = "fuheng-pg-hosted";
const CLUSTER_LABEL: &str = "fuheng.dev/pg-cluster";

pub struct ClusterSpec {
    pub namespace: String,
    pub name: String,
    pub tenant: String,
    pub cpu: Option<String>,
    pub memory: Option<String>,
    pub storage: String,
}

fn cluster_labels(c: &ClusterSpec) -> BTreeMap<String, String> {
    BTreeMap::from([
        (CLUSTER_LABEL.into(), c.name.clone()),
        (labels::MANAGED_BY.into(), MANAGER.into()),
        (labels::NAME.into(), "postgresql".into()),
        (labels::TENANT.into(), c.tenant.clone()),
    ])
}

fn meta(c: &ClusterSpec, name: &str) -> ObjectMeta {
    ObjectMeta { name: Some(name.into()), namespace: Some(c.namespace.clone()), labels: Some(cluster_labels(c)), ..Default::default() }
}

/// 建好集群（已存在则保持），返回管理员口令
pub async fn ensure(client: &Client, c: &ClusterSpec) -> Result<String, OpError> {
    let pp = PatchParams::apply(MANAGER).force();
    k8s::ensure_namespace(client, &c.namespace, MANAGER).await?;
    let admin_name = format!("{}-admin", c.name);
    let password = k8s::ensure_admin_secret(client, &c.namespace, &c.name, cluster_labels(c), MANAGER).await?;

    let sel = BTreeMap::from([(CLUSTER_LABEL.to_string(), c.name.clone())]);
    let svc = Service {
        metadata: meta(c, &c.name),
        spec: Some(ServiceSpec {
            selector: Some(sel.clone()),
            ports: Some(vec![ServicePort { name: Some("postgres".into()), port: PORT, ..Default::default() }]),
            ..Default::default()
        }),
        ..Default::default()
    };
    Api::<Service>::namespaced(client.clone(), &c.namespace).patch(&c.name, &pp, &Patch::Apply(&svc)).await?;

    let mut requests = BTreeMap::from([("cpu".to_string(), Quantity(c.cpu.clone().unwrap_or_else(|| DEFAULT_CPU.into())))]);
    let memory = c.memory.clone().unwrap_or_else(|| DEFAULT_MEMORY.into());
    requests.insert("memory".into(), Quantity(memory.clone()));
    let probe = Probe {
        exec: Some(ExecAction {
            command: Some(vec!["pg_isready".into(), "-U".into(), "postgres".into(), "-h".into(), "127.0.0.1".into()]),
        }),
        period_seconds: Some(5),
        failure_threshold: Some(3),
        ..Default::default()
    };
    let sts = StatefulSet {
        metadata: meta(c, &c.name),
        spec: StatefulSetSpec {
            replicas: Some(1),
            service_name: Some(c.name.clone()),
            selector: LabelSelector { match_labels: Some(sel), ..Default::default() },
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta { labels: Some(cluster_labels(c)), ..Default::default() }),
                spec: Some(PodSpec {
                    automount_service_account_token: Some(false),
                    enable_service_links: Some(false),
                    termination_grace_period_seconds: Some(30),
                    // 直接以 postgres 用户运行：入口脚本就不再用 gosu 切换用户
                    // （gosu 在 Linux 7.0 内核上会卡死空转，PostgreSQL 根本起不来），也少一个以 root 运行的容器
                    security_context: Some(PodSecurityContext {
                        run_as_user: Some(run_as_uid()),
                        run_as_group: Some(run_as_uid()),
                        run_as_non_root: Some(true),
                        fs_group: Some(run_as_uid()),
                        ..Default::default()
                    }),
                    containers: vec![Container {
                        name: "postgres".into(),
                        image: Some(image()),
                        // 微型档友好的参数；连接数与共享缓冲区按小机器取值
                        args: Some(["-c", "max_connections=100", "-c", "shared_buffers=32MB"].map(String::from).to_vec()),
                        env: Some(vec![
                            EnvVar {
                                name: "POSTGRES_PASSWORD".into(),
                                value_from: Some(EnvVarSource {
                                    secret_key_ref: Some(SecretKeySelector {
                                        name: admin_name.clone(),
                                        key: "password".into(),
                                        ..Default::default()
                                    }),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            },
                            EnvVar { name: "PGDATA".into(), value: Some("/var/lib/postgresql/data/pgdata".into()), ..Default::default() },
                        ]),
                        ports: Some(vec![ContainerPort { name: Some("postgres".into()), container_port: PORT, ..Default::default() }]),
                        // 首次启动要初始化数据目录，慢盘上可能超过一分钟：启动探针最多等 5 分钟，
                        // 通过之后存活探针才接手，否则初始化中途会被误杀并反复重来
                        startup_probe: Some(Probe { period_seconds: Some(5), failure_threshold: Some(60), ..probe.clone() }),
                        readiness_probe: Some(probe.clone()),
                        liveness_probe: Some(Probe { period_seconds: Some(10), failure_threshold: Some(6), ..probe }),
                        resources: Some(ResourceRequirements {
                            requests: Some(requests),
                            limits: Some(BTreeMap::from([("memory".to_string(), Quantity(memory))])),
                            ..Default::default()
                        }),
                        volume_mounts: Some(vec![VolumeMount {
                            name: "data".into(),
                            mount_path: "/var/lib/postgresql/data".into(),
                            ..Default::default()
                        }]),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
            },
            volume_claim_templates: Some(vec![PersistentVolumeClaim {
                metadata: ObjectMeta { name: Some("data".into()), labels: Some(cluster_labels(c)), ..Default::default() },
                spec: Some(PersistentVolumeClaimSpec {
                    access_modes: Some(vec!["ReadWriteOnce".into()]),
                    resources: Some(VolumeResourceRequirements {
                        requests: Some(BTreeMap::from([("storage".to_string(), Quantity(c.storage.clone()))])),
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
    Ok(password)
}

/// 移除独立集群的计算部分；keep_data 为 false 时连数据卷一起删除
pub async fn remove(client: &Client, namespace: &str, name: &str, keep_data: bool) -> Result<(), OpError> {
    k8s::remove_cluster(client, namespace, name, CLUSTER_LABEL, keep_data).await
}
