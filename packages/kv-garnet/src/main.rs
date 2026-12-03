// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 缓存托管级能力包的第二个实现：用 Garnet（微软的缓存服务，MIT 许可，兼容 Redis 协议）提供 data.kv/redis。
//! 与 kv-hosted（Valkey）实现同一份契约；内核和应用都不知道背后换了实现（H2）。

mod cluster;
mod engine;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    fuheng_provider_kit::serve(engine::Garnet, "kv-garnet-state", cluster::MANAGER, "缓存能力包（Garnet）").await
}
