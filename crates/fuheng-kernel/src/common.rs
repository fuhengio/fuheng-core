// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 各控制器共用的部分。

use std::fmt::Debug;

use fuheng_api::{KERNEL_MANAGER, labels};
use k8s_openapi::NamespaceResourceScope;
use kube::{
    Client, Resource, ResourceExt,
    api::{Api, Patch, PatchParams},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::json;
use tracing::info;

use crate::provider::Providers;

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("K8s 调用失败：{0}")]
    Kube(#[from] kube::Error),
}

pub struct Ctx {
    pub client: Client,
    pub providers: Providers,
}

pub fn is_not_found(e: &kube::Error) -> bool {
    matches!(e, kube::Error::Api(s) if s.code == 404)
}

/// 对象的租户、项目、环境，取自命令行写入的标签
pub struct Owner {
    pub tenant: String,
    pub project: Option<String>,
    pub env: Option<String>,
}

pub fn owner_of<K: ResourceExt>(obj: &K) -> Option<Owner> {
    let l = obj.labels();
    Some(Owner { tenant: l.get(labels::TENANT)?.clone(), project: l.get(labels::PROJECT).cloned(), env: l.get(labels::ENV).cloned() })
}

/// 状态没变就不写，避免"写状态 → 触发监听 → 再协调"的空转。
/// 用服务端应用写：本次没给出的字段（如已消失的 message）会被一并移除
pub async fn write_status<K, S>(client: &Client, obj: &K, current: Option<&S>, st: &S) -> Result<(), Error>
where
    K: Resource<DynamicType = (), Scope = NamespaceResourceScope> + Clone + DeserializeOwned + Debug,
    S: Serialize + PartialEq,
{
    if current == Some(st) {
        return Ok(());
    }
    let ns = obj.namespace().unwrap_or_default();
    let name = obj.name_any();
    let kind = K::kind(&());
    let api: Api<K> = Api::namespaced(client.clone(), &ns);
    let body = json!({ "apiVersion": fuheng_api::API_VERSION, "kind": kind, "status": st });
    match api.patch_status(&name, &PatchParams::apply(KERNEL_MANAGER).force(), &Patch::Apply(&body)).await {
        Ok(_) => {
            let phase = serde_json::to_value(st).ok().and_then(|v| v["phase"].as_str().map(String::from)).unwrap_or_default();
            info!(object = %format!("{kind} {ns}/{name}"), %phase, "状态已更新");
            Ok(())
        }
        // 协调期间对象被删除：无事可做
        Err(e) if is_not_found(&e) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// 生成随机口令：字母和数字，免去各种转义问题
pub fn random_secret(len: usize) -> String {
    use rand::{Rng, distr::Alphanumeric};
    rand::rng().sample_iter(&Alphanumeric).take(len).map(char::from).collect()
}

pub fn short_hash(s: &str, n: usize) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>()[..n].to_string()
}
