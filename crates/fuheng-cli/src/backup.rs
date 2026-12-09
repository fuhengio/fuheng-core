// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! fuheng backup / fuheng backups：在 Data 所在命名空间的请求表里留下备份或验证请求，列出对象的备份（契约 K11、L12）。
//! 恢复不在这里：把备份编号写进 Data 描述的 restore.backup 再 apply，经计划、人确认后执行（KN-19）

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use fuheng_api::data::Data;
use k8s_openapi::api::core::v1::ConfigMap;
use kube::{
    Client,
    api::{Api, Patch, PatchParams, PostParams},
};
use serde_json::json;

const REQUESTS: &str = "fuheng-requests";

fn nonce() -> String {
    format!("{:012x}", rand::random::<u64>() & 0xffff_ffff_ffff)
}

/// 留下一条请求（键 backup.<名> 或 verify.<名>）
async fn put(client: &Client, ns: &str, key: &str, value: &str) -> Result<()> {
    let api: Api<ConfigMap> = Api::namespaced(client.clone(), ns);
    if api.get_opt(REQUESTS).await?.is_none() {
        let cm: ConfigMap = serde_json::from_value(json!({ "metadata": { "name": REQUESTS } }))?;
        match api.create(&PostParams::default(), &cm).await {
            Ok(_) => {}
            Err(kube::Error::Api(e)) if e.code == 409 => {}
            Err(e) => return Err(e).context("创建请求表失败"),
        }
    }
    api.patch(REQUESTS, &PatchParams::default(), &Patch::Merge(json!({ "data": { key: value } })))
        .await
        .with_context(|| format!("写入请求表 {ns}/{REQUESTS} 失败"))?;
    Ok(())
}

/// 请求备份或验证；wait 时等到结果写进状态
pub async fn request(client: &Client, ns: &str, name: &str, verify: Option<&str>, wait: bool, timeout: u64) -> Result<bool> {
    let api: Api<Data> = Api::namespaced(client.clone(), ns);
    let data = api.get(name).await.with_context(|| format!("找不到 Data {ns}/{name}"))?;
    let before = data.status.clone().unwrap_or_default();
    let n = nonce();
    match verify {
        Some(id) => {
            if !before.backups.iter().any(|b| b.id == id) {
                bail!("Data {name} 的状态里没有备份 {id}；用 fuheng backups {name} 查看");
            }
            put(client, ns, &format!("verify.{name}"), &format!("{id} {n}")).await?;
            println!("已请求验证备份 {id}（请求 {n}）");
        }
        None => {
            put(client, ns, &format!("backup.{name}"), &n).await?;
            println!("已请求备份 {name}（请求 {n}）；对象健康时由内核执行，每个对象每小时最多 2 次");
        }
    }
    if !wait {
        return Ok(true);
    }
    let start = Instant::now();
    let mut started = false;
    loop {
        if start.elapsed() > Duration::from_secs(timeout) {
            bail!("等待超时（{timeout} 秒）");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        let st = api.get(name).await?.status.unwrap_or_default();
        let msg = st.message.clone().unwrap_or_default();
        if msg.contains(&n) {
            println!("{msg}");
            return Ok(false);
        }
        let running = st.operation.as_ref().is_some_and(|o| o.method == if verify.is_some() { "VerifyBackup" } else { "Backup" });
        started |= running;
        // 操作可能在两次查看之间就做完了：新备份已出现、或验证结论已变，也算结束
        let changed = match verify {
            None => st.backups.iter().any(|b| !before.backups.iter().any(|o| o.id == b.id)),
            Some(id) => {
                let v = |s: &fuheng_api::data::DataStatus| s.backups.iter().find(|b| b.id == id).and_then(|b| b.verified.clone());
                v(&st) != v(&before)
            }
        };
        if running || !(started || changed) {
            continue;
        }
        match verify {
            None => {
                let new = st.backups.iter().find(|b| !before.backups.iter().any(|o| o.id == b.id));
                println!("{msg}");
                if let Some(b) = new {
                    println!(
                        "备份编号 {}  大小 {} 字节  sha256 {}",
                        b.id,
                        b.size_bytes.unwrap_or_default(),
                        b.sha256.as_deref().unwrap_or("-")
                    );
                }
                return Ok(new.is_some());
            }
            Some(id) => {
                println!("{msg}");
                return Ok(st.backups.iter().any(|b| b.id == id && b.verified.as_deref() == Some("passed")));
            }
        }
    }
}

pub async fn list(client: &Client, ns: &str, name: &str) -> Result<()> {
    let data = Api::<Data>::namespaced(client.clone(), ns).get(name).await.with_context(|| format!("找不到 Data {ns}/{name}"))?;
    let st = data.status.unwrap_or_default();
    if st.backups.is_empty() {
        println!("Data {name} 还没有备份；用 fuheng backup {name} 请求一次");
    } else {
        println!("{:<30} {:<22} {:>12} {:<10} 实例", "备份编号", "时间", "大小（字节）", "验证");
        for b in &st.backups {
            println!(
                "{:<30} {:<22} {:>12} {:<10} {}",
                b.id,
                b.created_at,
                b.size_bytes.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                b.verified.as_deref().unwrap_or("unknown"),
                b.instance_id.as_deref().unwrap_or("-")
            );
        }
    }
    if let Some(r) = st.restored {
        println!("最近一次恢复：备份 {}，{}", r.backup, r.at);
    }
    println!("恢复：在 Data 描述里写 restore: {{ backup: <备份编号> }} 后 fuheng apply，经计划、人确认后执行");
    Ok(())
}
