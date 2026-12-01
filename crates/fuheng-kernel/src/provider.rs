// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 能力提供者的登记与调用。
//!
//! MVP 的登记表是 fuheng-system 里的 ConfigMap `fuheng-providers`：键为 `<能力>.<协议>`
//! （如 data.relational.postgres），值为提供者的 gRPC 地址。换一个提供者只需改这里，
//! 内核代码不变（MVP 假设 H2）。应用市场上线后由 Provider 对象取代。

use std::{collections::HashMap, time::Duration};

use fuheng_proto::v0::provider_lifecycle_client::ProviderLifecycleClient;
use k8s_openapi::api::core::v1::ConfigMap;
use kube::{Api, Client};
use tokio::sync::Mutex;
use tonic::transport::{Channel, Endpoint};

pub const REGISTRY: &str = "fuheng-providers";
pub const REGISTRY_NAMESPACE: &str = "fuheng-system";

pub struct Providers {
    client: Client,
    channels: Mutex<HashMap<String, Channel>>,
}

/// 找到的提供者
pub struct Found {
    /// 登记表里的键，也作为提供者名称写进状态
    pub key: String,
    pub client: ProviderLifecycleClient<Channel>,
}

impl Providers {
    pub fn new(client: Client) -> Self {
        Providers { client, channels: Mutex::new(HashMap::new()) }
    }

    /// 按能力和协议查找提供者；没有登记返回 None
    pub async fn find(&self, capability: &str, protocol: &str) -> Result<Option<Found>, kube::Error> {
        let key = format!("{capability}.{protocol}");
        let cm = Api::<ConfigMap>::namespaced(self.client.clone(), REGISTRY_NAMESPACE).get_opt(REGISTRY).await?;
        let Some(addr) = cm.and_then(|c| c.data).and_then(|d| d.get(&key).cloned()) else {
            return Ok(None);
        };
        let mut chans = self.channels.lock().await;
        let channel = match chans.get(&addr) {
            Some(c) => c.clone(),
            None => {
                let Ok(ep) = Endpoint::from_shared(addr.clone()) else {
                    return Ok(None);
                };
                // 惰性连接：提供者暂时不在也不阻塞，调用时再报不可达
                let c = ep.connect_timeout(Duration::from_secs(3)).timeout(Duration::from_secs(10)).connect_lazy();
                chans.insert(addr, c.clone());
                c
            }
        };
        Ok(Some(Found { key, client: ProviderLifecycleClient::new(channel) }))
    }
}
