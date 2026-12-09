// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! fuheng install：安装契约 CRD 和内核。CRD 与部署清单在编译时打包进命令行。

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use k8s_openapi::{api::apps::v1::Deployment, apiextensions_apiserver::pkg::apis::apiextensions::v1::CustomResourceDefinition};
use kube::{
    Client,
    api::{Api, ApiResource, DynamicObject, GroupVersionKind, Patch, PatchParams},
};
use serde::Deserialize;
use serde_json::Value;

pub const DEFAULT_IMAGE: &str = concat!("fuheng/kernel:", env!("CARGO_PKG_VERSION"));
pub const DEFAULT_PG_IMAGE: &str = concat!("fuheng/pg-hosted:", env!("CARGO_PKG_VERSION"));
pub const DEFAULT_GATEWAY_IMAGE: &str = concat!("fuheng/gateway:", env!("CARGO_PKG_VERSION"));
pub const DEFAULT_KV_IMAGE: &str = concat!("fuheng/kv-hosted:", env!("CARGO_PKG_VERSION"));
pub const DEFAULT_KV_GARNET_IMAGE: &str = concat!("fuheng/kv-garnet:", env!("CARGO_PKG_VERSION"));
/// 可选的缓存能力包（data.kv/redis）
pub const KV_PROVIDERS: &[&str] = &["kv-hosted", "kv-garnet"];

pub struct Images {
    pub kernel: String,
    pub pg: String,
    /// 缓存能力包的镜像；None 时用所选能力包的默认镜像
    pub kv: Option<String>,
    pub gateway: String,
    /// 平台分配子域名用的基础域名
    pub base_domain: String,
    /// 新建缓存实例默认用哪个能力包（已有实例仍由创建它的能力包管理）
    pub kv_provider: String,
    pub acme: AcmeArgs,
}

/// 公网域名自动证书的设置；各项为 None 时沿用集群里已有的值
#[derive(Default)]
pub struct AcmeArgs {
    pub directory: Option<String>,
    pub email: Option<String>,
    pub ca_cert: Option<String>,
}

/// fuheng-config 里的 ACME 设置：命令行给了就用命令行的，没给就沿用已有的；目录写 off 时全部清除
fn acme_settings(args: &AcmeArgs, existing: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let dir = match args.directory.as_deref().map(str::trim) {
        Some("off") => return out,
        Some("letsencrypt") => Some("https://acme-v02.api.letsencrypt.org/directory".to_string()),
        Some("letsencrypt-staging") => Some("https://acme-staging-v02.api.letsencrypt.org/directory".to_string()),
        Some(d) => Some(d.to_string()),
        None => existing.get("acmeDirectory").cloned(),
    };
    let Some(dir) = dir.filter(|d| !d.is_empty()) else { return out };
    out.insert("acmeDirectory".into(), dir);
    for (key, given) in [("acmeEmail", &args.email), ("acmeCaCert", &args.ca_cert)] {
        if let Some(v) = given.clone().or_else(|| existing.get(key).cloned()).filter(|v| !v.trim().is_empty()) {
            out.insert(key.into(), v);
        }
    }
    out
}

