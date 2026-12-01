// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! Credential：把凭证落到密钥库。
//!
//! generate 为 true 时由内核生成值；否则等用户用 `fuheng credential set` 录入。
//! 版本号加一即轮换：生成型的重新生成，录入型的等待录入新版本的值。

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use fuheng_api::{
    Credential, CredentialStatus, KERNEL_MANAGER, Phase,
    keystore::{KEYSTORE_LABEL, VERSION_ANNOTATION, credential_secret},
    labels,
};
use k8s_openapi::api::core::v1::Secret;
use kube::{
    Resource, ResourceExt,
    api::{Api, ObjectMeta, Patch, PatchParams},
    runtime::controller::Action,
};

use crate::common::{Ctx, Error, owner_of, random_secret, write_status};

/// 凭证在密钥库里的现状
pub struct Stored {
    pub version: i64,
    pub values: BTreeMap<String, String>,
}

pub fn read_stored(secret: &Secret) -> Stored {
    let version = secret.annotations().get(VERSION_ANNOTATION).and_then(|v| v.parse().ok()).unwrap_or(0);
    let values = secret.data.clone().unwrap_or_default().into_iter().map(|(k, v)| (k, String::from_utf8_lossy(&v.0).to_string())).collect();
    Stored { version, values }
}

/// 生成型凭证的新值。username 取凭证名（转成数据库账号可用的写法）且不随轮换改变，其余键随机生成
pub fn generate_values(name: &str, keys: &[String], old: Option<&Stored>) -> BTreeMap<String, String> {
    keys.iter()
        .map(|k| {
            let v = if k == "username" {
                old.and_then(|o| o.values.get(k).cloned()).unwrap_or_else(|| name.replace('-', "_"))
            } else {
                random_secret(32)
            };
            (k.clone(), v)
        })
        .collect()
}

pub async fn reconcile(cred: Arc<Credential>, ctx: Arc<Ctx>) -> Result<Action, Error> {
    let name = cred.name_any();
    let status = |phase, message: Option<String>, version, keys| CredentialStatus {
        phase,
        message,
        observed_generation: cred.metadata.generation,
        version,
        keys,
    };
    let Some(owner) = owner_of(cred.as_ref()) else {
        let st = status(Phase::Failed, Some(format!("缺少 {} 标签，请用 fuheng apply 提交", labels::TENANT)), None, vec![]);
        write_status(&ctx.client, cred.as_ref(), cred.status.as_ref(), &st).await?;
        return Ok(Action::await_change());
    };
    let (ns, secret_name) = credential_secret(&owner.tenant, &name);
    let secrets: Api<Secret> = Api::namespaced(ctx.client.clone(), &ns);
    let existing = secrets.get_opt(&secret_name).await?.map(|s| read_stored(&s));
    let keys = cred.spec.effective_keys();
    let want = cred.spec.version;

    let ready = existing.as_ref().is_some_and(|s| s.version >= want && keys.iter().all(|k| s.values.get(k).is_some_and(|v| !v.is_empty())));
    if !ready && cred.spec.generate {
        let values = generate_values(&name, &keys, existing.as_ref());
        let secret = Secret {
            metadata: ObjectMeta {
                name: Some(secret_name.clone()),
                namespace: Some(ns.clone()),
                labels: Some(BTreeMap::from([
                    (KEYSTORE_LABEL.into(), "true".into()),
                    (labels::MANAGED_BY.into(), KERNEL_MANAGER.into()),
                    (labels::TENANT.into(), owner.tenant.clone()),
                    ("fuheng.dev/credential".into(), name.clone()),
                ])),
                annotations: Some(BTreeMap::from([(VERSION_ANNOTATION.into(), want.to_string())])),
                owner_references: cred.controller_owner_ref(&()).map(|o| vec![o]),
                ..Default::default()
            },
            string_data: Some(values),
            type_: Some("Opaque".into()),
            ..Default::default()
        };
        secrets.patch(&secret_name, &PatchParams::apply(KERNEL_MANAGER).force(), &Patch::Apply(&secret)).await?;
        let st = status(Phase::Running, None, Some(want), keys);
        write_status(&ctx.client, cred.as_ref(), cred.status.as_ref(), &st).await?;
        return Ok(Action::await_change());
    }

    let st = match &existing {
        _ if ready => status(Phase::Running, None, Some(want), keys),
        None => status(
            Phase::Pending,
            Some(format!("等待录入凭证值：fuheng credential set {name} -t {}，从标准输入逐行写 键=值", owner.tenant)),
            None,
            vec![],
        ),
        Some(s) if s.version < want => status(
            Phase::Pending,
            Some(format!("凭证已升到版本 {want}，等待录入新值（当前生效的是版本 {}）", s.version)),
            Some(s.version),
            s.values.keys().cloned().collect(),
        ),
        Some(s) => {
            let missing: Vec<&String> = keys.iter().filter(|k| s.values.get(*k).is_none_or(|v| v.is_empty())).collect();
            status(
                Phase::Pending,
                Some(format!("凭证缺少键：{}", missing.iter().map(|k| k.as_str()).collect::<Vec<_>>().join("、"))),
                Some(s.version),
                s.values.keys().cloned().collect(),
            )
        }
    };
    write_status(&ctx.client, cred.as_ref(), cred.status.as_ref(), &st).await?;
    // 录入型凭证由命令行写入 Secret 并设属主引用，Secret 的变化会触发协调；这里再兜底定期查看
    Ok(Action::requeue(Duration::from_secs(if st.phase == Phase::Running { 600 } else { 10 })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_username_is_stable_password_rotates() {
        let keys = vec!["username".to_string(), "password".to_string()];
        let v1 = generate_values("jeepay-db", &keys, None);
        assert_eq!(v1["username"], "jeepay_db");
        assert_eq!(v1["password"].len(), 32);
        let old = Stored { version: 1, values: v1.clone() };
        let v2 = generate_values("jeepay-db", &keys, Some(&old));
        assert_eq!(v2["username"], "jeepay_db");
        assert_ne!(v2["password"], v1["password"]);
    }
}
