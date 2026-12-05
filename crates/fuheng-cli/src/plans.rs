// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 计划：提交变更请求、查看计划、批准或驳回、等待执行结果。
//!
//! 命令行不直接写对象。apply 和 delete 都提交计划，由内核生成计划、判定审批方式，
//! 批准后由内核执行；失败时内核自动回滚。

use std::{collections::BTreeMap, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use fuheng_api::{
    labels,
    naming::tenant_namespace,
    plan::{Decision, DeleteRef, Plan, PlanSpec, PlanStatus, is_final, new_plan_id},
};
use k8s_openapi::api::{authentication::v1::SelfSubjectReview, core::v1::Namespace};
use kube::{
    Client, ResourceExt,
    api::{Api, ListParams, ObjectMeta, Patch, PatchParams, PostParams},
};
use serde_json::{Value, json};

use crate::show::display_width;

/// 当前连接集群所用的身份。计划的提交者与批准者都以它为准，准入策略会核对
pub async fn whoami(client: &Client) -> Result<String> {
    let api: Api<SelfSubjectReview> = Api::all(client.clone());
    let r = api.create(&PostParams::default(), &SelfSubjectReview::default()).await.context("查询当前身份失败")?;
    r.status.and_then(|s| s.user_info).and_then(|u| u.username).ok_or_else(|| anyhow!("集群没有返回当前身份"))
}

/// 一份待提交的变更：按租户和环境分组，每组一个计划
#[derive(Default, Debug)]
pub struct Request {
    pub tenant: String,
    pub env: Option<String>,
    pub desired: Vec<Value>,
    pub delete: Vec<DeleteRef>,
}

/// 按租户、环境分组。租户级对象（无环境）并入同租户唯一的环境组，否则单独成组
pub fn group(desired: Vec<(String, Option<String>, Value)>, delete: Vec<(String, DeleteRef)>) -> Vec<Request> {
    let mut groups: BTreeMap<(String, Option<String>), Request> = BTreeMap::new();
    let mut envless: Vec<(String, Option<Value>, Option<DeleteRef>)> = Vec::new();
    for (tenant, env, doc) in desired {
        match env {
            Some(e) => groups
                .entry((tenant.clone(), Some(e.clone())))
                .or_insert_with(|| Request { tenant, env: Some(e), ..Default::default() })
                .desired
                .push(doc),
            None => envless.push((tenant, Some(doc), None)),
        }
    }
    for (tenant, d) in delete {
        match d.env.clone() {
            Some(e) => groups
                .entry((tenant.clone(), Some(e.clone())))
                .or_insert_with(|| Request { tenant, env: Some(e), ..Default::default() })
                .delete
                .push(d),
            None => envless.push((tenant, None, Some(d))),
        }
    }
    for (tenant, doc, del) in envless {
        let envs: Vec<(String, Option<String>)> = groups.keys().filter(|(t, e)| *t == tenant && e.is_some()).cloned().collect();
        let key = if envs.len() == 1 { envs[0].clone() } else { (tenant.clone(), None) };
        let r = groups.entry(key).or_insert_with(|| Request { tenant, ..Default::default() });
        r.desired.extend(doc);
        r.delete.extend(del);
    }
    groups.into_values().collect()
}

pub async fn submit(client: &Client, user: &str, req: Request, reason: Option<String>) -> Result<Plan> {
    let ns = tenant_namespace(&req.tenant);
    // 计划放在租户命名空间；第一次提交时建好它
    let nss: Api<Namespace> = Api::all(client.clone());
    // Agent 无权查看命名空间；它本身就在租户命名空间里，所以无权查看时视为已存在
    let exists = match nss.get_opt(&ns).await {
        Ok(Some(n)) => {
            if n.labels().get(labels::TENANT).map(String::as_str) != Some(req.tenant.as_str()) || n.labels().contains_key(labels::PROJECT) {
                bail!("命名空间 {ns} 已属于别的租户或项目，不能作为租户 {} 的租户命名空间；请换一个租户名", req.tenant);
            }
            true
        }
        Ok(None) => false,
        Err(kube::Error::Api(s)) if s.code == 403 => true,
        Err(e) => return Err(e.into()),
    };
    if !exists {
        let body = json!({ "apiVersion": "v1", "kind": "Namespace", "metadata": { "name": ns, "labels": { labels::TENANT: req.tenant } } });
        nss.patch(&ns, &PatchParams::apply(fuheng_api::CLI_MANAGER), &Patch::Apply(&body))
            .await
            .with_context(|| format!("创建命名空间 {ns} 失败"))?;
    }
    let plan = Plan {
        metadata: ObjectMeta {
            name: Some(new_plan_id(rand_u64())),
            namespace: Some(ns.clone()),
            labels: Some(BTreeMap::from([(labels::TENANT.into(), req.tenant.clone())])),
            ..Default::default()
        },
        spec: PlanSpec { requested_by: user.into(), reason, desired: req.desired, delete: req.delete, approval: None },
        status: None,
    };
    Api::<Plan>::namespaced(client.clone(), &ns).create(&PostParams::default(), &plan).await.map_err(|e| match e {
        kube::Error::Api(s) if s.code == 404 => anyhow!("集群里没有计划的定义，请先运行 fuheng install"),
        kube::Error::Api(s) => anyhow!("提交计划被拒绝：{}", s.message),
        other => anyhow!("提交计划失败：{other}"),
    })
}

fn rand_u64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default());
    h.finish()
}

