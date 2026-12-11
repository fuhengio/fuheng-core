// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! App：按描述创建 Deployment 和 Service，再把实际状态写回 status。
//! 工作负载通过属主引用挂在 App 下，删除 App 时由 K8s 级联清理。

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use fuheng_api::{App, AppStatus, KERNEL_MANAGER, Phase, labels};
use k8s_openapi::api::{
    apps::v1::{Deployment, ReplicaSet},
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
    image, recover, status, workload,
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
        images: app.status.as_ref().map(|s| s.images.clone()).unwrap_or_default(),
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
    // 只写标签的镜像按运行过的摘要固定（KN-18）：标签被重新指向也不影响已经运行过的版本
    let images = app.status.as_ref().map(|s| s.images.clone()).unwrap_or_default();
    let mut pinned_app = app.as_ref().clone();
    let rendered = app.spec.source.image.as_deref().map(|i| image::pinned(i, &images));
    pinned_app.spec.source.image = rendered.clone();
    let mut desired = match workload::build(&pinned_app, &inj) {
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
    // 规则层自愈 recover.replenish_replica：副本数被绕过计划改少时，在频率上限内补回；超限就保持现状、转人工
    let now = k8s_openapi::jiff::Timestamp::now().as_second();
    let range = recover::range_of(&app);
    let mut note: Option<String> = None;
    let mut replenish = None;
    let current = deploys.get_opt(&name).await?.and_then(|d| d.spec.replicas);
    if let Some(cur) = current {
        match recover::replenish_admit(&ctx.client, &app, cur, desired.replicas, now).await {
            Ok(true) => replenish = Some((recover::snapshot(&ctx.client, &app).await?, cur)),
            Ok(false) => {}
            Err(why) => {
                note = why;
                desired.deployment.spec.replicas = Some(cur);
            }
        }
    }
    let applied = deploys.patch(&name, &apply, &Patch::Apply(&desired.deployment)).await?;
    if let Some((before, cur)) = replenish {
        note = recover::replenish_done(&ctx.client, &app, &before, cur, desired.replicas, range, now).await?;
    }

    let svcs: Api<Service> = Api::namespaced(ctx.client.clone(), &ns);
    let mut aliased = false;
    match &desired.service {
        Some(svc) => {
            let mut svc = svc.clone();
            aliased = keep_routed_ports(&ctx, &ns, &name, &svcs, &mut svc).await?;
            svcs.patch(&name, &apply, &Patch::Apply(&svc)).await?;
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
    let current = current_template(&ctx, &ns, &sel, &applied).await?;
    let obs = status::observe(desired.replicas, &applied, &pod_list.items, current.as_deref());
    // 这一版运行成功：记下它实际的摘要，以后按摘要固定
    let mut images = images;
    if obs.phase == Phase::Running
        && let (Some(spec_image), Some(rendered)) = (app.spec.source.image.as_deref(), rendered.as_deref())
        && let Some(d) = image::observed_digest(rendered, &pod_list.items)
    {
        images = image::record(&images, spec_image, &d, &k8s_openapi::jiff::Timestamp::now().to_string());
    }
    // 规则层自愈 recover.restart：就绪过、之后一直未就绪的副本
    if note.is_none() {
        note = recover::restart(&ctx.client, &app, &applied, &pod_list.items, range, now).await?;
    }

    let st = AppStatus {
        phase: obs.phase,
        message: note.or(obs.message),
        ready_replicas: obs.ready,
        desired_replicas: desired.replicas,
        endpoints: desired.endpoints,
        observed_generation: app.metadata.generation,
        images,
    };
    let phase = st.phase;
    write_status(&ctx.client, app.as_ref(), app.status.as_ref(), &st).await?;

    // 属主引用让 Deployment 的变化自动触发协调；Pod 的等待原因、依赖的变化不会，所以定期重查。
    // 运行中也每分钟看一次依赖：凭证轮换后要把新值注入进去
    Ok(match phase {
        // 还留着旧端口别名：入口切到新端口后尽快去掉
        _ if aliased => Action::requeue(Duration::from_secs(3)),
        Phase::Running => Action::requeue(Duration::from_secs(60)),
        Phase::Failed => Action::requeue(Duration::from_secs(15)),
        _ => Action::requeue(Duration::from_secs(3)),
    })
}

/// 端口号变了而入口还指着旧端口号时，Service 暂时保留旧端口号（名为 was-<旧端口>，同样指向容器端口名），
/// 否则在入口切到新端口之前，打到旧端口的请求会落空。入口不再引用后下一次协调即去掉。
/// 返回是否保留了别名。
async fn keep_routed_ports(ctx: &Ctx, ns: &str, name: &str, svcs: &Api<Service>, svc: &mut Service) -> Result<bool, Error> {
    let Some(cur) = svcs.get_opt(name).await? else { return Ok(false) };
    let service = format!("{name}.{ns}.svc");
    let routes = Api::<fuheng_api::Route>::namespaced(ctx.client.clone(), ns).list(&ListParams::default()).await?;
    let routed: Vec<i64> = routes
        .items
        .iter()
        .filter_map(|r| r.status.as_ref().and_then(|s| s.backend.as_ref()))
        .filter(|b| b.service == service)
        .map(|b| b.port)
        .collect();
    let Some(ports) = svc.spec.as_mut().and_then(|s| s.ports.as_mut()) else { return Ok(false) };
    let mut extra = Vec::new();
    for p in cur.spec.as_ref().and_then(|s| s.ports.clone()).unwrap_or_default() {
        if ports.iter().any(|n| n.port == p.port) || !routed.contains(&(p.port as i64)) {
            continue;
        }
        // 旧端口原本指向的容器端口名（别名沿用它指向的名字）
        let target = match &p.target_port {
            Some(k8s_openapi::apimachinery::pkg::util::intstr::IntOrString::String(t)) => t.clone(),
            _ => continue,
        };
        let Some(now) = ports.iter().find(|n| n.name.as_deref() == Some(target.as_str())) else { continue };
        extra.push(k8s_openapi::api::core::v1::ServicePort {
            name: Some(format!("was-{}", p.port)),
            port: p.port,
            target_port: p.target_port.clone(),
            protocol: now.protocol.clone(),
            app_protocol: now.app_protocol.clone(),
            ..Default::default()
        });
    }
    let aliased = !extra.is_empty();
    ports.extend(extra);
    Ok(aliased)
}

/// Deployment 当前这一版的 ReplicaSet 的 `pod-template-hash`：属主是这个 Deployment、修订号与 Deployment 相同。
/// 控制器还没建好这一版时返回 None。
async fn current_template(ctx: &Ctx, ns: &str, sel: &str, deploy: &Deployment) -> Result<Option<String>, Error> {
    const REVISION: &str = "deployment.kubernetes.io/revision";
    let Some(rev) = deploy.annotations().get(REVISION) else { return Ok(None) };
    let uid = deploy.metadata.uid.as_deref();
    let rss: Api<ReplicaSet> = Api::namespaced(ctx.client.clone(), ns);
    let list = rss.list(&ListParams::default().labels(sel)).await?;
    Ok(list
        .items
        .iter()
        .find(|rs| rs.annotations().get(REVISION) == Some(rev) && rs.owner_references().iter().any(|o| Some(o.uid.as_str()) == uid))
        .and_then(|rs| rs.labels().get(status::TEMPLATE_HASH).cloned()))
}
