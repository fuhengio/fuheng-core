// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! fuheng audit：查看审计记录，并核对哈希链（M1 评审 G-04）

use anyhow::{Result, bail};
use fuheng_api::audit::{self, Record, SEGMENT_LABEL};
use k8s_openapi::api::core::v1::ConfigMap;
use kube::{
    Client, ResourceExt,
    api::{Api, ListParams},
};

/// 读出一个分段里还保留着的全部记录，按序号排列
pub async fn read(client: &Client, tenant: Option<&str>) -> Result<Vec<Record>> {
    let seg = audit::segment(tenant);
    let api: Api<ConfigMap> = Api::namespaced(client.clone(), audit::NAMESPACE);
    let mut files: Vec<(u64, ConfigMap)> = api
        .list(&ListParams::default().labels(&format!("{SEGMENT_LABEL}={seg}")))
        .await?
        .items
        .into_iter()
        .filter_map(|c| audit::file_no(&c.name_any()).map(|n| (n, c)))
        .collect();
    files.sort_by_key(|(n, _)| *n);
    Ok(files.iter().flat_map(|(_, c)| c.data.as_ref().map(audit::records_of).unwrap_or_default()).collect())
}

pub async fn show(client: &Client, tenant: Option<&str>, limit: usize, verify: bool) -> Result<bool> {
    let all = read(client, tenant).await?;
    let who = tenant.map(|t| format!("租户 {t}")).unwrap_or_else(|| "平台级".into());
    if all.is_empty() {
        println!("{who}没有审计记录");
        return Ok(true);
    }
    let skip = all.len().saturating_sub(limit);
    for r in &all[skip..] {
        let what = match (&r.object, &r.plan) {
            (Some(o), _) => format!("{} {}", o.kind, o.name),
            (None, Some(p)) => p.id.clone(),
            _ => String::new(),
        };
        println!(
            "{:<6} {:<32} {:<16} {:<10} {:<28} {:<20} {}",
            r.seq,
            r.time,
            r.action.name,
            r.result,
            format!("{}:{}", r.actor.kind, r.actor.id.rsplit(':').next().unwrap_or_default()),
            what,
            r.reason.clone().unwrap_or_default()
        );
    }
    println!("{who}共保留 {} 条（第 {} 到第 {} 条），以上是最近 {} 条", all.len(), all[0].seq, all[all.len() - 1].seq, all.len() - skip);
    if verify {
        match audit::verify(&all) {
            Ok(()) => println!("哈希链完整：保留的记录没有被改动、删除或插入"),
            Err(e) => {
                println!("哈希链核对不通过：{e}");
                return Ok(false);
            }
        }
    }
    Ok(true)
}

pub fn check_args(tenant: &Option<String>, platform: bool) -> Result<()> {
    if tenant.is_none() == !platform {
        bail!("请用 -t 指定租户，或用 --platform 查看平台级记录（二者选一）");
    }
    Ok(())
}