/// 等内核生成计划
pub async fn wait_computed(client: &Client, ns: &str, id: &str) -> Result<Plan> {
    let api: Api<Plan> = Api::namespaced(client.clone(), ns);
    for _ in 0..120 {
        let p = api.get(id).await?;
        if p.status.as_ref().is_some_and(|s| s.state() != "draft") {
            return Ok(p);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    bail!("内核 30 秒内没有生成计划 {id}，请确认内核在运行（kubectl -n fuheng-system get pods）")
}

/// 按编号在所有命名空间里找计划
pub async fn find(client: &Client, id: &str) -> Result<Plan> {
    let all: Api<Plan> = Api::all(client.clone());
    all.list(&ListParams::default().fields(&format!("metadata.name={id}")))
        .await?
        .items
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("找不到计划 {id}"))
}

fn state_zh(s: &str) -> &'static str {
    match s {
        "draft" => "生成中",
        "pending_approval" => "等待批准",
        "approved" => "已批准",
        "rejected" => "已驳回",
        "expired" => "已作废",
        "superseded" => "已作废（对象已被改动）",
        "executing" => "执行中",
        "succeeded" => "已完成",
        "failed" => "失败",
        "rolling_back" => "回滚中",
        "rolled_back" => "已回滚",
        "frozen" => "已冻结",
        _ => "未知",
    }
}

pub fn print_plan(p: &Plan) {
    print!("{}", format_plan(p));
}

/// 计划的文字说明，命令行、MCP 与审批页共用
pub fn format_plan(p: &Plan) -> String {
    use std::fmt::Write;
    let mut o = String::new();
    let st = p.status.clone().unwrap_or_default();
    let _ = writeln!(o, "计划 {}（{}）", p.name_any(), state_zh(st.state()));
    if let Some(s) = &st.scope {
        let _ = writeln!(o, "  范围：租户 {}{}", s.tenant, s.env.as_ref().map(|e| format!("，环境 {e}")).unwrap_or_default());
    }
    if let Some(by) = &st.created_by {
        let _ = writeln!(o, "  提交者：{}{}", by.id, by.on_behalf_of.as_ref().map(|u| format!("（代表 {u}）")).unwrap_or_default());
    }
    if let Some(r) = &st.rollback_of {
        let _ = writeln!(o, "  这是计划 {r} 的回滚计划");
    }
    // 需要人特别留意的变化放在变更清单前面，不会淹没在大量无害改动里
    if let Some(notes) = st.impact.as_ref().and_then(|i| i.notes.as_ref()) {
        let _ = writeln!(o, "  ⚠ 请特别留意：");
        for n in notes.lines() {
            let _ = writeln!(o, "    {n}");
        }
    }
    if !st.changes.is_empty() {
        let _ = writeln!(o, "  变更：");
        for (c, s) in st.changes.iter().zip(&st.steps) {
            let _ = writeln!(o, "    {} [{}] {}（动作类别 {}）", s.id, step_zh(&s.status), c.summary, s.action_class);
        }
    }
    if let Some(i) = &st.impact {
        let _ = writeln!(o, "  影响：{}", i.downtime);
    }
    if let Some(c) = &st.cost {
        let usage: Vec<String> = c
            .usage_delta
            .iter()
            .map(|u| match u.item.as_str() {
                "cpu_core_seconds" => format!("CPU {:+.2} 核", u.quantity / (30.0 * 86400.0)),
                "memory_gb_hours" => format!("内存 {:+.2} GB", u.quantity / (30.0 * 24.0)),
                other => format!("{other} {:+}", u.quantity),
            })
            .collect();
        let _ =
            writeln!(o, "  资源：{}", if usage.is_empty() { "无变化".to_string() } else { usage.join("，") + "（按月持续占用，未计价）" });
    }
    if let Some(r) = &st.risk {
        let lvl = match r.level.as_str() {
            "low" => "低",
            "mid" => "中",
            _ => "高",
        };
        let _ = writeln!(o, "  风险：{lvl}；累计分值 {}{}", r.cumulative_score, if r.escalated { "，已达阈值，升级为人确认" } else { "" });
    }
    if let Some(r) = &st.rollback {
        let _ = writeln!(o, "  回滚：{}", r.note.clone().unwrap_or_else(|| r.method.clone()));
    }
    if let Some(a) = &st.approval {
        let mode = match a.mode.as_str() {
            "human" => "需人确认",
            "policy" => "按策略",
            _ => "自动",
        };
        match &a.approved_by {
            Some(by) => {
                let _ = writeln!(o, "  审批：{mode}，已由 {}（{}）批准", by.id, by.kind);
            }
            None => {
                let _ = writeln!(o, "  审批：{mode}");
            }
        }
    }
    if let Some(h) = &st.hash {
        let _ = writeln!(o, "  哈希：{h}");
    }
    if let Some(m) = &st.message {
        let _ = writeln!(o, "  说明：{m}");
    }
    o
}

