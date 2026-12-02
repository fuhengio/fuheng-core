// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 缓存托管级参考能力包：用 Valkey（兼容 Redis 协议）提供 data.kv/redis。
//! 监听 gRPC 端口，实现契约的生命周期接口。

mod cluster;
mod engine;
mod resp;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    fuheng_provider_kit::serve(engine::Valkey, "kv-hosted-state", cluster::MANAGER, "缓存参考能力包").await
}
