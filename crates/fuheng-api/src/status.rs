// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 对象状态里的阶段，见契约 schemas/status.schema.yaml 与 enums.yaml 的 object_phase。

use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Phase {
    /// 已提交，尚未处理，或在等待外部条件（如等待录入凭证值）
    #[default]
    Pending,
    /// 正在创建、更新或等待依赖就绪
    Progressing,
    /// 可用，且已是最新一次提交的结果
    Running,
    /// 失败，message 给出原因
    Failed,
    /// 描述合法，但用到了当前内核或提供者尚不支持的能力
    Unsupported,
    /// 正在删除，等待提供者清理
    Deleting,
}

impl Phase {
    /// 不会再自行变化、需要人处理的阶段
    pub fn is_terminal(self) -> bool {
        matches!(self, Phase::Failed | Phase::Unsupported)
    }
}

impl std::fmt::Display for Phase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_contract_enum() {
        let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../contract/crds/data.fuheng.dev.yaml")).unwrap();
        for p in [Phase::Pending, Phase::Progressing, Phase::Running, Phase::Failed, Phase::Unsupported, Phase::Deleting] {
            assert!(text.contains(&format!("- {p}\n")), "契约的 object_phase 里没有 {p}");
        }
    }
}
