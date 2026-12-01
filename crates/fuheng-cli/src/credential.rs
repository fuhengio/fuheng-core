// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! fuheng credential set：把凭证值写进密钥库。值从标准输入读，不经命令行参数，避免进入命令历史和进程列表。

use std::{collections::BTreeMap, io::Read};

use anyhow::{Context, Result, bail};
use fuheng_api::{
    CLI_MANAGER, Credential,
    keystore::{KEYSTORE_LABEL, VERSION_ANNOTATION, credential_secret},
    labels,
};
use k8s_openapi::api::core::v1::Secret;
use kube::{
    Client, Resource,
    api::{Api, ObjectMeta, Patch, PatchParams},
};

/// 解析"键=值"行；空行和 # 开头的行忽略
pub fn parse_pairs(text: &str) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            bail!("第 {} 行不是\"键=值\"的形式", i + 1);
        };
        let k = k.trim();
        if k.is_empty() {
            bail!("第 {} 行缺少键名", i + 1);
        }
        out.insert(k.to_string(), v.to_string());
    }
    Ok(out)
}

pub async fn set(client: &Client, name: &str, tenant: &str) -> Result<()> {
    let (ns, secret_name) = credential_secret(tenant, name);
    let cred = Api::<Credential>::namespaced(client.clone(), &ns)
        .get_opt(name)
        .await?
        .with_context(|| format!("找不到凭证 {name}（租户 {tenant}），请先用 fuheng apply 提交它的描述"))?;
    if cred.spec.generate {
        bail!("凭证 {name} 由平台生成（generate: true），不能手工录入");
    }
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text)?;
    let values = parse_pairs(&text)?;
    let keys = cred.spec.effective_keys();
    let unknown: Vec<&String> = values.keys().filter(|k| !keys.contains(k)).collect();
    if !unknown.is_empty() {
        bail!(
            "凭证 {name} 没有声明这些键：{}（声明的键：{}）",
            unknown.iter().map(|k| k.as_str()).collect::<Vec<_>>().join("、"),
            keys.join("、")
        );
    }
    let missing: Vec<&String> = keys.iter().filter(|k| !values.contains_key(*k)).collect();
    if !missing.is_empty() {
        bail!("缺少键：{}", missing.iter().map(|k| k.as_str()).collect::<Vec<_>>().join("、"));
    }
    let secret = Secret {
        metadata: ObjectMeta {
            name: Some(secret_name.clone()),
            namespace: Some(ns.clone()),
            labels: Some(BTreeMap::from([
                (KEYSTORE_LABEL.into(), "true".into()),
                (labels::TENANT.into(), tenant.into()),
                ("fuheng.dev/credential".into(), name.into()),
            ])),
            annotations: Some(BTreeMap::from([(VERSION_ANNOTATION.into(), cred.spec.version.to_string())])),
            // 挂在 Credential 名下：凭证删除时一并删除，值变化时触发内核协调
            owner_references: cred.controller_owner_ref(&()).map(|o| vec![o]),
            ..Default::default()
        },
        string_data: Some(values),
        type_: Some("Opaque".into()),
        ..Default::default()
    };
    Api::<Secret>::namespaced(client.clone(), &ns)
        .patch(&secret_name, &PatchParams::apply(CLI_MANAGER).force(), &Patch::Apply(&secret))
        .await
        .context("写入密钥库失败")?;
    println!("已录入凭证 {name} 的版本 {}（{} 个键）", cred.spec.version, keys.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs() {
        let v = parse_pairs("# 注释\nusername=app\r\npassword=a=b=c\n\n").unwrap();
        assert_eq!(v["username"], "app");
        assert_eq!(v["password"], "a=b=c", "值里可以有等号");
        assert!(parse_pairs("novalue\n").is_err());
        assert!(parse_pairs("=x\n").is_err());
    }
}
