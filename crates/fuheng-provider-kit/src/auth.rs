// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 调用方认证：生命周期接口只接受内核。
//!
//! 内核在每次调用时带上自己服务账号的投射令牌（受众 [`AUDIENCE`]），能力包用 TokenReview
//! 向 K8s 核实令牌，确认调用方就是内核的服务账号。不核实的话，任何能连到端口的 Pod
//! 都能以任意租户的名义调用 Install、Uninstall（代理人困惑：能力包替调用方行使了它本没有的权限）。
//! 网络层另有策略只放行内核（`deploy/kernel.yaml`），两道防线互不依赖。

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use k8s_openapi::api::authentication::v1::{TokenReview, TokenReviewSpec};
use kube::{Api, Client, api::PostParams};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tonic::{Status, metadata::MetadataMap};
use tracing::warn;

/// 内核令牌的受众：只用于调用能力包，拿到它的一方不能拿去访问 K8s API
pub const AUDIENCE: &str = "fuheng-provider";
/// 内核的服务账号
pub const KERNEL_IDENTITY: &str = "system:serviceaccount:fuheng-system:fuheng-kernel";
/// 核实过的令牌记住多久，避免每次调用都请求 API
const CACHE_FOR: Duration = Duration::from_secs(60);

pub struct Auth {
    client: Client,
    expect: String,
    verified: Mutex<HashMap<String, Instant>>,
}

/// 从 authorization 头取出 Bearer 令牌
pub fn bearer(md: &MetadataMap) -> Option<&str> {
    md.get("authorization")?.to_str().ok()?.strip_prefix("Bearer ").map(str::trim).filter(|t| !t.is_empty())
}

impl Auth {
    /// 期望的调用方默认是内核，可用环境变量 KERNEL_IDENTITY 改（内核装在别的命名空间时）
    pub fn new(client: Client) -> Self {
        let expect = std::env::var("KERNEL_IDENTITY").unwrap_or_else(|_| KERNEL_IDENTITY.into());
        Auth { client, expect, verified: Mutex::new(HashMap::new()) }
    }

    /// 调用方是内核时放行，否则返回 Unauthenticated / PermissionDenied
    pub async fn check(&self, md: &MetadataMap) -> Result<(), Status> {
        let token = bearer(md).ok_or_else(|| Status::unauthenticated("缺少调用方令牌：能力包只接受内核的调用"))?;
        let key = format!("{:x}", Sha256::digest(token.as_bytes()));
        let now = Instant::now();
        {
            let mut v = self.verified.lock().await;
            v.retain(|_, t| now.duration_since(*t) < CACHE_FOR);
            if v.contains_key(&key) {
                return Ok(());
            }
        }
        let review = TokenReview {
            spec: TokenReviewSpec { token: token.to_string(), audiences: Some(vec![AUDIENCE.into()]) },
            ..Default::default()
        };
        let res = Api::<TokenReview>::all(self.client.clone()).create(&PostParams::default(), &review).await.map_err(|e| {
            warn!(error = %e, "核实调用方令牌失败");
            Status::unavailable("暂时无法核实调用方令牌")
        })?;
        let st = res.status.unwrap_or_default();
        let user = st.user.and_then(|u| u.username).unwrap_or_default();
        let audience_ok = st.audiences.unwrap_or_default().iter().any(|a| a == AUDIENCE);
        if !st.authenticated.unwrap_or(false) || !audience_ok {
            warn!(error = ?st.error, "调用方令牌无效");
            return Err(Status::unauthenticated("调用方令牌无效"));
        }
        if user != self.expect {
            warn!(%user, "拒绝非内核的调用");
            return Err(Status::permission_denied(format!("能力包只接受内核的调用，{user} 无权调用")));
        }
        self.verified.lock().await.insert(key, now);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bearer_parsed() {
        let mut md = MetadataMap::new();
        assert_eq!(bearer(&md), None);
        md.insert("authorization", "Basic abc".parse().unwrap());
        assert_eq!(bearer(&md), None);
        md.insert("authorization", "Bearer ".parse().unwrap());
        assert_eq!(bearer(&md), None);
        md.insert("authorization", "Bearer tok.en".parse().unwrap());
        assert_eq!(bearer(&md), Some("tok.en"));
    }
}