/// 计划状态的大白话（审批页给不懂技术的人看）
pub fn state_plain(s: &str) -> &'static str {
    match s {
        "draft" => "正在准备",
        "pending_approval" => "等你确认",
        "approved" | "executing" => "正在做",
        "succeeded" => "已经做好",
        "rejected" => "没有做（没被同意，或准备时发现问题）",
        "expired" | "superseded" => "已过期，没有做",
        "failed" | "rolling_back" | "rolled_back" => "没做成，已恢复到原来的样子",
        "frozen" => "出了问题，需要技术人员处理",
        _ => "状态未知",
    }
}

/// 环境的大白话
pub fn env_plain(env: &str) -> &'static str {
    match env {
        "dev" => "测试版（只给你自己试用，不影响正式用户）",
        "preview" => "预览版（给少数人提前看）",
        "prod" => "正式版（真实用户会用到）",
        _ => "",
    }
}

/// 对象的大白话叫法；数据要看描述里是数据库还是缓存
fn thing_plain(p: &Plan, kind: &str, name: &str) -> &'static str {
    match kind {
        "App" => "网站程序",
        "Route" => "访问网址",
        "Credential" => "密码",
        "Policy" => "使用规则",
        "Data" => {
            let model = p
                .spec
                .desired
                .iter()
                .find(|d| d["kind"] == "Data" && d["metadata"]["name"] == name)
                .and_then(|d| d["spec"]["model"].as_str())
                .unwrap_or_default();
            match model {
                "relational" => "存资料的数据库",
                "kv" => "让网页更快的缓存",
                _ => "存资料的地方",
            }
        }
        _ => "配置",
    }
}

/// 停机影响的大白话（内核给的是技术说法，按已知的几种换掉，不认识的原样保留）
fn downtime_plain(d: &str) -> String {
    d.split('；')
        .map(|x| match x.trim() {
            "无" => "没有影响".to_string(),
            "应用滚动更新，正常情况下无中断" => "更新时网站不会停".to_string(),
            "被删除的应用停止服务" => "删掉的网站会打不开".to_string(),
            "数据库可能短暂中断" => "资料库会短暂停一下，网站可能有几秒打不开".to_string(),
            "被删除的数据对象停止服务，数据保留" => "删掉的资料库停止使用，里面的资料仍然保留".to_string(),
            "副本下限为 0，服务可能中断" => "网站可能会停一段时间".to_string(),
            other => other.to_string(),
        })
        .collect::<Vec<_>>()
        .join("；")
}

