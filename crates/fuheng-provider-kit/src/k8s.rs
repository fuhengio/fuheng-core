// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 各能力包都要做的 K8s 操作：读凭证、建命名空间、管理员口令、移除集群。

use std::collections::BTreeMap;

use fuheng_proto::v0::error::Code;
use k8s_openapi::{
    api::{
        apps::v1::StatefulSet,
        core::v1::{Namespace, PersistentVolumeClaim, Pod, Secret, Service},
    },
    apimachinery::pkg::apis::meta::v1::ObjectMeta,
};
use kube::{
    Client,
    api::{Api, DeleteParams, ListParams, Patch, PatchParams},
};

use crate::store::OpError;

pub fn random_password(len: usize) -> String {
    use rand::{Rng, distr::Alphanumeric};
    rand::rng().sample_iter(&Alphanumeric).take(len).map(char::from).collect()
}

pub fn short_hash(s: &str, n: usize) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>()[..n].to_string()
}

/// 读取 SecretMount 引用的账号：(username, password)
pub async fn read_account(client: &Client, secret_ref: &str) -> Result<(String, String), OpError> {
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

/// 命名空间通常已由内核建好；独立部署时兜底
pub async fn ensure_namespace(client: &Client, ns: &str, manager: &str) -> Result<(), OpError> {
    let nss: Api<Namespace> = Api::all(client.clone());
    if nss.get_opt(ns).await?.is_none() {
        let body = serde_json::json!({ "apiVersion": "v1", "kind": "Namespace", "metadata": { "name": ns } });
        nss.patch(ns, &PatchParams::apply(manager).force(), &Patch::Apply(&body)).await?;
    }
    Ok(())
}

/// 集群管理员口令放在 <集群名>-admin 这个 Secret 里；没有就生成一个
pub async fn ensure_admin_secret(
    client: &Client,
    ns: &str,
    cluster: &str,
    labels: BTreeMap<String, String>,
    manager: &str,
) -> Result<String, OpError> {
    let secrets: Api<Secret> = Api::namespaced(client.clone(), ns);
    let name = format!("{cluster}-admin");
    if let Some(s) = secrets.get_opt(&name).await? {
        return s
            .data
            .and_then(|d| d.get("password").map(|b| String::from_utf8_lossy(&b.0).to_string()))
            .ok_or_else(|| OpError::new(Code::Internal, format!("{name} 缺少 password")));
    }
    let pw = random_password(32);
    let s = Secret {
        metadata: ObjectMeta { name: Some(name.clone()), namespace: Some(ns.into()), labels: Some(labels), ..Default::default() },
        string_data: Some(BTreeMap::from([("password".into(), pw.clone())])),
        ..Default::default()
    };
    secrets.patch(&name, &PatchParams::apply(manager).force(), &Patch::Apply(&s)).await?;
    Ok(pw)
}

/// 读出集群管理员口令
pub async fn admin_password(client: &Client, ns: &str, cluster: &str) -> Result<String, OpError> {
    let s = Api::<Secret>::namespaced(client.clone(), ns)
        .get_opt(&format!("{cluster}-admin"))
        .await?
        .ok_or_else(|| OpError::new(Code::PreconditionFailed, "集群的管理员口令不存在"))?;
    s.data
        .and_then(|d| d.get("password").map(|b| String::from_utf8_lossy(&b.0).to_string()))
        .ok_or_else(|| OpError::new(Code::Internal, "管理员口令为空"))
}

/// 移除一个集群（同名的 StatefulSet 与 Service）；keep_data 为 false 时连管理员口令和数据卷一起删除。
/// cluster_label 是数据卷上标明所属集群的标签键
pub async fn remove_cluster(client: &Client, ns: &str, name: &str, cluster_label: &str, keep_data: bool) -> Result<(), OpError> {
    let dp = DeleteParams::default();
    let ignore404 = |r: Result<(), kube::Error>| match r {
        Err(kube::Error::Api(s)) if s.code == 404 => Ok(()),
        other => other,
    };
    ignore404(Api::<StatefulSet>::namespaced(client.clone(), ns).delete(name, &dp).await.map(|_| ()))?;
    ignore404(Api::<Service>::namespaced(client.clone(), ns).delete(name, &dp).await.map(|_| ()))?;
    if !keep_data {
        ignore404(Api::<Secret>::namespaced(client.clone(), ns).delete(&format!("{name}-admin"), &dp).await.map(|_| ()))?;
        let pvcs: Api<PersistentVolumeClaim> = Api::namespaced(client.clone(), ns);
        pvcs.delete_collection(&dp, &ListParams::default().labels(&format!("{cluster_label}={name}"))).await?;
    }
    Ok(())
}

/// 有状态集更新后，换掉还停在旧版本、又没就绪的 Pod。
///
/// StatefulSet 按序滚动：旧版本的 Pod 起不来（例如上一次把内存改得太小、一直崩溃）时，
/// 控制器会一直等它就绪，改回正确的描述也不会替换它，回滚就此卡住直到超时冻结。
/// 这里只删"版本不是最新、且未就绪"的 Pod，正在服务的 Pod 不动；数据在卷上，不受影响。
pub async fn replace_stuck_pods(client: &Client, ns: &str, sts: &str) -> Result<(), OpError> {
    let Some(s) = Api::<StatefulSet>::namespaced(client.clone(), ns).get_opt(sts).await? else { return Ok(()) };
    let Some(update) = s.status.as_ref().and_then(|st| st.update_revision.clone()) else { return Ok(()) };
    let replicas = s.spec.replicas.unwrap_or(1);
    let pods: Api<Pod> = Api::namespaced(client.clone(), ns);
    for i in 0..replicas {
        let name = format!("{sts}-{i}");
        let Some(p) = pods.get_opt(&name).await? else { continue };
        let rev = p.metadata.labels.as_ref().and_then(|l| l.get("controller-revision-hash").cloned()).unwrap_or_default();
        let ready = p
            .status
            .as_ref()
            .and_then(|st| st.conditions.as_ref())
            .is_some_and(|c| c.iter().any(|c| c.type_ == "Ready" && c.status == "True"));
        if rev != update && !ready {
            tracing::info!(pod = %name, from = %rev, to = %update, "替换停在旧版本且未就绪的 Pod");
            pods.delete(&name, &DeleteParams::default()).await?;
        }
    }
    Ok(())
}

/// 等 fut 完成（通常是等实例就绪），期间每 5 秒检查一次有状态集里卡住的 Pod 并替换
pub async fn wait_replacing_stuck<T>(
    client: &Client,
    ns: &str,
    sts: &str,
    fut: impl std::future::Future<Output = Result<T, OpError>>,
) -> Result<T, OpError> {
    tokio::pin!(fut);
    loop {
        tokio::select! {
            r = &mut fut => return r,
            _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {
                if let Err(e) = replace_stuck_pods(client, ns, sts).await {
                    tracing::warn!(error = %e.message, "检查卡住的 Pod 失败");
                }
            }
        }
    }
}
