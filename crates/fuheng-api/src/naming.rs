// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 契约对象到 K8s 命名空间的映射，规则见契约 registry/kinds.yaml 的 mapping.namespace。
//! 参考实现是契约仓库的 tools/naming.py，两边用同一组测试向量。

use sha2::{Digest, Sha256};

/// 平台作用域对象所在的命名空间
pub const PLATFORM_NAMESPACE: &str = "fuheng-system";
const MAX_LEN: usize = 63;
const KEEP: usize = 54;
const HASH_CHARS: usize = 8;

/// 项目作用域：f-<租户>-<项目>-<环境>
pub fn project_namespace(tenant: &str, project: &str, env: &str) -> String {
    fit(format!("f-{tenant}-{project}-{env}"))
}

/// 租户作用域：f-<租户>
pub fn tenant_namespace(tenant: &str) -> String {
    fit(format!("f-{tenant}"))
}

/// 超长时截到 54 个字符，去掉末尾连字符，再接上"-"和完整名称 SHA-256 的前 8 位十六进制
fn fit(name: String) -> String {
    if name.len() <= MAX_LEN {
        return name;
    }
    let digest = Sha256::digest(name.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    // 名称只含 ASCII（契约的 name 规则保证），按字节截断安全
    let head = name[..KEEP].trim_end_matches('-');
    format!("{head}-{}", &hex[..HASH_CHARS])
}

#[cfg(test)]
mod tests {
    use super::*;

    // 测试向量由契约仓库的 tools/naming.py 算出
    #[test]
    fn short_names_unchanged() {
        assert_eq!(project_namespace("acme", "demo", "prod"), "f-acme-demo-prod");
        assert_eq!(project_namespace("tenant-jeepay", "jeepay", "prod"), "f-tenant-jeepay-jeepay-prod");
        assert_eq!(tenant_namespace("acme"), "f-acme");
    }

    #[test]
    fn long_names_hashed() {
        let t = "t".repeat(40);
        assert_eq!(project_namespace(&t, &"p".repeat(40), "prod"), "f-tttttttttttttttttttttttttttttttttttttttt-ppppppppppp-5ca30ffe");
        assert_eq!(project_namespace(&t, &"p".repeat(41), "prod"), "f-tttttttttttttttttttttttttttttttttttttttt-ppppppppppp-b27a2727");
        assert_eq!(
            project_namespace(&"a".repeat(30), &"b".repeat(30), "dev"),
            "f-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bbbbbbbbbbbbbbbbbbbbb-f8040428"
        );
        assert!(project_namespace(&t, &"p".repeat(40), "prod").len() <= MAX_LEN);
    }
}