/// 计划的大白话说明：做什么、在哪个版本、对用户有没有影响、出问题怎么办、为什么要人确认。
/// 审批页放在最上面，MCP 也带给 AI 助手转述给用户
pub fn plain_summary(p: &Plan) -> String {
    use std::fmt::Write;
    let mut o = String::new();
    let st = p.status.clone().unwrap_or_default();
    let env = st.scope.as_ref().and_then(|s| s.env.clone()).unwrap_or_default();
    let where_ = env_plain(&env);
    if st.rollback_of.is_some() {
        let _ = writeln!(o, "这是一次自动恢复：把上一次没做成的改动撤回到原来的样子。");
    }
    if !where_.is_empty() {
        let _ = writeln!(o, "改的是：{where_}");
    }
    let _ = writeln!(o, "这次要做的事：");
    if st.changes.is_empty() {
        let _ = writeln!(o, "  · 还在准备，稍后再看");
    }
    for c in &st.changes {
        let op = match c.op.as_str() {
            "create" => "新建",
            "update" => "修改",
            "delete" => "删除",
            _ => "调整",
        };
        let _ = writeln!(o, "  · {op}{}「{}」", thing_plain(p, &c.object.kind, &c.object.name), c.object.name);
    }
    if let Some(r) = &p.spec.reason {
        let _ = writeln!(o, "为什么要改：{r}");
    }
    if let Some(i) = &st.impact {
        let _ = writeln!(o, "对正在使用的人：{}", downtime_plain(&i.downtime));
        if let Some(n) = &i.notes {
            let _ = writeln!(o, "⚠ 需要特别注意：{}", n.lines().collect::<Vec<_>>().join("；"));
        }
    }
    let _ = writeln!(o, "如果出了问题：平台会自动恢复到这次改动之前的样子。");
    if st.state() == "pending_approval" {
        let why = if env == "prod" {
            "这是正式版，真实用户会用到，所以要你点头"
        } else if st.risk.as_ref().is_some_and(|r| r.escalated) {
            "这次一下子改的东西比较多，所以要你点头"
        } else {
            "按你们定的规则，这类改动要你点头"
        };
        let _ = writeln!(o, "为什么要你确认：{why}。AI 助手不能替你同意。");
    }
    o
}

fn step_zh(s: &str) -> &'static str {
    match s {
        "pending" => "待执行",
        "running" => "执行中",
        "succeeded" => "完成",
        "failed" => "失败",
        "skipped" => "跳过",
        "rolled_back" => "已回滚",
        _ => "未知",
    }
}

/// 写入批准或驳回。准入策略核对 by 是本人且不是服务账号；内核核对哈希
pub async fn decide(client: &Client, p: &Plan, user: &str, approve: bool, comment: Option<String>) -> Result<()> {
    let st = p.status.clone().unwrap_or_default();
    if st.state() != "pending_approval" {
        bail!("计划 {} 处于“{}”，不需要批准", p.name_any(), state_zh(st.state()));
    }
    let hash = st.hash.clone().ok_or_else(|| anyhow!("计划还没有哈希"))?;
    let d = Decision { decision: if approve { "approve" } else { "reject" }.into(), hash, by: user.into(), comment };
    let api: Api<Plan> = Api::namespaced(client.clone(), &p.namespace().unwrap_or_default());
    api.patch(&p.name_any(), &PatchParams::default(), &Patch::Merge(json!({ "spec": { "approval": d } }))).await.map_err(|e| match e {
        kube::Error::Api(s) => anyhow!("{}被拒绝：{}", if approve { "批准" } else { "驳回" }, s.message),
        other => anyhow!("写入失败：{other}"),
    })?;
    println!("已{}计划 {}", if approve { "批准" } else { "驳回" }, p.name_any());
    Ok(())
}

