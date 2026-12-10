// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! App 的依赖与凭证注入。
//!
//! dependsOn 里的对象都就绪后才放行。依赖 Data 时按契约 kinds.yaml 的 dependency_env 注入连接信息；
//! env 里的 credentialRef 从密钥库取值。值写进 App 名下的 Secret，工作负载只以引用方式读取，
//! 口令不出现在 Deployment 的定义里。

use std::collections::BTreeMap;

use fuheng_api::{
    App, Credential, Data, Phase,
    keystore::{Endpoint, credential_secret, data_secret, dependency_env, env_prefix},
    naming::project_namespace,
};
use k8s_openapi::api::core::v1::{EnvVar, EnvVarSource, Secret, SecretKeySelector};
use kube::{Api, Client, ResourceExt};

use crate::{
    common::{Error, owner_of, short_hash},
    credential::read_stored,
};

/// 注入的内容
#[derive(Default, Debug)]
pub struct Injection {
    /// 排在应用自己的 env 之前
    pub env: Vec<EnvVar>,
    /// 写进 App 名下 Secret 的值
    pub values: BTreeMap<String, String>,
    /// 值的摘要，写进 Pod 模板，值变化（如凭证轮换）时触发滚动更新
    pub hash: String,
}

pub enum Resolved {
    Ready(Injection),
    Waiting(String),
    Unsupported(String),
}

/// App 名下保存注入值的 Secret
pub fn env_secret_name(app: &str) -> String {
    format!("{app}-fuheng-env")
}

fn secret_env(app: &str, name: &str) -> EnvVar {
    EnvVar {
        name: name.into(),
        value_from: Some(EnvVarSource {
            secret_key_ref: Some(SecretKeySelector { name: env_secret_name(app), key: name.into(), ..Default::default() }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

async fn read_secret(client: &Client, ns: &str, name: &str) -> Result<Option<BTreeMap<String, String>>, Error> {
    Ok(Api::<Secret>::namespaced(client.clone(), ns).get_opt(name).await?.map(|s| read_stored(&s).values))
}

pub async fn resolve(client: &Client, app: &App) -> Result<Resolved, Error> {
    let app_name = app.name_any();
    let Some(owner) = owner_of(app) else {
        return Ok(Resolved::Unsupported("缺少租户标签，请用 fuheng apply 提交".into()));
    };
    let mut inj = Injection::default();
    let own = owner.project.clone().unwrap_or_default();
    let mut rules = None;

    for dep in &app.spec.depends_on {
        let project = dep.project.clone().or(owner.project.clone()).unwrap_or_default();
        // 跨项目依赖：没有本租户的 network 规则放行，不下发对方的连接信息和账号（契约 KN-20；H3 第 9 轮 B6）
        if project != own {
            if rules.is_none() {
                rules = Some(crate::tenancy::tenant_rules(client, &owner.tenant).await?);
            }
            if !crate::tenancy::grants_project(rules.as_deref().unwrap_or_default(), &owner.tenant, &own, Some(&app_name), &project) {
                return Ok(Resolved::Unsupported(format!(
                    "依赖项目 {project} 的 {} {}：跨项目访问须租户管理员先用 network 类型的 Policy 放行，目前没有这样的规则",
                    dep.kind, dep.name
                )));
            }
        }
        let ns = project_namespace(&owner.tenant, &project, owner.env.as_deref().unwrap_or_default());
        match dep.kind.as_str() {
            "Data" => {
                let Some(data) = Api::<Data>::namespaced(client.clone(), &ns).get_opt(&dep.name).await? else {
                    return Ok(Resolved::Waiting(format!("依赖的 Data {} 不存在", dep.name)));
                };
                let st = data.status.clone().unwrap_or_default();
                let fresh = st.observed_generation.is_some() && st.observed_generation == data.metadata.generation;
                let Some(ep) = st.endpoint.clone().filter(|_| st.phase == Phase::Running && fresh) else {
                    let why = st.message.clone().map(|m| format!("：{m}")).unwrap_or_default();
                    return Ok(Resolved::Waiting(format!("等待 Data {} 就绪（{}{why}）", dep.name, st.phase)));
                };
                let (sns, sname) = match &data.spec.credential {
                    Some(c) => credential_secret(&owner.tenant, &c.credential),
                    None => (ns.clone(), data_secret(&dep.name)),
                };
                let Some(acct) = read_secret(client, &sns, &sname).await? else {
                    return Ok(Resolved::Waiting(format!("等待 Data {} 的访问账号", dep.name)));
                };
                let (user, pass) = (acct.get("username").cloned().unwrap_or_default(), acct.get("password").cloned().unwrap_or_default());
                let prefix = env_prefix(&dep.name);
                let e = Endpoint { host: &ep.host, port: ep.port, database: &ep.database, username: &user, password: &pass };
                let Some(vals) = dependency_env(&data.spec.protocol, &e) else {
                    return Ok(Resolved::Unsupported(format!("暂不支持注入 {} 协议的连接信息", data.spec.protocol)));
                };
                for (k, v) in vals {
                    let name = format!("{prefix}{k}");
                    inj.values.insert(name.clone(), v);
                    inj.env.push(secret_env(&app_name, &name));
                }
            }
            "App" => {
                let Some(other) = Api::<App>::namespaced(client.clone(), &ns).get_opt(&dep.name).await? else {
                    return Ok(Resolved::Waiting(format!("依赖的 App {} 不存在", dep.name)));
                };
                if other.status.as_ref().map(|s| s.phase) != Some(Phase::Running) {
                    return Ok(Resolved::Waiting(format!("等待 App {} 就绪", dep.name)));
                }
            }
            other => return Ok(Resolved::Unsupported(format!("dependsOn 暂只支持 Data 和 App，不支持 {other}"))),
        }
    }

    for e in &app.spec.env {
        let Some(r) = &e.credential_ref else { continue };
        let (ns, sname) = credential_secret(&owner.tenant, &r.credential);
        let Some(cred) = Api::<Credential>::namespaced(client.clone(), &ns).get_opt(&r.credential).await? else {
            return Ok(Resolved::Waiting(format!("环境变量 {} 引用的凭证 {} 不存在", e.name, r.credential)));
        };
        if cred.status.as_ref().map(|s| s.phase) != Some(Phase::Running) {
            return Ok(Resolved::Waiting(format!("等待凭证 {} 就绪", r.credential)));
        }
        let keys = cred.spec.effective_keys();
        let key = match (&r.key, keys.as_slice()) {
            (Some(k), _) => k.clone(),
            (None, [only]) => only.clone(),
            (None, _) => return Ok(Resolved::Unsupported(format!("凭证 {} 有多个键，环境变量 {} 必须写明 key", r.credential, e.name))),
        };
        let Some(value) = read_secret(client, &ns, &sname).await?.and_then(|v| v.get(&key).cloned()) else {
            return Ok(Resolved::Waiting(format!("等待凭证 {} 的键 {key}", r.credential)));
        };
        inj.values.insert(e.name.clone(), value);
        inj.env.push(secret_env(&app_name, &e.name));
    }

    if !inj.values.is_empty() {
        let joined: String = inj.values.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
        inj.hash = short_hash(&joined, 16);
    }
    Ok(Resolved::Ready(inj))
}
