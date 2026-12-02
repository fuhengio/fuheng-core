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
            Container, ContainerPort, EnvVar, EnvVarSource, ExecAction, Namespace, PersistentVolumeClaim, PersistentVolumeClaimSpec,
            PodSecurityContext, PodSpec, PodTemplateSpec, Probe, ResourceRequirements, Secret, SecretKeySelector, Service, ServicePort,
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
    api::{Api, DeleteParams, ListParams, Patch, PatchParams},
};

use crate::store::OpError;

/// 默认的 PostgreSQL 镜像；私有化或离线部署时用环境变量 PG_IMAGE 指向内部镜像仓库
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

fn random_password() -> String {
    use rand::{Rng, distr::Alphanumeric};
    rand::rng().sample_iter(&Alphanumeric).take(32).map(char::from).collect()
}

fn meta(c: &ClusterSpec, name: &str) -> ObjectMeta {
    ObjectMeta { name: Some(name.into()), namespace: Some(c.namespace.clone()), labels: Some(cluster_labels(c)), ..Default::default() }
}

/// 建好集群（已存在则保持），返回管理员口令
pub async fn ensure(client: &Client, c: &ClusterSpec) -> Result<String, OpError> {
    let pp = PatchParams::apply(MANAGER).force();
    // 命名空间通常已由内核建好；独立部署时兜底
    let nss: Api<Namespace> = Api::all(client.clone());
    if nss.get_opt(&c.namespace).await?.is_none() {
        let ns = serde_json::json!({ "apiVersion": "v1", "kind": "Namespace", "metadata": { "name": c.namespace } });
        nss.patch(&c.namespace, &pp, &Patch::Apply(&ns)).await?;
    }

    let secrets: Api<Secret> = Api::namespaced(client.clone(), &c.namespace);
    let admin_name = format!("{}-admin", c.name);
    let password = match secrets.get_opt(&admin_name).await? {
        Some(s) => s
            .data
            .and_then(|d| d.get("password").map(|b| String::from_utf8_lossy(&b.0).to_string()))
            .ok_or_else(|| OpError::new(fuheng_proto::v0::error::Code::Internal, format!("{admin_name} 缺少 password")))?,
        None => {
            let pw = random_password();
            let s = Secret {
                metadata: meta(c, &admin_name),
                string_data: Some(BTreeMap::from([("password".into(), pw.clone())])),
                ..Default::default()
            };
            secrets.patch(&admin_name, &pp, &Patch::Apply(&s)).await?;
            pw
        }
    };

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

    let mut requests = BTreeMap::from([("cpu".to_string(), Quantity(c.cpu.clone().unwrap_or_else(|| "50m".into())))]);
    let memory = c.memory.clone().unwrap_or_else(|| "256Mi".into());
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

/// 读取 SecretMount 引用的账号：(username, password)
pub async fn read_account(client: &Client, secret_ref: &str) -> Result<(String, String), OpError> {
    use fuheng_proto::v0::error::Code;
    let (ns, name) = fuheng_api::keystore::parse_secret_ref(secret_ref)
        .ok_or_else(|| OpError::new(Code::InvalidArgument, format!("凭证引用格式不对：{secret_ref}")))?;
    let s = Api::<Secret>::namespaced(client.clone(), ns)
        .get_opt(name)
        .await?
        .ok_or_else(|| OpError::retryable(Code::PreconditionFailed, format!("找不到凭证 {secret_ref}")))?;
    let data = s.data.unwrap_or_default();
    let get = |k: &str| data.get(k).map(|b| String::from_utf8_lossy(&b.0).to_string()).filter(|v| !v.is_empty());
    match (get("username"), get("password")) {
        (Some(u), Some(p)) => Ok((u, p)),
        _ => Err(OpError::new(Code::InvalidArgument, format!("凭证 {secret_ref} 必须含 username 和 password 两个键"))),
    }
}

/// 移除独立集群的计算部分；keep_data 为 false 时连数据卷一起删除
pub async fn remove(client: &Client, namespace: &str, name: &str, keep_data: bool) -> Result<(), OpError> {
    let dp = DeleteParams::default();
    let ignore404 = |r: Result<(), kube::Error>| match r {
        Err(kube::Error::Api(s)) if s.code == 404 => Ok(()),
        other => other,
    };
    ignore404(Api::<StatefulSet>::namespaced(client.clone(), namespace).delete(name, &dp).await.map(|_| ()))?;
    ignore404(Api::<Service>::namespaced(client.clone(), namespace).delete(name, &dp).await.map(|_| ()))?;
    if !keep_data {
        ignore404(Api::<Secret>::namespaced(client.clone(), namespace).delete(&format!("{name}-admin"), &dp).await.map(|_| ()))?;
        let pvcs: Api<PersistentVolumeClaim> = Api::namespaced(client.clone(), namespace);
        pvcs.delete_collection(&dp, &ListParams::default().labels(&format!("{CLUSTER_LABEL}={name}"))).await?;
    }
    Ok(())
}