/// 契约 CRD，来自 contract/crds（scripts/sync-contract.sh 同步）
const CRDS: &[(&str, &str)] = &[
    ("agents", include_str!("../../../contract/crds/agents.fuheng.dev.yaml")),
    ("apps", include_str!("../../../contract/crds/apps.fuheng.dev.yaml")),
    ("credentials", include_str!("../../../contract/crds/credentials.fuheng.dev.yaml")),
    ("data", include_str!("../../../contract/crds/data.fuheng.dev.yaml")),
    ("jobs", include_str!("../../../contract/crds/jobs.fuheng.dev.yaml")),
    ("models", include_str!("../../../contract/crds/models.fuheng.dev.yaml")),
    ("plans", include_str!("../../../contract/crds/plans.fuheng.dev.yaml")),
    ("policies", include_str!("../../../contract/crds/policies.fuheng.dev.yaml")),
    ("routes", include_str!("../../../contract/crds/routes.fuheng.dev.yaml")),
];
const CONTRACT_REF: &str = include_str!("../../../contract/CONTRACT_REF");
const KERNEL_MANIFEST: &str = include_str!("../../../deploy/kernel.yaml");
const GATEWAY_MANIFEST: &str = include_str!("../../../deploy/gateway.yaml");
/// 准入策略：谁能提交、谁能批准、谁能直接写对象（契约 planrequest Q1～Q5）
const ADMISSION_MANIFEST: &str = include_str!("../../../deploy/admission.yaml");
/// 参考能力包：(名称, 清单, 镜像占位符)。每个包用自己的字段管理者写入，
/// 这样各包往共用的登记表 ConfigMap 里写各自的键时互不覆盖
const PACKAGES: &[(&str, &str, &str)] = &[
    ("pg-hosted", include_str!("../../../deploy/packages/pg-hosted.yaml"), "PG_HOSTED_IMAGE"),
    ("kv-hosted", include_str!("../../../deploy/packages/kv-hosted.yaml"), "KV_HOSTED_IMAGE"),
    ("kv-garnet", include_str!("../../../deploy/packages/kv-garnet.yaml"), "KV_GARNET_IMAGE"),
];

/// 要安装的能力包与镜像：PostgreSQL 一个，缓存只装所选的那个（之前装过的另一个保持不动，
/// 它建的实例继续由它管理）
fn chosen_packages(images: &Images) -> Result<Vec<(&'static str, &'static str, &'static str, String)>> {
    if !KV_PROVIDERS.contains(&images.kv_provider.as_str()) {
        bail!("不认识的缓存能力包 {}，可选：{}", images.kv_provider, KV_PROVIDERS.join("、"));
    }
    Ok(PACKAGES
        .iter()
        .filter(|(name, ..)| *name == "pg-hosted" || *name == images.kv_provider)
        .map(|(name, text, placeholder)| {
            let image = match *name {
                "pg-hosted" => images.pg.clone(),
                "kv-hosted" => images.kv.clone().unwrap_or_else(|| DEFAULT_KV_IMAGE.into()),
                _ => images.kv.clone().unwrap_or_else(|| DEFAULT_KV_GARNET_IMAGE.into()),
            };
            (*name, *text, *placeholder, image)
        })
        .collect())
}

/// 各能力新建实例时默认用的能力包，写进登记表
fn defaults(images: &Images) -> Value {
    serde_json::json!({ "apiVersion": "v1", "kind": "ConfigMap",
        "metadata": { "name": "fuheng-providers", "namespace": "fuheng-system" },
        "data": { "data.relational.postgres": "pg-hosted", "data.kv.redis": images.kv_provider } })
}