/// 等计划结束，步骤变化时打印。返回计划是否成功
pub async fn wait_done(client: &Client, p: &Plan, timeout: u64) -> Result<bool> {
    let api: Api<Plan> = Api::namespaced(client.clone(), &p.namespace().unwrap_or_default());
    let id = p.name_any();
    let start = std::time::Instant::now();
    let mut last = String::new();
    loop {
        let cur = api.get(&id).await?;
        let st: PlanStatus = cur.status.clone().unwrap_or_default();
        let line = format!("{}{}", state_zh(st.state()), st.message.as_ref().map(|m| format!("：{m}")).unwrap_or_default());
        if line != last {
            println!("[{:>5.1}s] 计划 {id} {line}", start.elapsed().as_secs_f32());
            last = line;
        }
        match st.state() {
            "succeeded" => return Ok(true),
            // 批准已写入而内核还没处理时继续等；没人批准才返回
            "pending_approval" if cur.spec.approval.is_none() => {
                println!("计划需要人确认：fuheng plan approve {id}");
                return Ok(false);
            }
            s if is_final(s) => return Ok(false),
            _ => {}
        }
        if start.elapsed() > Duration::from_secs(timeout) {
            println!("等待超时（{timeout} 秒）：计划 {id}");
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

pub fn print_list(plans: &[Plan]) {
    if plans.is_empty() {
        println!("没有计划");
        return;
    }
    let mut rows: Vec<[String; 5]> = plans
        .iter()
        .map(|p| {
            let st = p.status.clone().unwrap_or_default();
            [
                p.name_any(),
                state_zh(st.state()).to_string(),
                st.approval.as_ref().map(|a| a.mode.clone()).unwrap_or_default(),
                st.created_at.clone().unwrap_or_default(),
                st.changes.iter().map(|c| c.summary.clone()).collect::<Vec<_>>().join("；"),
            ]
        })
        .collect();
    rows.sort_by(|a, b| b[3].cmp(&a[3]));
    let head = ["计划", "状态", "审批", "生成时间", "变更"];
    let w: Vec<usize> =
        (0..4).map(|i| rows.iter().map(|r| display_width(&r[i])).chain([display_width(head[i])]).max().unwrap_or(0)).collect();
    let line = |c: [&str; 5]| {
        let mut s = String::new();
        for (i, x) in c.iter().enumerate() {
            s.push_str(x);
            if i < 4 {
                s.push_str(&" ".repeat(w[i] - display_width(x) + 2));
            }
        }
        println!("{}", s.trim_end());
    };
    line(head);
    for r in &rows {
        line([&r[0], &r[1], &r[2], &r[3], &r[4]]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(n: &str) -> Value {
        json!({ "kind": "App", "metadata": { "name": n } })
    }

    #[test]
    fn plain_summary_has_no_jargon() {
        let p: Plan = serde_json::from_value(json!({
            "apiVersion": "fuheng.dev/v0", "kind": "Plan", "metadata": { "name": "plan-a", "namespace": "f-acme" },
            "spec": { "requestedBy": "x", "desired": [
                { "kind": "Data", "metadata": { "name": "messages-db" }, "spec": { "model": "relational" } },
                { "kind": "Data", "metadata": { "name": "cache" }, "spec": { "model": "kv" } } ] },
            "status": { "status": "pending_approval", "scope": { "tenant": "acme", "env": "prod" },
                "changes": [
                    { "object": { "kind": "App", "name": "guestbook" }, "op": "create", "summary": "新建 App guestbook" },
                    { "object": { "kind": "Data", "name": "messages-db" }, "op": "create", "summary": "" },
                    { "object": { "kind": "Data", "name": "cache" }, "op": "create", "summary": "" },
                    { "object": { "kind": "Route", "name": "guestbook" }, "op": "create", "summary": "" } ],
                "impact": { "objects": [], "downtime": "无" } }
        }))
        .unwrap();
        let s = plain_summary(&p);
        for w in [
            "新建网站程序「guestbook」",
            "存资料的数据库「messages-db」",
            "缓存「cache」",
            "访问网址",
            "正式版",
            "要你点头",
            "没有影响",
            "改的是：正式版",
        ] {
            assert!(s.contains(w), "缺少 {w}：\n{s}");
        }
        for jargon in ["App", "Data", "Route", "prod", "哈希", "命名空间", "回滚"] {
            assert!(!s.contains(jargon), "出现术语 {jargon}：\n{s}");
        }
        assert_eq!(state_plain("rolled_back"), "没做成，已恢复到原来的样子");
    }

    #[test]
    fn groups_by_tenant_and_env_and_attaches_envless() {
        let g = group(
            vec![
                ("acme".into(), Some("dev".into()), doc("a")),
                ("acme".into(), None, doc("cred")),
                ("globex".into(), Some("prod".into()), doc("b")),
                ("globex".into(), Some("dev".into()), doc("c")),
                ("globex".into(), None, doc("cred2")),
            ],
            vec![],
        );
        let acme: Vec<&Request> = g.iter().filter(|r| r.tenant == "acme").collect();
        assert_eq!(acme.len(), 1, "acme 的凭证并入唯一的 dev 组");
        assert_eq!(acme[0].desired.len(), 2);
        // globex 有两个环境，凭证单独成组
        assert_eq!(g.iter().filter(|r| r.tenant == "globex").count(), 3);
    }
}
