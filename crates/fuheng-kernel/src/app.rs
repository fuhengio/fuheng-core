// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! App：按描述创建 Deployment 和 Service，再把实际状态写回 status。
//! 工作负载通过属主引用挂在 App 下，删除 App 时由 K8s 级联清理。

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use fuheng_api::{App, AppStatus, KERNEL_MANAGER, Phase, labels};
use k8s_openapi::api::{
    apps::v1::Deployment,
    core::v1::{Pod, Secret, Service},
};
use kube::{
    Resource, ResourceExt,
    api::{Api, DeleteParams, ListParams, ObjectMeta, Patch, PatchParams},
    runtime::controller::Action,
};

use crate::{
    common::{Ctx, Error, is_not_found, write_status},
    deps::{self, Resolved, env_secret_name},
    status, workload,
};

pub async fn reconcile(app: Arc<App>, ctx: Arc<Ctx>) -> Result<Action, Error> {
    let ns = app.namespace().unwrap_or_default();
    let name = app.name_any();
    let apply = PatchParams::apply(KERNEL_MANAGER).force();
    let hold = |phase: Phase, msg: String| AppStatus {
        phase,
        message: Some(msg),
        observed_generation: app.metadata.generation,
        // 保留上一版的副本信息：等待期间旧版本可能仍在运行
        ready_replicas: app.status.as_ref().map(|s| s.ready_replicas).unwrap_or_default(),
        desired_replicas: app.status.as_ref().map(|s| s.desired_replicas).unwrap_or_default(),
        endpoints: app.status.as_ref().map(|s| s.endpoints.clone()).unwrap_or_default(),
    };

    // 描述合法但做不到的写法、未就绪的依赖：都不动已有的工作负载，让上一版继续运行
    if let Err(workload::Unsupported(msg)) = workload::check_supported(&app) {
        write_status(&ctx.client, app.as_ref(), app.status.as_ref(), &hold(Phase::Unsupported, msg)).await?;
        return Ok(Action::await_change());
    }
    let inj = match deps::resolve(&ctx.client, &app).await? {
        Resolved::Ready(inj) => inj,
        Resolved::Waiting(msg) => {
            write_status(&ctx.client, app.as_ref(), app.status.as_ref(), &hold(Phase::Progressing, msg)).await?;
            return Ok(Action::requeue(Duration::from_secs(3)));
        }
        Resolved::Unsupported(msg) => {
            write_status(&ctx.client, app.as_ref(), app.status.as_ref(), &hold(Phase::Unsupported, msg)).await?;
            return Ok(Action::await_change());
        }
    };
    let desired = match workload::build(&app, &inj) {
        Ok(d) => d,
        Err(workload::Unsupported(msg)) => {
            write_status(&ctx.client, app.as_ref(), app.status.as_ref(), &hold(Phase::Unsupported, msg)).await?;
            return Ok(Action::await_change());
        }
    };

    if !inj.values.is_empty() {
        let secret = Secret {
            metadata: ObjectMeta {
                name: Some(env_secret_name(&name)),
                namespace: Some(ns.clone()),
                labels: Some(BTreeMap::from([(labels::MANAGED_BY.into(), KERNEL_MANAGER.into()), (labels::APP.into(), name.clone())])),
                owner_references: app.controller_owner_ref(&()).map(|o| vec![o]),
                ..Default::default()
            },
            string_data: Some(inj.values.clone()),
            type_: Some("Opaque".into()),
            ..Default::default()
        };
        Api::<Secret>::namespaced(ctx.client.clone(), &ns).patch(&env_secret_name(&name), &apply, &Patch::Apply(&secret)).await?;
    }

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
    write_status(&ctx.client, app.as_ref(), app.status.as_ref(), &st).await?;

    // 属主引用让 Deployment 的变化自动触发协调；Pod 的等待原因、依赖的变化不会，所以定期重查。
    // 运行中也每分钟看一次依赖：凭证轮换后要把新值注入进去
    Ok(match phase {
        Phase::Running => Action::requeue(Duration::from_secs(60)),
        Phase::Failed => Action::requeue(Duration::from_secs(15)),
        _ => Action::requeue(Duration::from_secs(3)),
    })
}
