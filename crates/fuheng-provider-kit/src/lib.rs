// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 写托管级能力包的公共部分。一个能力包只需实现 [`Engine`]（建集群、建账号、健康检查），
//! 操作登记与续跑、幂等、同一实例串行、生命周期接口的其余方法都在这里。

pub mod auth;
pub mod backup;
pub mod k8s;
#[cfg(feature = "resp")]
pub mod kvdump;
pub mod lifecycle;
#[cfg(feature = "resp")]
pub mod resp;
pub mod store;

pub use lifecycle::{Engine, Kit, serve};
pub use store::{Job, OpError, Placement};
