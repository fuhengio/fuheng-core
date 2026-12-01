// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! fuheng install：安装契约 CRD 和内核。CRD 与部署清单在编译时打包进命令行。

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use k8s_openapi::{api::apps::v1::Deployment, apiextensions_apiserver::pkg::apis::apiextensions::v1::CustomResourceDefinition};
use kube::{
    Client,
    api::{Api, ApiResource, DynamicObject, GroupVersionKind, Patch, PatchParams},
};
use serde::Deserialize;
use serde_json::Value;

pub const DEFAULT_IMAGE: &str = concat!("fuheng/kernel:", env!("CARGO_PKG_VERSION"));
const MANAGER: &str = "fuheng-install";

/// 契约 CRD，来自 contract/crds（scripts/sync-contract.sh 同步）
const CRDS: &[(&str, &str)] = &[
    ("agents", include_str!("../../../contract/crds/agents.fuheng.dev.yaml")),
    ("apps", include_str!("../../../contract/crds/apps.fuheng.dev.yaml")),
    ("credentials", include_str!("../../../contract/crds/credentials.fuheng.dev.yaml")),
    ("data", include_str!("../../../contract/crds/data.fuheng.dev.yaml")),
    ("jobs", include_str!("../../../contract/crds/jobs.fuheng.dev.yaml")),
    ("models", include_str!("../../../contract/crds/models.fuheng.dev.yaml")),
    ("policies", include_str!("../../../contract/crds/policies.fuheng.dev.yaml")),
    ("routes", include_str!("../../../contract/crds/routes.fuheng.dev.yaml")),
];
const CONTRACT_REF: &str = include_str!("../../../contract/CONTRACT_REF");
const KERNEL_MANIFEST: &str = include_str!("../../../deploy/kernel.yaml");

/// 清单里出现的资源种类：(apiVersion, kind) → (复数, 是否属于命名空间)
fn resource_of(api_version: &str, kind: &str) -> Result<(ApiResource, bool)> {
    let (plural, namespaced) = match kind {
        "Namespace" => ("namespaces", false),
        "ServiceAccount" => ("serviceaccounts", true),
        "ClusterRole" => ("clusterroles", false),
        "ClusterRoleBinding" => ("clusterrolebindings", false),
        "Deployment" => ("deployments", true),
        "CustomResourceDefinition" => ("customresourcedefinitions", false),
        other => bail!("清单里有不认识的资源种类 {other}"),
    };
    let (group, version) = api_version.rsplit_once('/').unwrap_or(("", api_version));
    Ok((ApiResource::from_gvk_with_plural(&GroupVersionKind::gvk(group, version, kind), plural), namespaced))
}

fn docs(text: &str) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for de in serde_yaml::Deserializer::from_str(text) {
        let v = Value::deserialize(de)?;
        if !v.is_null() {
            out.push(v);
        }
    }
    Ok(out)
}

async fn apply(client: &Client, doc: &Value) -> Result<String> {
    let api_version = doc["apiVersion"].as_str().unwrap_or_default();
    let kind = doc["kind"].as_str().unwrap_or_default();
    let name = doc["metadata"]["name"].as_str().unwrap_or_default();
    let (ar, namespaced) = resource_of(api_version, kind)?;
    let api: Api<DynamicObject> = if namespaced {
        Api::namespaced_with(client.clone(), doc["metadata"]["namespace"].as_str().unwrap_or("default"), &ar)
    } else {
        Api::all_with(client.clone(), &ar)
    };
    api.patch(name, &PatchParams::apply(MANAGER).force(), &Patch::Apply(doc)).await.with_context(|| format!("安装 {kind} {name} 失败"))?;
    Ok(format!("{kind} {name}"))
}

async fn wait_until<F, Fut>(what: &str, timeout: Duration, mut check: F) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<bool>>,
{
    let start = Instant::now();
    loop {
        if check().await? {
            return Ok(());
        }
        if start.elapsed() > timeout {
            bail!("等待{what}超时（{} 秒）", timeout.as_secs());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

pub async fn install(client: &Client, image: &str, crds_only: bool) -> Result<()> {
    let start = Instant::now();
    println!("安装契约 CRD（契约版本 {}）", CONTRACT_REF.trim().get(..7).unwrap_or("未知"));
    let crd_api: Api<CustomResourceDefinition> = Api::all(client.clone());
    for (plural, text) in CRDS {
        for d in docs(text)? {
            apply(client, &d).await?;
        }
        let name = format!("{plural}.fuheng.dev");
        wait_until(&format!(" CRD {name} 生效"), Duration::from_secs(60), || async {
            let crd = crd_api.get(&name).await?;
            Ok(crd.status.and_then(|s| s.conditions).unwrap_or_default().iter().any(|c| c.type_ == "Established" && c.status == "True"))
        })
        .await?;
    }
    println!("  {} 个 CRD 已生效", CRDS.len());
    if crds_only {
        return Ok(());
    }

    println!("部署内核（镜像 {image}）");
    let manifest = KERNEL_MANIFEST.replace("KERNEL_IMAGE", image);
    for d in docs(&manifest)? {
        println!("  {}", apply(client, &d).await?);
    }
    let deploys: Api<Deployment> = Api::namespaced(client.clone(), "fuheng-system");
    wait_until("内核就绪", Duration::from_secs(120), || async {
        let d = deploys.get("fuheng-kernel").await?;
        let st = d.status.unwrap_or_default();
        Ok(d.metadata.generation.is_some()
            && st.observed_generation == d.metadata.generation
            && st.updated_replicas.unwrap_or(0) >= 1
            && st.available_replicas.unwrap_or(0) >= 1
            && st.replicas.unwrap_or(0) == 1)
    })
    .await
    .context("内核未能就绪，可用 kubectl -n fuheng-system describe pod 查看原因")?;
    println!("安装完成，用时 {:.1} 秒", start.elapsed().as_secs_f32());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifests_parse_and_are_known() {
        for (_, text) in CRDS {
            let d = docs(text).unwrap();
            assert_eq!(d.len(), 1);
            resource_of(d[0]["apiVersion"].as_str().unwrap(), d[0]["kind"].as_str().unwrap()).unwrap();
        }
        let k = docs(KERNEL_MANIFEST).unwrap();
        assert_eq!(k.len(), 5);
        for d in &k {
            resource_of(d["apiVersion"].as_str().unwrap(), d["kind"].as_str().unwrap()).unwrap();
        }
        assert!(KERNEL_MANIFEST.contains("image: KERNEL_IMAGE"));
    }
}
