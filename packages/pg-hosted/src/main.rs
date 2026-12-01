// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! PostgreSQL 托管级参考能力包。监听 gRPC 端口，实现契约的生命周期接口。

mod cluster;
mod service;
mod sql;
mod store;

use std::sync::Arc;

use fuheng_proto::v0::provider_lifecycle_server::ProviderLifecycleServer;
use kube::Client;
use tracing::info;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_target(false)
        .init();
    let client = Client::try_default().await?;
    let (store, resume) = store::Store::load(client.clone()).await?;
    let provider = service::Provider { client, store: Arc::new(store) };
    // 适配器重启前没做完的操作接着做（契约 L3）；各步骤都可重复执行
    for rec in resume {
        info!(op = %rec.id, method = %rec.job.method, "续跑重启前未完成的操作");
        provider.spawn(rec);
    }
    let addr = std::env::var("LISTEN").unwrap_or_else(|_| "0.0.0.0:50051".into()).parse()?;
    info!(%addr, version = env!("CARGO_PKG_VERSION"), "PostgreSQL 参考能力包已启动");
    tonic::transport::Server::builder()
        .add_service(ProviderLifecycleServer::new(provider))
        .serve_with_shutdown(addr, async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
