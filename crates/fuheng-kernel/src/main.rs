// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 符衡内核控制器。
//!
//! 协调计划与三类对象：Plan（生成、审批、执行、回滚）、Credential（落到密钥库）、
//! Data（经能力提供者创建）、App（等依赖就绪、注入连接信息，再创建工作负载）。

mod acme;
mod app;
mod audit;
mod backup;
mod ca;
mod common;
mod credential;
mod data;
mod deps;
mod emergency;
mod image;
mod plan;
mod provider;
mod quota;
mod recover;
mod route;
mod status;
mod tenancy;
mod workload;

use std::{fmt::Debug, sync::Arc, time::Duration};

use fuheng_api::{App, Credential, Data, KERNEL_MANAGER, Route, keystore::KEYSTORE_LABEL, labels, plan::Plan};
use futures::{Stream, StreamExt, stream::select};
use k8s_openapi::api::{
    apps::v1::Deployment,
    core::v1::{Namespace, Secret, Service},
};
use kube::{
    Client, Resource, ResourceExt,
    api::Api,
    runtime::{Controller, WatchStreamExt, controller::Action, watcher},
};
use tracing::{info, warn};

use common::{Ctx, Error};

fn on_error<K: Resource + ResourceExt>(obj: Arc<K>, err: &Error, _ctx: Arc<Ctx>) -> Action
where
    K::DynamicType: Default,
{
    let kind = K::kind(&K::DynamicType::default()).to_string();
    // 命名空间正在删除时写入会被拒绝，属正常，不告警
    if err.to_string().contains("being terminated") {
        tracing::debug!(object = %obj.name_any(), "命名空间正在删除，跳过");
        return Action::requeue(Duration::from_secs(5));
    }
    warn!(object = %format!("{kind} {}/{}", obj.namespace().unwrap_or_default(), obj.name_any()), error = %err, "协调失败，稍后重试");
    Action::requeue(Duration::from_secs(5))
}

async fn drain<T: Debug, E: Debug>(res: Result<T, E>) {
    if let Err(e) = res {
        // 对象已不存在等情况会出现在这里，属正常
        tracing::debug!(error = ?e, "协调队列");
    }
}

/// 某类对象有变化时发出一个信号。用于"凭证或数据对象变了，就重新协调依赖它们的对象"：
/// MVP 的对象数量不大，直接全部重新协调；状态没变时不会写回，不会空转
fn changes<K>(client: &Client) -> impl Stream<Item = ()> + Send + 'static
where
    K: Resource<DynamicType = ()> + Clone + serde::de::DeserializeOwned + Debug + Send + 'static,
{
    watcher(Api::<K>::all(client.clone()), watcher::Config::default()).touched_objects().filter_map(|r| async move { r.ok().map(|_| ()) })
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // kube 客户端对每个 5xx 应答都另打一条不带上下文的 ERROR；调用方已经处理并带上下文报告，关掉这一条
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,kube=warn,kube_client::client::builder=off".into()),
        )
        .with_target(false)
        .init();

    let client = Client::try_default().await?;
    info!(version = env!("CARGO_PKG_VERSION"), "符衡内核已启动");
    audit::init(client.clone());
    let ctx = Arc::new(Ctx { client: client.clone(), providers: provider::Providers::new(client.clone()) });
    let managed = || watcher::Config::default().labels(&format!("{}={KERNEL_MANAGER}", labels::MANAGED_BY));

    let apps = Controller::new(Api::<App>::all(client.clone()), watcher::Config::default())
        .owns(Api::<Deployment>::all(client.clone()), managed())
        .owns(Api::<Service>::all(client.clone()), managed())
        .reconcile_all_on(select(changes::<Data>(&client), changes::<Credential>(&client)))
        .shutdown_on_signal()
        .run(app::reconcile, on_error, ctx.clone())
        .for_each(drain);
    let data = Controller::new(Api::<Data>::all(client.clone()), watcher::Config::default())
        .reconcile_all_on(changes::<Credential>(&client))
        // 请求表里的备份、验证请求立即交给对应的 Data（键 backup.<名>、verify.<名>）
        .watches(
            Api::<k8s_openapi::api::core::v1::ConfigMap>::all(client.clone()),
            watcher::Config::default().fields(&format!("metadata.name={}", backup::REQUESTS)),
            |cm| {
                let ns = cm.namespace().unwrap_or_default();
                cm.data
                    .unwrap_or_default()
                    .into_keys()
                    .filter_map(|k| k.split_once('.').map(|(_, n)| n.to_string()))
                    .map(|n| kube::runtime::reflector::ObjectRef::<Data>::new(&n).within(&ns))
                    .collect::<Vec<_>>()
            },
        )
        .shutdown_on_signal()
        .run(data::reconcile, on_error, ctx.clone())
        .for_each(drain);
    let creds = Controller::new(Api::<Credential>::all(client.clone()), watcher::Config::default())
        .owns(Api::<Secret>::all(client.clone()), watcher::Config::default().labels(&format!("{KEYSTORE_LABEL}=true")))
        .shutdown_on_signal()
        .run(credential::reconcile, on_error, ctx.clone())
        .for_each(drain);
    let plans = Controller::new(Api::<Plan>::all(client.clone()), watcher::Config::default())
        .shutdown_on_signal()
        .run(plan::reconcile, on_error, ctx.clone())
        .for_each(drain);
    // 应用的状态变化（如就绪）要反映到入口上
    let routes = Controller::new(Api::<Route>::all(client.clone()), watcher::Config::default())
        .reconcile_all_on(changes::<App>(&client))
        .shutdown_on_signal()
        .run(route::reconcile, on_error, ctx.clone())
        .for_each(drain);
    // 租户隔离：带租户标签的命名空间配网络、默认资源与配额；任何 Policy 变化都重新核对
    let policy_ar = plan::ar(plan::kind_of("Policy").expect("Policy"));
    let policy_changes = watcher(Api::<kube::api::DynamicObject>::all_with(client.clone(), &policy_ar), watcher::Config::default())
        .touched_objects()
        .filter_map(|r| async move { r.ok().map(|_| ()) });
    let tenancy = Controller::new(Api::<Namespace>::all(client.clone()), watcher::Config::default().labels(labels::TENANT))
        .reconcile_all_on(policy_changes)
        // 数据增删或改分级时，及时核对所在环境的读日志权限
        .watches(Api::<Data>::all(client.clone()), watcher::Config::default(), |d: Data| {
            d.namespace().map(|ns| kube::runtime::reflector::ObjectRef::<Namespace>::new(&ns))
        })
        .shutdown_on_signal()
        .run(tenancy::reconcile, on_error, ctx.clone())
        .for_each(drain);
    emergency::watch(client.clone());
    futures::join!(apps, data, creds, plans, routes, tenancy);
    info!("符衡内核已退出");
    Ok(())
}
