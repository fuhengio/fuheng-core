// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 操作与实例的登记。各能力包共用。
//!
//! 内存里一份，ConfigMap 里一份，适配器重启后能接着查到（契约 L3），
//! 幂等键至少保留 7 天（L2）。

use std::collections::{BTreeMap, HashMap, HashSet};

use fuheng_proto::v0::{self as pb, error::Code, operation::State};
use k8s_openapi::api::core::v1::ConfigMap;
use kube::{
    Client,
    api::{Api, Patch, PatchParams},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;
use tracing::warn;

pub const NAMESPACE: &str = "fuheng-system";
const KEEP_SECS: i64 = 7 * 86400;

/// 实例落在哪里。database 对没有"库"的引擎（如缓存）可以为空
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Placement {
    pub dedicated: bool,
    pub namespace: String,
    pub cluster: String,
    pub database: String,
    pub username: String,
    pub secret_ref: String,
    /// 创建实例的租户；之后的操作必须来自同一租户。早期登记的实例没有这一项
    #[serde(default)]
    pub tenant: String,
}

impl Placement {
    /// 集群服务的域名
    pub fn host(&self) -> String {
        format!("{}.{}.svc", self.cluster, self.namespace)
    }
}

/// 一次请求的全部参数，用于重启后续跑
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Job {
    pub method: String,
    pub instance: String,
    pub tenant: String,
    pub project: String,
    pub env: String,
    #[serde(default)]
    pub spec: serde_json::Value,
    #[serde(default)]
    pub secret_ref: String,
    #[serde(default)]
    pub resources: BTreeMap<String, String>,
    #[serde(default)]
    pub keep_data: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct OpRecord {
    pub id: String,
    pub key: String,
    pub fingerprint: String,
    pub job: Job,
    pub state: i32,
    #[serde(default)]
    pub substeps: Vec<String>,
    pub error: Option<(i32, String, bool)>,
    #[serde(default)]
    pub outputs: HashMap<String, String>,
    pub retry_safe: bool,
    pub rollback_safe: bool,
    pub started: i64,
    pub finished: Option<i64>,
    /// 截止时间（Unix 秒，契约 L6）：请求带了 deadline 用请求的，否则按方法的默认超时
    #[serde(default)]
    pub deadline: Option<i64>,
}

/// 契约 semantics.md 方法表的默认超时（秒）
pub fn default_timeout_secs(method: &str) -> i64 {
    match method {
        "Install" => 600,
        "Stop" => 120,
        "Backup" => 7200,
        "Restore" | "VerifyBackup" => 14400,
        _ => 300,
    }
}

impl OpRecord {
    pub fn to_pb(&self) -> pb::Operation {
        let ts = |s: i64| Some(prost_types::Timestamp { seconds: s, nanos: 0 });
        pb::Operation {
            id: self.id.clone(),
            state: self.state,
            progress_percent: if self.finished.is_some() { 100 } else { (self.substeps.len() as i32 * 25).min(90) },
            completed_substeps: self.substeps.clone(),
            error: self.error.clone().map(|(code, message, retryable)| pb::Error { code, message, retryable, remediation: String::new() }),
            outputs: self.outputs.clone(),
            retry_safe: self.retry_safe,
            rollback_safe: self.rollback_safe,
            started_at: ts(self.started),
            finished_at: self.finished.and_then(ts),
        }
    }
}

pub fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or_default()
}

#[derive(Default)]
struct Inner {
    ops: HashMap<String, OpRecord>,
    by_key: HashMap<String, String>,
    busy: HashSet<String>,
    instances: HashMap<String, Placement>,
}

pub struct Store {
    client: Client,
    /// 存放操作记录的 ConfigMap（各能力包各用一个，如 pg-hosted-state）
    configmap: String,
    manager: String,
    inner: Mutex<Inner>,
}

#[allow(clippy::large_enum_variant)] // 每次调用只构造一个，不值得装箱
pub enum Admit {
    /// 新操作，调用方应开始执行
    New(OpRecord),
    /// 幂等命中或被拒绝，直接返回这个操作
    Existing(pb::Operation),
}

impl Store {
    /// 从 ConfigMap 载入；返回未结束、需要续跑的操作
    pub async fn load(client: Client, configmap: &str, manager: &str) -> anyhow::Result<(Self, Vec<OpRecord>)> {
        let cms: Api<ConfigMap> = Api::namespaced(client.clone(), NAMESPACE);
        let mut inner = Inner::default();
        let mut resume = Vec::new();
        if let Some(cm) = cms.get_opt(configmap).await? {
            for (k, v) in cm.data.unwrap_or_default() {
                if let Some(id) = k.strip_prefix("op.") {
                    match serde_json::from_str::<OpRecord>(&v) {
                        Ok(op) if op.finished.is_none_or(|f| unix_now() - f < KEEP_SECS) => {
                            inner.by_key.insert(op.key.clone(), op.id.clone());
                            if op.finished.is_none() {
                                inner.busy.insert(op.job.instance.clone());
                                resume.push(op.clone());
                            }
                            inner.ops.insert(id.to_string(), op);
                        }
                        Ok(_) => {}
                        Err(e) => warn!(key = %k, error = %e, "忽略无法解析的操作记录"),
                    }
                } else if let Some(id) = k.strip_prefix("inst.")
                    && let Ok(p) = serde_json::from_str::<Placement>(&v)
                {
                    inner.instances.insert(id.to_string(), p);
                }
            }
        }
        Ok((Store { client, configmap: configmap.into(), manager: manager.into(), inner: Mutex::new(inner) }, resume))
    }

    async fn persist(&self, entries: serde_json::Map<String, serde_json::Value>) {
        let cms: Api<ConfigMap> = Api::namespaced(self.client.clone(), NAMESPACE);
        let cm = self.configmap.as_str();
        let body = json!({ "apiVersion": "v1", "kind": "ConfigMap", "metadata": { "name": cm }, "data": entries });
        // 合并补丁：只写本次变化的键；值为 null 表示删除
        let res = match cms.get_opt(cm).await {
            Ok(Some(_)) => cms.patch(cm, &PatchParams::default(), &Patch::Merge(&body)).await,
            _ => cms.patch(cm, &PatchParams::apply(&self.manager), &Patch::Apply(&body)).await,
        };
        if let Err(e) = res {
            warn!(error = %e, "写入操作记录失败，重启后可能查不到这次操作");
        }
    }

    async fn persist_op(&self, op: &OpRecord) {
        let mut m = serde_json::Map::new();
        m.insert(format!("op.{}", op.id), serde_json::Value::String(serde_json::to_string(op).unwrap_or_default()));
        self.persist(m).await;
    }

    /// 按幂等键登记一次会改变状态的调用（契约 L2、L10）
    pub async fn admit(&self, key: &str, fingerprint: String, job: Job) -> Admit {
        let mut g = self.inner.lock().await;
        if let Some(id) = g.by_key.get(key).cloned() {
            let op = &g.ops[&id];
            return Admit::Existing(if op.fingerprint == fingerprint {
                op.to_pb()
            } else {
                fuheng_proto::failed(new_id(), Code::Conflict, "幂等键相同但参数不同".into(), false)
            });
        }
        if g.busy.contains(&job.instance) {
            return Admit::Existing(fuheng_proto::failed(new_id(), Code::Conflict, "该实例上有进行中的操作".into(), true));
        }
        let op = OpRecord {
            id: new_id(),
            key: key.to_string(),
            fingerprint,
            job,
            state: State::Running as i32,
            substeps: Vec::new(),
            error: None,
            outputs: HashMap::new(),
            retry_safe: true,
            rollback_safe: true,
            started: unix_now(),
            finished: None,
            deadline: None,
        };
        g.busy.insert(op.job.instance.clone());
        g.by_key.insert(key.to_string(), op.id.clone());
        g.ops.insert(op.id.clone(), op.clone());
        drop(g);
        self.persist_op(&op).await;
        Admit::New(op)
    }

    pub async fn step(&self, id: &str, substep: &str) {
        let op = {
            let mut g = self.inner.lock().await;
            let Some(op) = g.ops.get_mut(id) else { return };
            op.substeps.push(substep.to_string());
            op.clone()
        };
        self.persist_op(&op).await;
    }

    pub async fn finish(&self, id: &str, result: Result<HashMap<String, String>, OpError>) {
        let op = {
            let mut g = self.inner.lock().await;
            let Some(op) = g.ops.get_mut(id) else { return };
            op.finished = Some(unix_now());
            match result {
                Ok(outputs) => {
                    op.state = State::Succeeded as i32;
                    op.outputs = outputs;
                }
                Err(e) => {
                    op.state = State::Failed as i32;
                    op.error = Some((e.code as i32, e.message, e.retryable));
                    op.retry_safe = e.retry_safe;
                    op.rollback_safe = e.rollback_safe;
                }
            }
            let op = op.clone();
            g.busy.remove(&op.job.instance);
            op
        };
        self.persist_op(&op).await;
    }

    pub async fn get(&self, id: &str) -> Option<pb::Operation> {
        self.inner.lock().await.ops.get(id).map(OpRecord::to_pb)
    }

    pub async fn placement(&self, instance: &str) -> Option<Placement> {
        self.inner.lock().await.instances.get(instance).cloned()
    }

    pub async fn set_placement(&self, instance: &str, p: Option<Placement>) {
        let mut m = serde_json::Map::new();
        {
            let mut g = self.inner.lock().await;
            match &p {
                Some(p) => {
                    g.instances.insert(instance.to_string(), p.clone());
                }
                None => {
                    g.instances.remove(instance);
                }
            }
        }
        m.insert(
            format!("inst.{instance}"),
            p.map(|p| serde_json::Value::String(serde_json::to_string(&p).unwrap_or_default())).unwrap_or(serde_json::Value::Null),
        );
        self.persist(m).await;
    }
}

/// 执行失败的原因
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct OpError {
    pub code: Code,
    pub message: String,
    pub retryable: bool,
    /// 原样重试是否安全：失败时没留下会妨碍重试的半成品（契约 L4）
    pub retry_safe: bool,
    /// 按上一版描述恢复是否安全（契约 L4）。两者都为 false 时内核冻结该实例（K4）
    pub rollback_safe: bool,
}

impl OpError {
    pub fn new(code: Code, message: impl Into<String>) -> Self {
        OpError { code, message: message.into(), retryable: false, retry_safe: true, rollback_safe: true }
    }
    pub fn retryable(code: Code, message: impl Into<String>) -> Self {
        OpError { code, message: message.into(), retryable: true, retry_safe: true, rollback_safe: true }
    }
    /// 留下了半成品、既不能重试也不能按上一版恢复：需要人工处理
    pub fn needs_human(code: Code, message: impl Into<String>) -> Self {
        OpError { code, message: message.into(), retryable: false, retry_safe: false, rollback_safe: false }
    }
}

impl From<kube::Error> for OpError {
    fn from(e: kube::Error) -> Self {
        OpError::retryable(Code::Unavailable, format!("K8s 调用失败：{e}"))
    }
}

#[cfg(feature = "postgres")]
impl From<tokio_postgres::Error> for OpError {
    fn from(e: tokio_postgres::Error) -> Self {
        let detail = e.as_db_error().map(|d| d.message().to_string()).unwrap_or_else(|| e.to_string());
        OpError::retryable(Code::Unavailable, format!("数据库操作失败：{detail}"))
    }
}

pub fn new_id() -> String {
    use rand::Rng;
    let n: u128 = rand::rng().random();
    format!("op-{n:032x}")
}
