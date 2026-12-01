// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0
//
// S2 摸底：最小的 App 控制器。
// 监听 fuheng.dev/v0 的 App 资源；来源为镜像（source.type = image）时，
// 用服务端应用（server-side apply）创建或更新同名的 Deployment 和 Service，
// 并把运行状态写回 App 的 status。只覆盖摸底需要的字段。

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use futures::StreamExt;
use k8s_openapi::api::{
    apps::v1::{Deployment, DeploymentSpec},
    core::v1::{Container, ContainerPort, EnvVar, PodSpec, PodTemplateSpec, Service, ServicePort, ServiceSpec},
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta, OwnerReference};
use kube::{
    api::{Api, Patch, PatchParams},
    runtime::{controller::Action, watcher, Controller},
    Client, CustomResource, Resource, ResourceExt,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

const MANAGER: &str = "fuheng-kernel";

#[derive(CustomResource, Deserialize, Serialize, Clone, Debug, JsonSchema)]
#[kube(group = "fuheng.dev", version = "v0", kind = "App", namespaced, status = "AppStatus")]
pub struct AppSpec {
    pub source: Source,
    #[serde(default)]
    pub ports: Vec<Port>,
    pub replicas: Option<Range>,
    #[serde(default)]
    pub env: Vec<Env>,
}

#[derive(Deserialize, Serialize, Clone, Debug, JsonSchema)]
pub struct Source {
    #[serde(rename = "type")]
    pub kind: String,
    pub image: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug, JsonSchema)]
pub struct Port {
    pub name: String,
    pub port: i32,
}

#[derive(Deserialize, Serialize, Clone, Debug, JsonSchema)]
pub struct Range {
    pub min: i32,
    pub max: i32,
}

#[derive(Deserialize, Serialize, Clone, Debug, JsonSchema)]
pub struct Env {
    pub name: String,
    pub value: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default, JsonSchema)]
pub struct AppStatus {
    pub phase: String,
    pub message: Option<String>,
    #[serde(rename = "readyReplicas")]
    pub ready_replicas: i32,
}

#[derive(thiserror::Error, Debug)]
enum Error {
    #[error("Kubernetes 调用失败: {0}")]
    Kube(#[from] kube::Error),
}

struct Ctx {
    client: Client,
}

fn owner(app: &App) -> OwnerReference {
    app.controller_owner_ref(&()).expect("App 必须有 uid")
}

fn labels(app: &App) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("app.kubernetes.io/name".into(), app.name_any()),
        ("app.kubernetes.io/managed-by".into(), MANAGER.into()),
    ])
}

async fn reconcile(app: Arc<App>, ctx: Arc<Ctx>) -> Result<Action, Error> {
    let ns = app.namespace().unwrap_or_default();
    let name = app.name_any();
    let apps: Api<App> = Api::namespaced(ctx.client.clone(), &ns);
    let pp = PatchParams::apply(MANAGER).force();

    // 只处理镜像来源；其他来源在摸底里标记为不支持
    let image = match (&app.spec.source.kind[..], &app.spec.source.image) {
        ("image", Some(img)) => img.clone(),
        _ => {
            let st = json!({"status": {"phase": "Unsupported", "message": "摸底版只支持镜像来源", "readyReplicas": 0}});
            apps.patch_status(&name, &pp, &Patch::Merge(&st)).await?;
            return Ok(Action::await_change());
        }
    };

    let lbl = labels(&app);
    let replicas = app.spec.replicas.as_ref().map(|r| r.min).unwrap_or(1);
    let ports: Vec<ContainerPort> = app
        .spec
        .ports
        .iter()
        .map(|p| ContainerPort { name: Some(p.name.clone()), container_port: p.port, ..Default::default() })
        .collect();
    let mut env: Vec<EnvVar> = app
        .spec
        .env
        .iter()
        .filter_map(|e| e.value.as_ref().map(|v| EnvVar { name: e.name.clone(), value: Some(v.clone()), ..Default::default() }))
        .collect();
    if let Some(first) = app.spec.ports.first() {
        env.push(EnvVar { name: "PORT".into(), value: Some(first.port.to_string()), ..Default::default() });
    }

    let deploy = Deployment {
        metadata: ObjectMeta {
            name: Some(name.clone()),
            namespace: Some(ns.clone()),
            labels: Some(lbl.clone()),
            owner_references: Some(vec![owner(&app)]),
            ..Default::default()
        },
        spec: DeploymentSpec {
            replicas: Some(replicas),
            selector: LabelSelector { match_labels: Some(lbl.clone()), ..Default::default() },
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta { labels: Some(lbl.clone()), ..Default::default() }),
                spec: Some(PodSpec {
                    containers: vec![Container {
                        name: "app".into(),
                        image: Some(image),
                        ports: Some(ports),
                        env: Some(env),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
            },
            ..Default::default()
        },
        ..Default::default()
    };
    let deploys: Api<Deployment> = Api::namespaced(ctx.client.clone(), &ns);
    let applied = deploys.patch(&name, &pp, &Patch::Apply(&deploy)).await?;

    if !app.spec.ports.is_empty() {
        let svc = Service {
            metadata: ObjectMeta {
                name: Some(name.clone()),
                namespace: Some(ns.clone()),
                labels: Some(lbl.clone()),
                owner_references: Some(vec![owner(&app)]),
                ..Default::default()
            },
            spec: Some(ServiceSpec {
                selector: Some(lbl.clone()),
                ports: Some(
                    app.spec
                        .ports
                        .iter()
                        .map(|p| ServicePort { name: Some(p.name.clone()), port: p.port, ..Default::default() })
                        .collect(),
                ),
                ..Default::default()
            }),
            ..Default::default()
        };
        let svcs: Api<Service> = Api::namespaced(ctx.client.clone(), &ns);
        svcs.patch(&name, &pp, &Patch::Apply(&svc)).await?;
    }

    let ready = applied.status.as_ref().and_then(|s| s.ready_replicas).unwrap_or(0);
    let phase = if ready >= replicas { "Running" } else { "Progressing" };
    let st = json!({"status": {"phase": phase, "readyReplicas": ready, "message": null}});
    apps.patch_status(&name, &PatchParams::default(), &Patch::Merge(&st)).await?;

    // 未就绪时短间隔重查，就绪后长间隔
    Ok(if phase == "Running" { Action::requeue(Duration::from_secs(300)) } else { Action::requeue(Duration::from_secs(2)) })
}

fn on_error(_app: Arc<App>, err: &Error, _ctx: Arc<Ctx>) -> Action {
    eprintln!("协调失败: {err}");
    Action::requeue(Duration::from_secs(5))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let client = Client::try_default().await?;
    let apps: Api<App> = Api::all(client.clone());
    let deploys: Api<Deployment> = Api::all(client.clone());
    let svcs: Api<Service> = Api::all(client.clone());
    eprintln!("fuheng 摸底控制器已启动");

    Controller::new(apps, watcher::Config::default())
        .owns(deploys, watcher::Config::default())
        .owns(svcs, watcher::Config::default())
        .shutdown_on_signal()
        .run(reconcile, on_error, Arc::new(Ctx { client }))
        .for_each(|res| async move {
            match res {
                Ok((obj, _)) => eprintln!("已协调: {}/{}", obj.namespace.unwrap_or_default(), obj.name),
                Err(e) => eprintln!("协调错误: {e}"),
            }
        })
        .await;
    Ok(())
}
