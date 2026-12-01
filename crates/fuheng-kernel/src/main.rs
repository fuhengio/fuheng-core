// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 符衡内核控制器。
//!
//! 迭代 1 只协调 App：按描述创建 Deployment 和 Service，再把实际状态写回 App 的 status。
//! 工作负载通过属主引用挂在 App 下，删除 App 时由 K8s 级联清理。

mod status;
mod workload;

use std::{sync::Arc, time::Duration};

use fuheng_api::{App, AppPhase, AppStatus, KERNEL_MANAGER};
use futures::StreamExt;
use k8s_openapi::api::{
    apps::v1::Deployment,
    core::v1::{Pod, Service},
};
use kube::{
    Client, ResourceExt,
    api::{Api, DeleteParams, ListParams, Patch, PatchParams},
    runtime::{Controller, controller::Action, watcher},
};
use serde_json::json;
use tracing::{info, warn};

#[derive(thiserror::Error, Debug)]
enum Error {
    #[error("K8s 调用失败：{0}")]
    Kube(#[from] kube::Error),
}

struct Ctx {
    client: Client,
}

fn is_not_found(e: &kube::Error) -> bool {
    matches!(e, kube::Error::Api(s) if s.code == 404)
}

async fn reconcile(app: Arc<App>, ctx: Arc<Ctx>) -> Result<Action, Error> {
    let ns = app.namespace().unwrap_or_default();
    let name = app.name_any();
    let apply = PatchParams::apply(KERNEL_MANAGER).force();

    let desired = match workload::build(&app) {
        Ok(d) => d,
        Err(workload::Unsupported(msg)) => {
            // 不动已有的工作负载：描述改成不支持的写法时，保持上一版继续运行
            let st = AppStatus {
                phase: AppPhase::Unsupported,
                message: Some(msg),
                observed_generation: app.metadata.generation,
                ..Default::default()
            };
            write_status(&ctx.client, &app, st).await?;
            return Ok(Action::await_change());
        }
    };

    let deploys: Api<Deployment> = Api::namespaced(ctx.client.clone(), &ns);
    let applied = deploys.patch(&name, &apply, &Patch::Apply(&desired.deployment)).await?;

    let svcs: Api<Service> = Api::namespaced(ctx.client.clone(), &ns);
    match &desired.service {
        Some(svc) => {
            svcs.patch(&name, &apply, &Patch::Apply(svc)).await?;
        }
        None => {
            // 端口被删光时，清掉此前由本 App 创建的 Service
            if let Some(old) = svcs.get_opt(&name).await?
                && old.owner_references().iter().any(|o| Some(&o.uid) == app.metadata.uid.as_ref())
            {
                match svcs.delete(&name, &DeleteParams::default()).await {
                    Ok(_) => {}
                    Err(e) if is_not_found(&e) => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
    }

    let pods: Api<Pod> = Api::namespaced(ctx.client.clone(), &ns);
    let sel = workload::selector(&app).into_iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(",");
    let pod_list = pods.list(&ListParams::default().labels(&sel)).await?;
    let obs = status::observe(desired.replicas, &applied, &pod_list.items);

    let st = AppStatus {
        phase: obs.phase,
        message: obs.message,
        ready_replicas: obs.ready,
        desired_replicas: desired.replicas,
        endpoints: desired.endpoints,
        observed_generation: app.metadata.generation,
    };
    let phase = st.phase;
    write_status(&ctx.client, &app, st).await?;

    // 属主引用让 Deployment 的变化自动触发协调；Pod 的等待原因不会，所以未就绪时短间隔重查
    Ok(match phase {
        AppPhase::Running => Action::requeue(Duration::from_secs(300)),
        AppPhase::Failed => Action::requeue(Duration::from_secs(15)),
        _ => Action::requeue(Duration::from_secs(3)),
    })
}

/// 状态没变就不写，避免"写状态 → 触发监听 → 再协调"的空转
async fn write_status(client: &Client, app: &App, st: AppStatus) -> Result<(), Error> {
    if app.status.as_ref() == Some(&st) {
        return Ok(());
    }
    let ns = app.namespace().unwrap_or_default();
    let name = app.name_any();
    let apps: Api<App> = Api::namespaced(client.clone(), &ns);
    // 用服务端应用写状态：本次没给出的字段（如已消失的 message）会被一并移除
    let body = json!({ "apiVersion": fuheng_api::API_VERSION, "kind": "App", "status": st });
    match apps.patch_status(&name, &PatchParams::apply(KERNEL_MANAGER).force(), &Patch::Apply(&body)).await {
        Ok(_) => {
            info!(app = %format!("{ns}/{name}"), phase = %st.phase, "状态已更新");
            Ok(())
        }
        // 协调期间 App 被删除：无事可做，工作负载由级联删除清理
        Err(e) if is_not_found(&e) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn on_error(app: Arc<App>, err: &Error, _ctx: Arc<Ctx>) -> Action {
    warn!(app = %format!("{}/{}", app.namespace().unwrap_or_default(), app.name_any()), error = %err, "协调失败，稍后重试");
    Action::requeue(Duration::from_secs(5))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,kube=warn".into()))
        .with_target(false)
        .init();

    let client = Client::try_default().await?;
    info!(version = env!("CARGO_PKG_VERSION"), "符衡内核已启动");

    Controller::new(Api::<App>::all(client.clone()), watcher::Config::default())
        .owns(
            Api::<Deployment>::all(client.clone()),
            watcher::Config::default().labels(&format!("{}={KERNEL_MANAGER}", fuheng_api::labels::MANAGED_BY)),
        )
        .owns(
            Api::<Service>::all(client.clone()),
            watcher::Config::default().labels(&format!("{}={KERNEL_MANAGER}", fuheng_api::labels::MANAGED_BY)),
        )
        .shutdown_on_signal()
        .run(reconcile, on_error, Arc::new(Ctx { client }))
        .for_each(|res| async move {
            if let Err(e) = res {
                // 对象已不存在等情况会出现在这里，属正常
                tracing::debug!(error = %e, "协调队列");
            }
        })
        .await;
    info!("符衡内核已退出");
    Ok(())
}
