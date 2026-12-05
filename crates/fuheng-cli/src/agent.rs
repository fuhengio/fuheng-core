// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! fuheng agent create：给接入的 AI 助手签发一个有范围、有时效的 Agent 身份（架构文档 10.4）。
//!
//! Agent 是租户命名空间里的服务账号，绑定到签发它的人。它在本租户内能查看对象、提交计划、
//! 读日志和事件；不能直接写对象，不能批准计划（准入策略），也看不到别的租户。

use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use fuheng_api::{
    CLI_MANAGER, labels,
    naming::tenant_namespace,
    plan::{AGENT_ROLE, ON_BEHALF_OF_ANNOTATION},
};
use k8s_openapi::api::{
    core::v1::{Namespace, ServiceAccount},
    rbac::v1::{RoleBinding, RoleRef, Subject},
};
use kube::{
    Client, ResourceExt,
    api::{Api, ListParams, ObjectMeta, Patch, PatchParams, PostParams},
    config::Kubeconfig,
};
use serde_json::json;

use crate::plans::whoami;

pub fn agent_account(name: &str) -> String {
    format!("agent-{name}")
}

/// 在命名空间里把 Agent 角色授予租户的全部 Agent
async fn bind(client: &Client, ns: &str, tenant: &str) -> Result<()> {
    let rb = RoleBinding {
        metadata: ObjectMeta { name: Some(AGENT_ROLE.into()), namespace: Some(ns.into()), ..Default::default() },
        role_ref: RoleRef { api_group: Some("rbac.authorization.k8s.io".into()), kind: "ClusterRole".into(), name: AGENT_ROLE.into() },
        subjects: Some(vec![Subject {
            kind: "Group".into(),
            name: format!("system:serviceaccounts:{}", tenant_namespace(tenant)),
            api_group: Some("rbac.authorization.k8s.io".into()),
            ..Default::default()
        }]),
    };
    Api::<RoleBinding>::namespaced(client.clone(), ns)
        .patch(AGENT_ROLE, &PatchParams::apply(CLI_MANAGER).force(), &Patch::Apply(&rb))
        .await
        .with_context(|| format!("在 {ns} 授权失败"))?;
    Ok(())
}

/// 取当前 kubeconfig 里集群的地址和根证书，用来给 Agent 写一份只含令牌的 kubeconfig
fn current_cluster() -> Result<(String, String)> {
    let kc = Kubeconfig::read().context("读取 kubeconfig 失败")?;
    let ctx_name = kc.current_context.clone().ok_or_else(|| anyhow!("kubeconfig 没有当前上下文"))?;
    let ctx = kc
        .contexts
        .iter()
        .find(|c| c.name == ctx_name)
        .and_then(|c| c.context.clone())
        .ok_or_else(|| anyhow!("找不到上下文 {ctx_name}"))?;
    let cluster = kc
        .clusters
        .iter()
        .find(|c| c.name == ctx.cluster)
        .and_then(|c| c.cluster.clone())
        .ok_or_else(|| anyhow!("找不到集群 {}", ctx.cluster))?;
    let server = cluster.server.ok_or_else(|| anyhow!("kubeconfig 里没有集群地址"))?;
    let ca = match (cluster.certificate_authority_data, cluster.certificate_authority) {
        (Some(d), _) => d,
        (None, Some(path)) => {
            base64::engine::general_purpose::STANDARD.encode(std::fs::read(&path).with_context(|| format!("读取 {path}"))?)
        }
        (None, None) => bail!("kubeconfig 里没有集群的根证书"),
    };
    Ok((server, ca))
}

