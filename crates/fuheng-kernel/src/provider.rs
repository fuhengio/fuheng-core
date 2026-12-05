// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 能力提供者的登记与调用。
//!
//! MVP 的登记表是 fuheng-system 里的 ConfigMap `fuheng-providers`，有两类键：
//! - `providers.<能力包名>`：该能力包的 gRPC 地址，由能力包自己的清单写入；
//! - `<能力>.<协议>`（如 data.kv.redis）：新建实例时默认用哪个能力包，值为能力包名，由安装程序写入。
//!
//! 实例一旦建好，就绑定在创建它的能力包上（名字记在 Data 的状态里），以后的配置、健康检查、删除
//! 都找这个能力包；改默认值只影响新建的实例。换一个提供者只需安装新包、改默认值，内核代码不变（H2）。
//! 早期版本的值是地址本身（`<能力>.<协议>` 直接指向地址），仍然认得：此时能力包名就是这个键。
//! 应用市场上线后由 Provider 对象取代。

use std::{
    collections::{BTreeMap, HashMap},
    time::Duration,
};

use fuheng_proto::v0::provider_lifecycle_client::ProviderLifecycleClient;
use k8s_openapi::api::core::v1::ConfigMap;
use kube::{Api, Client};
use tokio::sync::Mutex;
use tonic::{
    Request, Status,
    service::interceptor::InterceptedService,
    transport::{Channel, Endpoint},
};

pub const REGISTRY: &str = "fuheng-providers";
pub const REGISTRY_NAMESPACE: &str = "fuheng-system";
const PROVIDER_PREFIX: &str = "providers.";
/// 内核服务账号的投射令牌（受众 fuheng-provider），每次调用能力包时带上，能力包据此确认调用方是内核。
/// kubelet 会定期轮换文件内容，所以每次现读
const PROVIDER_TOKEN: &str = "/var/run/secrets/fuheng/provider/token";

type Attach = fn(Request<()>) -> Result<Request<()>, Status>;
pub type Lifecycle = ProviderLifecycleClient<InterceptedService<Channel, Attach>>;

fn attach_token(mut r: Request<()>) -> Result<Request<()>, Status> {
    let token = std::fs::read_to_string(PROVIDER_TOKEN)
        .map_err(|e| Status::unauthenticated(format!("读不到调用能力包用的令牌 {PROVIDER_TOKEN}：{e}")))?;
    let value = format!("Bearer {}", token.trim()).parse().map_err(|_| Status::unauthenticated("调用能力包用的令牌格式不对"))?;
    r.metadata_mut().insert("authorization", value);
    Ok(r)
}

pub struct Providers {
    client: Client,
    channels: Mutex<HashMap<String, Channel>>,
}

/// 找到的提供者
pub struct Found {
    /// 能力包名，写进 Data 的状态，实例从此绑定在它上面
    pub key: String,
    pub client: Lifecycle,
}

fn is_address(v: &str) -> bool {
    v.starts_with("http://") || v.starts_with("https://")
}

/// 按登记表解析：返回 (能力包名, 地址)。`name` 是能力包名，或"能力.协议"形式的默认键
pub fn resolve(reg: &BTreeMap<String, String>, name: &str) -> Option<(String, String)> {
    if let Some(addr) = reg.get(&format!("{PROVIDER_PREFIX}{name}")) {
        return Some((name.to_string(), addr.clone()));
    }
    let v = reg.get(name)?;
    if is_address(v) {
        // 早期格式：键直接指向地址
        return Some((name.to_string(), v.clone()));
    }
    reg.get(&format!("{PROVIDER_PREFIX}{v}")).map(|addr| (v.clone(), addr.clone()))
}

impl Providers {
    pub fn new(client: Client) -> Self {
        Providers { client, channels: Mutex::new(HashMap::new()) }
    }

    async fn registry(&self) -> Result<BTreeMap<String, String>, kube::Error> {
        let cm = Api::<ConfigMap>::namespaced(self.client.clone(), REGISTRY_NAMESPACE).get_opt(REGISTRY).await?;
        Ok(cm.and_then(|c| c.data).unwrap_or_default())
    }

    async fn connect(&self, key: String, addr: String) -> Option<Found> {
        let mut chans = self.channels.lock().await;
        let channel = match chans.get(&addr) {
            Some(c) => c.clone(),
            None => {
                let ep = Endpoint::from_shared(addr.clone()).ok()?;
                // 惰性连接：提供者暂时不在也不阻塞，调用时再报不可达
                let c = ep.connect_timeout(Duration::from_secs(3)).timeout(Duration::from_secs(10)).connect_lazy();
                chans.insert(addr, c.clone());
                c
            }
        };
        Some(Found { key, client: ProviderLifecycleClient::with_interceptor(channel, attach_token as Attach) })
    }

    /// 新建实例时用的提供者：按能力和协议查默认值；没有登记返回 None
    pub async fn find(&self, capability: &str, protocol: &str) -> Result<Option<Found>, kube::Error> {
        self.named(&format!("{capability}.{protocol}")).await
    }

    /// 按名字找提供者（已有实例找创建它的那个）；没有登记返回 None
    pub async fn named(&self, name: &str) -> Result<Option<Found>, kube::Error> {
        let reg = self.registry().await?;
        Ok(match resolve(&reg, name) {
            Some((key, addr)) => self.connect(key, addr).await,
            None => None,
        })
    }

    /// 实例绑定的提供者：已记下名字的找它（不退回默认值），否则用默认值
    pub async fn bound(&self, recorded: Option<&str>, capability: &str, protocol: &str) -> Result<Option<Found>, kube::Error> {
        match recorded {
            Some(n) => self.named(n).await,
            None => self.find(capability, protocol).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reg(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn default_points_to_a_named_package() {
        let r = reg(&[
            ("providers.kv-hosted", "http://kv-hosted:50051"),
            ("providers.kv-garnet", "http://kv-garnet:50051"),
            ("data.kv.redis", "kv-garnet"),
        ]);
        assert_eq!(resolve(&r, "data.kv.redis"), Some(("kv-garnet".into(), "http://kv-garnet:50051".into())));
        // 已有实例按名字找，不受默认值影响
        assert_eq!(resolve(&r, "kv-hosted"), Some(("kv-hosted".into(), "http://kv-hosted:50051".into())));
        assert_eq!(resolve(&r, "kv-gone"), None);
    }

    #[test]
    fn legacy_entries_still_resolve() {
        let r = reg(&[("data.kv.redis", "http://kv-hosted:50051")]);
        assert_eq!(resolve(&r, "data.kv.redis"), Some(("data.kv.redis".into(), "http://kv-hosted:50051".into())));
        // 早期实例记的是键名；登记表升级后迁到能力包名
        let r = reg(&[("providers.kv-hosted", "http://kv-hosted:50051"), ("data.kv.redis", "kv-hosted")]);
        assert_eq!(resolve(&r, "data.kv.redis").map(|f| f.0), Some("kv-hosted".into()));
    }

    #[test]
    fn default_to_an_uninstalled_package_is_none() {
        let r = reg(&[("data.kv.redis", "kv-garnet")]);
        assert_eq!(resolve(&r, "data.kv.redis"), None);
    }
}
