// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! fuheng released：列出租户全部已释放、保留了数据的实例（契约 K9）

use anyhow::Result;
use fuheng_api::{labels, naming::tenant_namespace, released};
use k8s_openapi::api::core::v1::Namespace;
use kube::{
    Client, ResourceExt,
    api::{Api, ListParams},
};

pub async fn list(client: &Client, tenant: &str) -> Result<()> {
    let api: Api<Namespace> = Api::all(client.clone());
    let mut nss = api.list(&ListParams::default().labels(&format!("{}={tenant}", labels::TENANT))).await?.items;
    let home = tenant_namespace(tenant);
    if !nss.iter().any(|n| n.name_any() == home)
        && let Some(n) = api.get_opt(&home).await?
    {
        nss.push(n);
    }
    nss.sort_by_key(|n| n.name_any());
    let rows: Vec<(String, released::Released)> =
        nss.iter().flat_map(|n| released::entries(n.annotations()).into_iter().map(|(_, r)| (n.name_any(), r))).collect();
    if rows.is_empty() {
        println!("租户 {tenant} 没有已释放、保留了数据的实例");
        return Ok(());
    }
    println!("{:<20} {:<16} {:<40} {:<24} {:<12} 释放时间", "命名空间", "DATA", "实例编号", "模型/协议", "能力包");
    for (ns, r) in rows {
        let at = if r.released_at.is_empty() { "-".to_string() } else { r.released_at.clone() };
        println!("{ns:<20} {:<16} {:<40} {:<24} {:<12} {at}", r.data, r.instance, format!("{}/{}", r.model, r.protocol), r.provider);
    }
    println!("重建同名、同模型、同协议、同实例类型的 Data 时，接回其中最近释放的那个");
    Ok(())
}
