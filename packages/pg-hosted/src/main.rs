// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! PostgreSQL 托管级参考能力包。监听 gRPC 端口，实现契约的生命周期接口。

mod cluster;
mod engine;
mod sql;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    fuheng_provider_kit::serve(engine::Postgres, "pg-hosted-state", cluster::MANAGER, "PostgreSQL 参考能力包").await
}
