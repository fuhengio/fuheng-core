// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 符衡契约对象的 Rust 类型。
//!
//! 字段定义以 fuheng-contract 为准，本仓库在 `contract/` 下保存了所依赖的契约版本。
//! 这里只建模内核实际读取的字段；未建模的字段在反序列化时忽略，不会丢失，
//! 因为内核从不整体回写 spec。

pub mod actions;
pub mod agent;
pub mod app;
pub mod audit;
pub mod data;
pub mod describe;
pub mod keystore;
pub mod kinds;
pub mod naming;
pub mod plan;
pub mod released;
pub mod route;
pub mod schema;
pub mod status;
pub mod units;

pub use app::{App, AppSpec, AppStatus};
pub use data::{Credential, CredentialSpec, CredentialStatus, Data, DataSpec, DataStatus};
pub use kinds::{KINDS, KindInfo, Scope};
pub use route::{Route, RouteSpec, RouteStatus};
pub use status::Phase;

/// API 组
pub const GROUP: &str = "fuheng.dev";
/// API 版本
pub const VERSION: &str = "v0";
/// 契约描述里的 apiVersion
pub const API_VERSION: &str = "fuheng.dev/v0";

/// 内核写入 K8s 时使用的字段管理者名称
pub const KERNEL_MANAGER: &str = "fuheng-kernel";
/// 命令行写入 K8s 时使用的字段管理者名称
pub const CLI_MANAGER: &str = "fuheng-cli";

/// 标签与注解，与契约 registry/kinds.yaml 的 mapping 一致
pub mod labels {
    pub const TENANT: &str = "fuheng.dev/tenant";
    pub const PROJECT: &str = "fuheng.dev/project";
    pub const ENV: &str = "fuheng.dev/env";
    pub const ALIASES: &str = "fuheng.dev/aliases";
    /// 内核给工作负载打的归属标签，值为 App 名称。选择器只用这一项，保证不可变
    pub const APP: &str = "fuheng.dev/app";
    pub const MANAGED_BY: &str = "app.kubernetes.io/managed-by";
    pub const NAME: &str = "app.kubernetes.io/name";
}