/// 清单里出现的资源种类：(apiVersion, kind) → (复数, 是否属于命名空间)
fn resource_of(api_version: &str, kind: &str) -> Result<(ApiResource, bool)> {
    let (plural, namespaced) = match kind {
        "Namespace" => ("namespaces", false),
        "ServiceAccount" => ("serviceaccounts", true),
        "ClusterRole" => ("clusterroles", false),
        "ClusterRoleBinding" => ("clusterrolebindings", false),
        "Role" => ("roles", true),
        "RoleBinding" => ("rolebindings", true),
        "Deployment" => ("deployments", true),
        "Service" => ("services", true),
        "ConfigMap" => ("configmaps", true),
        "PersistentVolumeClaim" => ("persistentvolumeclaims", true),
        "NetworkPolicy" => ("networkpolicies", true),
        "ValidatingAdmissionPolicy" => ("validatingadmissionpolicies", false),
        "ValidatingAdmissionPolicyBinding" => ("validatingadmissionpolicybindings", false),
        "MutatingAdmissionPolicy" => ("mutatingadmissionpolicies", false),
        "MutatingAdmissionPolicyBinding" => ("mutatingadmissionpolicybindings", false),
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

async fn apply(client: &Client, doc: &Value, manager: &str) -> Result<String> {
    let api_version = doc["apiVersion"].as_str().unwrap_or_default();
    let kind = doc["kind"].as_str().unwrap_or_default();
    let name = doc["metadata"]["name"].as_str().unwrap_or_default();
    let (ar, namespaced) = resource_of(api_version, kind)?;
    let api: Api<DynamicObject> = if namespaced {
        Api::namespaced_with(client.clone(), doc["metadata"]["namespace"].as_str().unwrap_or("default"), &ar)
    } else {
        Api::all_with(client.clone(), &ar)
    };
    api.patch(name, &PatchParams::apply(manager).force(), &Patch::Apply(doc)).await.with_context(|| format!("安装 {kind} {name} 失败"))?;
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

/// 已经装在集群里的能力包当前用的镜像；没装返回 None
async fn installed_image(client: &Client, name: &str) -> Result<Option<String>> {
    let deploys: Api<Deployment> = Api::namespaced(client.clone(), "fuheng-system");
    let Some(d) = deploys.get_opt(name).await? else {
        return Ok(None);
    };
    let v = serde_json::to_value(&d)?;
    Ok(v.pointer("/spec/template/spec/containers/0/image").and_then(|i| i.as_str()).map(String::from))
}

async fn wait_deployment(client: &Client, name: &str) -> Result<()> {
    let deploys: Api<Deployment> = Api::namespaced(client.clone(), "fuheng-system");
    wait_until(&format!(" {name} 就绪"), Duration::from_secs(120), || async {
        let d = deploys.get(name).await?;
        let st = d.status.unwrap_or_default();
        Ok(d.metadata.generation.is_some()
            && st.observed_generation == d.metadata.generation
            && st.updated_replicas.unwrap_or(0) >= 1
            && st.available_replicas.unwrap_or(0) >= 1
            && st.replicas.unwrap_or(0) == 1)
    })
    .await
    .with_context(|| format!("{name} 未能就绪，可用 kubectl -n fuheng-system describe pod 查看原因"))
}

pub async fn install(client: &Client, images: &Images, crds_only: bool, no_packages: bool) -> Result<()> {
    let start = Instant::now();
    println!("安装契约 CRD（契约版本 {}）", CONTRACT_REF.trim().get(..7).unwrap_or("未知"));
    let crd_api: Api<CustomResourceDefinition> = Api::all(client.clone());
    for (plural, text) in CRDS {
        for d in docs(text)? {
            apply(client, &d, "fuheng-install").await?;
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

    println!("部署内核（镜像 {}）", images.kernel);
    let manifest = KERNEL_MANIFEST.replace("KERNEL_IMAGE", &images.kernel);
    for d in docs(&manifest)? {
        println!("  {}", apply(client, &d, "fuheng-install").await?);
    }
    wait_deployment(client, "fuheng-kernel").await?;
    let existing = Api::<k8s_openapi::api::core::v1::ConfigMap>::namespaced(client.clone(), "fuheng-system")
        .get_opt("fuheng-config")
        .await?
        .and_then(|c| c.data)
        .unwrap_or_default();
    let mut data = acme_settings(&images.acme, &existing);
    let acme_note = match data.get("acmeDirectory") {
        Some(d) => format!("；公网域名的证书向 {d} 申请"),
        None => "；未配置公共证书机构，证书由平台签发".into(),
    };
    data.insert("baseDomain".into(), images.base_domain.clone());
    let cfg = serde_json::json!({ "apiVersion": "v1", "kind": "ConfigMap",
        "metadata": { "name": "fuheng-config", "namespace": "fuheng-system" }, "data": data });
    println!("  {}（基础域名 {}{acme_note}）", apply(client, &cfg, "fuheng-install").await?, images.base_domain);
    println!("部署入口网关（镜像 {}）", images.gateway);
    for d in docs(&GATEWAY_MANIFEST.replace("GATEWAY_IMAGE", &images.gateway))? {
        println!("  {}", apply(client, &d, "fuheng-install").await?);
    }
    wait_deployment(client, "fuheng-gateway").await?;
    println!("安装准入策略");
    for d in docs(ADMISSION_MANIFEST)? {
        println!("  {}", apply(client, &d, "fuheng-install").await?);
    }
    if !no_packages {
        let chosen = chosen_packages(images)?;
        let mut packages = Vec::new();
        for (name, text, placeholder) in PACKAGES {
            if let Some((.., image)) = chosen.iter().find(|(n, ..)| n == name) {
                packages.push((*name, *text, *placeholder, image.clone()));
            } else if let Some(image) = installed_image(client, name).await? {
                // 之前装过、这次没选的能力包：镜像不动，清单照新版更新（权限、网络策略标签等），
                // 否则它管理的实例会因为清单过时而调不通或失去保护
                packages.push((*name, *text, *placeholder, image));
            }
        }
        for (name, text, placeholder, image) in packages {
            println!("安装参考能力包 {name}（镜像 {image}）");
            for d in docs(&text.replace(placeholder, &image))? {
                println!("  {}", apply(client, &d, &format!("fuheng-install-{name}")).await?);
            }
            wait_deployment(client, name).await?;
        }
        apply(client, &defaults(images), "fuheng-install-defaults").await?;
        println!("新建缓存实例默认用 {}（已有实例仍由创建它的能力包管理）", images.kv_provider);
    }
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
        assert_eq!(k.len(), 12);
        for d in &k {
            resource_of(d["apiVersion"].as_str().unwrap(), d["kind"].as_str().unwrap()).unwrap();
        }
        assert!(KERNEL_MANIFEST.contains("image: KERNEL_IMAGE"));
        assert!(GATEWAY_MANIFEST.contains("image: GATEWAY_IMAGE"));
        for d in docs(GATEWAY_MANIFEST).unwrap().iter().chain(docs(ADMISSION_MANIFEST).unwrap().iter()) {
            resource_of(d["apiVersion"].as_str().unwrap(), d["kind"].as_str().unwrap()).unwrap();
        }
        for (name, text, placeholder) in PACKAGES {
            assert!(text.contains(&format!("image: {placeholder}")), "{name} 的清单缺少镜像占位符");
            let d = docs(text).unwrap();
            for d in &d {
                resource_of(d["apiVersion"].as_str().unwrap(), d["kind"].as_str().unwrap()).unwrap();
            }
            assert!(
                d.iter().any(|d| d["kind"] == "ConfigMap"
                    && d["metadata"]["name"] == "fuheng-providers"
                    && d["data"].as_object().is_some_and(|m| m.len() == 1 && m.contains_key(&format!("providers.{name}")))),
                "{name} 应当只在登记表里登记自己的地址（providers.{name}）"
            );
        }
    }

    fn images(kv_provider: &str) -> Images {
        Images {
            kernel: "k".into(),
            pg: "pg".into(),
            kv: None,
            gateway: "g".into(),
            base_domain: "fuheng.local".into(),
            kv_provider: kv_provider.into(),
            acme: AcmeArgs::default(),
        }
    }

    #[test]
    fn acme_settings_kept_unless_changed() {
        let none = AcmeArgs::default();
        let had =
            BTreeMap::from([("acmeDirectory".to_string(), "https://x/dir".to_string()), ("acmeEmail".to_string(), "a@b".to_string())]);
        assert_eq!(acme_settings(&none, &had), had, "重装不带参数时沿用");
        let off = AcmeArgs { directory: Some("off".into()), ..Default::default() };
        assert!(acme_settings(&off, &had).is_empty());
        let le = AcmeArgs { directory: Some("letsencrypt".into()), ..Default::default() };
        assert_eq!(acme_settings(&le, &BTreeMap::new())["acmeDirectory"], "https://acme-v02.api.letsencrypt.org/directory");
        assert!(acme_settings(&none, &BTreeMap::new()).is_empty());
    }

    #[test]
    fn only_the_chosen_cache_package_is_installed() {
        let names = |p: &str| chosen_packages(&images(p)).unwrap().into_iter().map(|(n, .., i)| (n, i)).collect::<Vec<_>>();
        assert_eq!(names("kv-hosted"), [("pg-hosted", "pg".to_string()), ("kv-hosted", DEFAULT_KV_IMAGE.to_string())]);
        assert_eq!(names("kv-garnet"), [("pg-hosted", "pg".to_string()), ("kv-garnet", DEFAULT_KV_GARNET_IMAGE.to_string())]);
        assert!(chosen_packages(&images("memcached")).is_err());
        assert_eq!(defaults(&images("kv-garnet"))["data"]["data.kv.redis"], "kv-garnet");
    }
}