pub async fn create(client: &Client, name: &str, tenant: &str, hours: i64, out: &Path) -> Result<()> {
    let user = whoami(client).await?;
    if user.starts_with("system:serviceaccount:") {
        bail!("只有人可以签发 Agent 身份，当前身份是服务账号 {user}");
    }
    if !(1..=24 * 30).contains(&hours) {
        bail!("有效期应在 1 小时到 30 天之间");
    }
    let ns = tenant_namespace(tenant);
    let nss: Api<Namespace> = Api::all(client.clone());
    match nss.get_opt(&ns).await? {
        None => {
            let body = json!({ "apiVersion": "v1", "kind": "Namespace", "metadata": { "name": ns, "labels": { labels::TENANT: tenant } } });
            nss.patch(&ns, &PatchParams::apply(CLI_MANAGER), &Patch::Apply(&body)).await?;
        }
        // 租户命名空间可能和别的租户的项目命名空间同名（f-acme-shop-dev 既可以是租户 acme-shop-dev 的，
        // 也可以是租户 acme 的项目 shop、环境 dev 的）。已属于别的租户时不签发，否则新身份会拿到别人命名空间的权限
        Some(n) => {
            let owner = n.labels().get(labels::TENANT).cloned();
            if owner.as_deref() != Some(tenant) || n.labels().contains_key(labels::PROJECT) {
                bail!(
                    "命名空间 {ns} 已属于{}，不能作为租户 {tenant} 的租户命名空间；请换一个租户名",
                    owner.map(|o| format!("租户 {o} 的项目")).unwrap_or_else(|| "平台之外的用途".into())
                );
            }
        }
    }
    let account = agent_account(name);
    let sa = ServiceAccount {
        metadata: ObjectMeta {
            name: Some(account.clone()),
            namespace: Some(ns.clone()),
            labels: Some(BTreeMap::from([(labels::TENANT.into(), tenant.into()), ("fuheng.dev/agent".into(), name.into())])),
            annotations: Some(BTreeMap::from([(ON_BEHALF_OF_ANNOTATION.into(), user.clone())])),
            ..Default::default()
        },
        // Agent 的令牌只通过下面的 TokenRequest 签发，带有效期；不自动挂载到任何 Pod
        automount_service_account_token: Some(false),
        ..Default::default()
    };
    let sas: Api<ServiceAccount> = Api::namespaced(client.clone(), &ns);
    sas.patch(&account, &PatchParams::apply(CLI_MANAGER).force(), &Patch::Apply(&sa)).await.context("创建 Agent 身份失败")?;

    // 租户命名空间和该租户已有的项目命名空间；之后新建的项目命名空间由内核授权
    bind(client, &ns, tenant).await?;
    for n in nss.list(&ListParams::default().labels(&format!("{}={tenant}", labels::TENANT))).await?.items {
        if let Some(n) = n.metadata.name.filter(|n| *n != ns) {
            bind(client, &n, tenant).await?;
        }
    }

    // 按 JSON 构造令牌请求，不依赖 k8s-openapi 各版本里字段是否可选的差异
    let tr = json!({ "apiVersion": "authentication.k8s.io/v1", "kind": "TokenRequest", "spec": { "expirationSeconds": hours * 3600 } });
    let tr: serde_json::Value = sas.create_subresource("token", &account, &PostParams::default(), &tr).await.context("签发令牌失败")?;
    let token = tr["status"]["token"].as_str().map(String::from).ok_or_else(|| anyhow!("集群没有返回令牌"))?;

    let (server, ca) = current_cluster()?;
    let kubeconfig = format!(
        "# 符衡 Agent 身份：{account}（租户 {tenant}，代表 {user}，有效期 {hours} 小时）\n\
         # 只给 AI 助手使用。它能查看本租户的对象、提交计划，不能批准计划，也不能直接修改对象。\n\
         apiVersion: v1\nkind: Config\n\
         clusters:\n- name: fuheng\n  cluster:\n    server: {server}\n    certificate-authority-data: {ca}\n\
         users:\n- name: {account}\n  user:\n    token: {token}\n\
         contexts:\n- name: {account}\n  context:\n    cluster: fuheng\n    user: {account}\n    namespace: {ns}\n\
         current-context: {account}\n"
    );
    std::fs::write(out, kubeconfig).with_context(|| format!("写入 {}", out.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(out, std::fs::Permissions::from_mode(0o600))?;
    }
    println!("已签发 Agent 身份 {account}");
    println!("  租户：{tenant}；代表：{user}；有效期：{hours} 小时");
    println!("  凭据文件：{}（含令牌，请妥善保管）", out.display());
    println!("  接入 Claude Code：claude mcp add fuheng -- fuheng mcp --kubeconfig {}", out.display());
    println!(
        "  注意：AI 助手必须以单独的系统用户运行，只能读到这份凭据，读不到管理员的 kubeconfig（如 /etc/rancher/k3s/k3s.yaml、~/.kube/config）"
    );
    println!("        和运行审批页的终端。否则它能以人的身份批准计划，平台的审批边界就不成立");
    Ok(())
}
