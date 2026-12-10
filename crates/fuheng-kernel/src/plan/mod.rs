// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 计划：生成、审批、执行、回滚（架构文档 5.2）。
//!
//! 状态流转：生成 → pending_approval（需人确认）或 approved（策略放行）→ executing →
//! succeeded；任一步骤失败 → 生成回滚计划并执行（rolling_back）→ rolled_back，
//! 回滚也失败则 frozen，涉及的对象被冻结，等人处理。
//! 执行器无状态：每次协调都从计划的 status 接着走，内核重启后从断点继续。

pub mod assemble;

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use fuheng_api::{
    App, Data, KERNEL_MANAGER, KindInfo,
    actions::Registry,
    audit,
    describe::{self, Target},
    kinds, labels,
    naming::{project_namespace, tenant_namespace},
    plan::{
        AGENT_ROLE, Actor, Approval, DeleteRef, FROZEN_ANNOTATION, ON_BEHALF_OF_ANNOTATION, PLAN_STEP_ANNOTATION, Plan, PlanSpec,
        PlanStatus, ROLLBACK_OF_LABEL, is_final, new_plan_id,
    },
};
use k8s_openapi::api::{
    core::v1::{Namespace, ServiceAccount},
    rbac::v1::{RoleBinding, RoleRef},
};
use kube::{
    Client, ResourceExt,
    api::{
        Api, ApiResource, DeleteParams, DynamicObject, GroupVersionKind, ListParams, ObjectMeta, Patch, PatchParams, PostParams,
        ValidationDirective,
    },
    runtime::controller::Action,
};
use serde_json::{Value, json};
use tracing::info;

use crate::common::{Ctx, Error, write_status};
use assemble::{ApprovalRule, Inputs, Item};

/// 内核在 K8s 里的身份；回滚计划以它的名义提交
pub const KERNEL_USER: &str = "system:serviceaccount:fuheng-system:fuheng-kernel";
const PLAN_TTL_SECS: i64 = 24 * 3600;

pub(crate) fn ar(kind: &KindInfo) -> ApiResource {
    ApiResource::from_gvk_with_plural(&GroupVersionKind::gvk(fuheng_api::GROUP, fuheng_api::VERSION, kind.kind), kind.plural)
}

pub(crate) fn objects(client: &Client, ns: &str, kind: &KindInfo) -> Api<DynamicObject> {
    Api::namespaced_with(client.clone(), ns, &ar(kind))
}

pub(crate) fn kind_of(name: &str) -> Option<&'static KindInfo> {
    kinds::KINDS.iter().find(|k| k.kind == name)
}

/// 删除请求对应的命名空间
fn namespace_of(tenant: &str, kind: &KindInfo, project: Option<&str>, env: Option<&str>) -> Option<String> {
    match kind.scope {
        fuheng_api::Scope::Tenant => Some(tenant_namespace(tenant)),
        fuheng_api::Scope::Project => Some(project_namespace(tenant, project?, env?)),
    }
}

// ---------- 时间 ----------

pub fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or_default()
}

/// RFC 3339（UTC）
pub fn rfc3339(secs: i64) -> String {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    // 由天数推公历日期（Howard Hinnant 的算法）
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

pub fn parse_rfc3339(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20 {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hh, mm, ss) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + hh * 3600 + mm * 60 + ss)
}

// ---------- 协调 ----------

pub async fn reconcile(plan: Arc<Plan>, ctx: Arc<Ctx>) -> Result<Action, Error> {
    let st = plan.status.clone().unwrap_or_default();
    match st.state() {
        "draft" => compute(&plan, &ctx).await,
        "pending_approval" => decide(&plan, &ctx, st).await,
        "approved" => start(&plan, &ctx, st).await,
        "executing" => step(&plan, &ctx, st).await,
        "rolling_back" => watch_rollback(&plan, &ctx, st).await,
        _ => Ok(Action::await_change()),
    }
}

/// 计划是不是某个计划的回滚：只认内核自己生成的回滚计划。
/// 标签任何提交者都能写，不核对提交者，Agent 就能给自己的计划贴上回滚标签换取自动放行
fn rollback_parent(plan: &Plan) -> Option<String> {
    (plan.spec.requested_by == KERNEL_USER).then(|| plan.labels().get(ROLLBACK_OF_LABEL).cloned()).flatten()
}

async fn save(ctx: &Ctx, plan: &Plan, st: PlanStatus) -> Result<(), Error> {
    let before = plan.status.as_ref().map(|s| s.state()).unwrap_or("draft");
    write_status(&ctx.client, plan, plan.status.as_ref(), &st).await?;
    // 状态每变一次记一条审计（G-04）：谁提交、谁批准或驳回、执行和回滚的结果
    if st.state() != before {
        crate::audit::record(plan_record(plan, before, &st)).await;
    }
    Ok(())
}

/// 计划从 before 变到 st 这一步的审计记录
fn plan_record(plan: &Plan, before: &str, st: &PlanStatus) -> audit::Record {
    let to_actor = |a: &Actor| audit::Actor { kind: a.kind.clone(), id: a.id.clone(), on_behalf_of: a.on_behalf_of.clone() };
    let system = audit::Actor { kind: "system".into(), id: KERNEL_USER.into(), on_behalf_of: None };
    let requester = st.created_by.as_ref().map(to_actor).unwrap_or_else(|| audit::Actor {
        kind: if plan.spec.requested_by == KERNEL_USER { "system" } else { "human" }.into(),
        id: plan.spec.requested_by.clone(),
        on_behalf_of: None,
    });
    let now = st.state();
    let (actor, action, result) = match (before, now) {
        ("draft", "pending_approval") => (requester, "plan.submit", "queued"),
        ("draft", "approved") => (requester, "plan.submit", "allowed"),
        ("draft", "rejected") => (requester, "plan.submit", "denied"),
        ("draft", "succeeded") => (requester, "plan.submit", "succeeded"),
        (_, "approved") => {
            (st.approval.as_ref().and_then(|a| a.approved_by.as_ref()).map(to_actor).unwrap_or(system), "plan.approve", "allowed")
        }
        (_, "rejected") => {
            let by = plan.spec.approval.as_ref().filter(|d| d.decision == "reject").map(|d| audit::Actor {
                kind: "human".into(),
                id: d.by.clone(),
                on_behalf_of: None,
            });
            (by.unwrap_or(system), "plan.reject", "denied")
        }
        (_, "expired" | "superseded") => (system, "plan.void", "denied"),
        (_, "executing") => (system, "plan.execute", "allowed"),
        (_, "succeeded") => (system, "plan.execute", "succeeded"),
        (_, "failed") => (system, "plan.execute", "failed"),
        (_, "rolling_back") => (system, "plan.rollback", "queued"),
        (_, "rolled_back") => (system, "plan.rollback", "succeeded"),
        (_, "frozen") => (system, "plan.freeze", "failed"),
        (_, _) => (system, "plan.update", "queued"),
    };
    let tenant = st.scope.as_ref().map(|s| s.tenant.clone()).or_else(|| plan.labels().get(labels::TENANT).cloned());
    let scope = audit::Scope {
        scope: tenant.is_none().then(|| "platform".into()),
        tenant,
        project: st.scope.as_ref().and_then(|s| s.project.clone()),
        env: st.scope.as_ref().and_then(|s| s.env.clone()),
    };
    let mut r = audit::Record::new(scope, actor, action, result);
    let id = st.id.clone().unwrap_or_else(|| plan.name_any());
    let mode = st.approval.as_ref().map(|a| a.mode.as_str()).filter(|_| action == "plan.submit" && result == "allowed");
    let reason = [mode.map(|m| format!("审批方式 {m}，自动批准")), st.message.clone()].into_iter().flatten().collect::<Vec<_>>().join("；");
    match &st.hash {
        Some(h) => r.plan = Some(audit::PlanRef { id, hash: h.clone() }),
        None => r.reason = Some(format!("计划 {id}")),
    }
    if !reason.is_empty() {
        r.reason = Some(match r.reason.take() {
            Some(p) => format!("{p}：{reason}"),
            None => reason,
        });
    }
    r
}

/// 计划无法生成：直接驳回并说明原因
async fn refuse(ctx: &Ctx, plan: &Plan, msg: String) -> Result<Action, Error> {
    let st = PlanStatus {
        id: Some(plan.name_any()),
        status: Some("rejected".into()),
        message: Some(format!("内核未生成计划：{msg}")),
        observed_generation: plan.metadata.generation,
        ..Default::default()
    };
    save(ctx, plan, st).await?;
    Ok(Action::await_change())
}

/// 解析请求里的描述
fn targets_of(spec: &PlanSpec) -> Result<Vec<Target>, String> {
    spec.desired.iter().enumerate().map(|(i, d)| describe::to_target(d).map_err(|e| format!("第 {} 份描述：{e}", i + 1))).collect()
}

fn dry_run_error(e: kube::Error, what: &str) -> String {
    match e {
        kube::Error::Api(s) => {
            let fields: Vec<&str> = s
                .message
                .split(['(', ')', ',', ';'])
                .filter_map(|p| p.trim().strip_suffix(": field not declared in schema"))
                .map(|f| f.rsplit(' ').next().unwrap_or(f))
                .collect();
            if fields.is_empty() {
                format!("{what} 被拒绝：{}", s.message)
            } else {
                format!("{what} 有契约未定义的字段 {}", fields.join("、"))
            }
        }
        other => format!("{what} 校验失败：{other}"),
    }
}

async fn compute(plan: &Plan, ctx: &Ctx) -> Result<Action, Error> {
    let client = &ctx.client;
    let id = plan.name_any();
    let Some(tenant) = plan.labels().get(labels::TENANT).cloned() else {
        return refuse(ctx, plan, format!("计划缺少 {} 标签", labels::TENANT)).await;
    };
    if plan.namespace().as_deref() != Some(tenant_namespace(&tenant).as_str()) {
        return refuse(ctx, plan, "计划必须提交到租户自己的命名空间".into()).await;
    }
    if let Some(m) = foreign_namespace(client, &tenant_namespace(&tenant), &tenant).await? {
        return refuse(ctx, plan, m).await;
    }
    let targets = match targets_of(&plan.spec) {
        Ok(t) => t,
        Err(e) => return refuse(ctx, plan, e).await,
    };
    let reg = Registry::load();
    let mut envs = std::collections::BTreeSet::new();
    let mut items = Vec::new();
    let mut unsupported = Vec::new();
    let mut invalid = Vec::new();
    // 跨项目的依赖（契约 KN-20）：(对象, 本项目, 对象名, 被依赖的项目, 被依赖的对象)，等收齐本计划里的 network 规则后核对
    let mut cross: Vec<(String, String, String, String, String)> = Vec::new();
    let mut plan_rules: Vec<crate::tenancy::Allow> = Vec::new();

    for t in &targets {
        let l = t.object["metadata"]["labels"].as_object().cloned().unwrap_or_default();
        if l.get(labels::TENANT).and_then(Value::as_str) != Some(tenant.as_str()) {
            return refuse(ctx, plan, format!("{} 不属于租户 {tenant}，一个计划只能涉及一个租户", t.display())).await;
        }
        let project = l.get(labels::PROJECT).and_then(Value::as_str).map(String::from);
        let env = l.get(labels::ENV).and_then(Value::as_str).map(String::from);
        if t.kind.scope == fuheng_api::Scope::Project {
            envs.extend(env.clone());
        }
        let api = objects(client, &t.namespace, t.kind);
        let current = api.get_opt(&t.name).await?;
        if let Some(c) = &current
            && let Some(f) = c.annotations().get(FROZEN_ANNOTATION)
        {
            return refuse(ctx, plan, format!("{} 已因计划 {f} 回滚失败而冻结，需人工处理后解除", t.display())).await;
        }
        if let Some(m) = foreign_namespace(client, &t.namespace, &tenant).await? {
            return refuse(ctx, plan, format!("{}：{m}", t.display())).await;
        }
        // 用服务端试运行校验描述，并得到补上默认值之后的样子，用来判断是否真有变化
        let ns_exists = Api::<Namespace>::all(client.clone()).get_opt(&t.namespace).await?.is_some();
        let check_ns = if ns_exists { t.namespace.clone() } else { tenant_namespace(&tenant) };
        let mut pp = PatchParams::apply(KERNEL_MANAGER).force().dry_run();
        pp.field_validation = Some(ValidationDirective::Strict);
        let mut probe = t.object.clone();
        probe["metadata"]["namespace"] = json!(check_ns);
        let dry = match objects(client, &check_ns, t.kind).patch(&t.name, &pp, &Patch::Apply(&probe)).await {
            Ok(d) => serde_json::to_value(d).unwrap_or_default(),
            Err(e) => return refuse(ctx, plan, dry_run_error(e, &t.display())).await,
        };
        match t.kind.kind {
            "App" => {
                if let Ok(app) = serde_json::from_value::<App>(dry.clone())
                    && let Err(crate::workload::Unsupported(m)) = crate::workload::check_supported(&app)
                {
                    unsupported.push(format!("{}：{m}", t.display()));
                }
            }
            "Data" => {
                if let Ok(data) = serde_json::from_value::<Data>(dry.clone()) {
                    if let Err(m) = crate::data::check_supported(&data) {
                        unsupported.push(format!("{}：{m}", t.display()));
                    }
                    let cap = format!("data.{}", data.spec.model);
                    if ctx.providers.find(&cap, &data.spec.protocol).await?.is_none() {
                        unsupported.push(format!("{}：没有提供 {cap}（协议 {}）的能力包", t.display(), data.spec.protocol));
                    }
                    // 要恢复的备份须在本租户某个 Data 的状态里、且没被验证判为不可用（契约 L13、KN-19）。
                    // 已恢复过同一个值的不再检查：那一步不会再执行
                    if let Some(r) = &data.spec.restore {
                        let done =
                            current.as_ref().and_then(|c| c.data["status"]["restored"]["backup"].as_str()).is_some_and(|b| b == r.backup);
                        if !done {
                            let lp = kube::api::ListParams::default().labels(&format!("{}={tenant}", labels::TENANT));
                            let all: BTreeMap<String, fuheng_api::data::DataStatus> = Api::<Data>::all(client.clone())
                                .list(&lp)
                                .await?
                                .items
                                .into_iter()
                                .filter_map(|d| Some((format!("{}/{}", d.namespace()?, d.name_any()), d.status?)))
                                .collect();
                            if let Err(m) = crate::backup::check_restore_source(&r.backup, &all) {
                                unsupported.push(format!("{}：{m}", t.display()));
                            }
                        }
                    }
                }
            }
            "Policy" => {
                plan_rules.extend(
                    crate::tenancy::allows_of(&dry["spec"]).into_iter().filter(|a| a.from.tenant == tenant && a.to.tenant == tenant),
                );
                let foreign: Vec<_> = crate::tenancy::allows_of(&dry["spec"])
                    .into_iter()
                    .filter(|a| !crate::tenancy::own_rule(&tenant, a))
                    .map(|a| format!("{} → {}", a.from.tenant, a.to.tenant))
                    .collect();
                if !foreign.is_empty() {
                    unsupported.push(format!(
                        "{}：放行规则至少一端要是本租户 {tenant}，不能替别的租户声明（{}）",
                        t.display(),
                        foreign.join("、")
                    ));
                }
            }
            "Route" => {
                if let Ok(r) = serde_json::from_value::<fuheng_api::Route>(dry.clone())
                    && let Err(m) = crate::route::check_supported(&r)
                {
                    unsupported.push(format!("{}：{m}", t.display()));
                }
                if let Some(host) = dry["spec"]["http"]["host"].as_str()
                    && let Some(m) = crate::route::host_conflict(ctx, &tenant, &t.namespace, &t.name, host).await?
                {
                    invalid.push(format!("{}：{m}", t.display()));
                }
            }
            "Agent" if dry["spec"]["type"] == "operations" => {
                invalid.push(format!("{}：operations 类型的 Agent 只能在平台作用域声明，不能出现在租户里（R8）", t.display()));
            }
            _ => {}
        }
        if matches!(t.kind.kind, "App" | "Job") {
            let own = project.clone().unwrap_or_default();
            for d in dry["spec"]["dependsOn"].as_array().into_iter().flatten() {
                if let Some(p) = d["project"].as_str().filter(|p| *p != own) {
                    let what = format!("{} {}", d["kind"].as_str().unwrap_or_default(), d["name"].as_str().unwrap_or_default());
                    cross.push((t.display(), own.clone(), t.name.clone(), p.to_string(), what));
                }
            }
        }
        if matches!(t.kind.kind, "App" | "Data" | "Job" | "Model") {
            for f in zero_resources(&dry["spec"]["resources"]) {
                invalid.push(format!("{}：resources.{f} 不能为 0（不写则用默认值）", t.display()));
            }
        }
        if t.kind.kind == "Policy" && dry["spec"]["type"] == "approval" {
            invalid.extend(loosened_rules(&reg, &dry["spec"]).into_iter().map(|m| format!("{}：{m}", t.display())));
        }
        let previous = current.map(|c| serde_json::to_value(c).unwrap_or_default());
        let unchanged = previous.as_ref().is_some_and(|p| {
            p["spec"] == dry["spec"]
                && p["metadata"]["labels"] == dry["metadata"]["labels"]
                && p["metadata"]["annotations"][labels::ALIASES] == dry["metadata"]["annotations"][labels::ALIASES]
        });
        if unchanged {
            continue;
        }
        let reaches =
            if t.kind.kind == "Credential" && previous.is_some() { credential_users(client, &tenant, &t.name).await? } else { Vec::new() };
        let mut notes = Vec::new();
        if t.kind.kind == "App"
            && let (Some(p), Some(img)) = (&previous, dry["spec"]["source"]["image"].as_str())
        {
            let recs: Vec<fuheng_api::app::ImageRecord> = serde_json::from_value(p["status"]["images"].clone()).unwrap_or_default();
            notes.extend(crate::image::retag_note(img, &recs).await);
        }
        items.push(Item {
            kind: t.kind.kind.into(),
            name: t.name.clone(),
            project,
            env,
            op: if previous.is_some() { "update" } else { "create" },
            desired: Some(t.object.clone()),
            normalized: Some(dry),
            previous,
            notes,
            reaches,
        });
    }
    if !cross.is_empty() {
        let mut rules = crate::tenancy::tenant_rules(client, &tenant).await?;
        rules.extend(plan_rules);
        for (who, own, name, to, what) in &cross {
            if !crate::tenancy::grants_project(&rules, &tenant, own, Some(name), to) {
                invalid.push(format!(
                    "{who}：依赖项目 {to} 的 {what}。跨项目访问须租户管理员先用 network 类型的 Policy 放行（from 项目 {own}、to 项目 {to}），                     目前没有这样的规则；平台不会把别的项目的连接信息和账号交给它（KN-20）"
                ));
            }
        }
    }
    if !invalid.is_empty() {
        return refuse(ctx, plan, format!("计划违反平台规则。{}", invalid.join("；"))).await;
    }
    if !unsupported.is_empty() {
        return refuse(ctx, plan, format!("计划里有当前版本做不到的写法。{}", unsupported.join("；"))).await;
    }

    for d in &plan.spec.delete {
        let Some(kind) = kind_of(&d.kind) else {
            return refuse(ctx, plan, format!("未知的对象种类 {}", d.kind)).await;
        };
        let Some(ns) = namespace_of(&tenant, kind, d.project.as_deref(), d.env.as_deref()) else {
            return refuse(ctx, plan, format!("删除 {} {} 需要写明 project 和 env", d.kind, d.name)).await;
        };
        if kind.scope == fuheng_api::Scope::Project {
            envs.extend(d.env.clone());
        }
        let Some(current) = objects(client, &ns, kind).get_opt(&d.name).await? else { continue };
        if let Some(f) = current.annotations().get(FROZEN_ANNOTATION) {
            return refuse(ctx, plan, format!("{} {} 已因计划 {f} 回滚失败而冻结", d.kind, d.name)).await;
        }
        items.push(Item {
            kind: d.kind.clone(),
            name: d.name.clone(),
            project: d.project.clone(),
            env: d.env.clone(),
            op: "delete",
            desired: None,
            normalized: None,
            previous: Some(serde_json::to_value(current).unwrap_or_default()),
            notes: dependents(client, &tenant, &d.kind, &d.name, d.project.as_deref(), d.env.as_deref()).await?,
            reaches: if d.kind == "Credential" { credential_users(client, &tenant, &d.name).await? } else { Vec::new() },
        });
    }
    if envs.len() > 1 {
        return refuse(ctx, plan, format!("一个计划只能涉及一个环境，这里有 {}", envs.into_iter().collect::<Vec<_>>().join("、"))).await;
    }
    let over = match quota_violations(client, &ctx.providers, &tenant, &items, plan).await? {
        Ok(v) => v,
        Err(why) => {
            return refuse(
                ctx,
                plan,
                format!(
                    "无法核对租户 {tenant} 的配额：{why}。请确认能力包在运行，或在描述里写明数据对象的资源（cpu、memory、targets.size）"
                ),
            )
            .await;
        }
    };
    if !over.is_empty() {
        return refuse(ctx, plan, format!("超出租户 {tenant} 的配额：{}。请调小资源或副本数，或请租户管理员调整配额", over.join("；")))
            .await;
    }
    let now = unix_now();
    if items.is_empty() {
        let st = PlanStatus {
            id: Some(id),
            status: Some("succeeded".into()),
            message: Some("没有需要变更的内容：集群里的对象已与描述一致".into()),
            created_at: Some(rfc3339(now)),
            observed_generation: plan.metadata.generation,
            ..Default::default()
        };
        save(ctx, plan, st).await?;
        return Ok(Action::await_change());
    }
    assemble::order(&mut items);

    let rules = approval_rules(client, &tenant).await?;
    let recent = recent_auto_score(client, plan, &reg, now).await?;
    let requested = &plan.spec.requested_by;
    let actor_kind = if requested == KERNEL_USER {
        "system"
    } else if requested.starts_with("system:serviceaccount:") {
        "agent"
    } else {
        "human"
    };
    let inputs = Inputs {
        registry: &reg,
        id: id.clone(),
        tenant: tenant.clone(),
        env: envs.into_iter().next(),
        created_by: Actor { kind: actor_kind.into(), id: requested.clone(), on_behalf_of: on_behalf_of(client, requested).await? },
        now: rfc3339(now),
        expires_at: rfc3339(now + PLAN_TTL_SECS),
        rules,
        recent_auto_score: recent,
        rollback_of: rollback_parent(plan),
        desired: plan.spec.desired.clone(),
        delete: serde_json::to_value(&plan.spec.delete).unwrap_or_default(),
    };
    let mut st = assemble::assemble(&inputs, &items);
    st.observed_generation = plan.metadata.generation;
    info!(plan = %id, status = st.state(), steps = st.steps.len(), "计划已生成");
    save(ctx, plan, st).await?;
    Ok(Action::requeue(Duration::from_millis(300)))
}

/// Agent 代表的用户：取自其服务账号上的注解（由 fuheng agent create 写入）
async fn on_behalf_of(client: &Client, user: &str) -> Result<Option<String>, Error> {
    let Some(rest) = user.strip_prefix("system:serviceaccount:") else { return Ok(None) };
    let Some((ns, name)) = rest.split_once(':') else { return Ok(None) };
    let sa = Api::<ServiceAccount>::namespaced(client.clone(), ns).get_opt(name).await?;
    Ok(sa.and_then(|s| s.annotations().get(ON_BEHALF_OF_ANNOTATION).cloned()))
}

/// 让租户的 Agent（fuheng agent create 建立的服务账号，逐个列出，不含租户命名空间里的其他服务账号；
/// M1 评审 G-01）在该命名空间里能查看对象、提交计划（读日志另按数据分级授予，见 tenancy.rs）
pub async fn grant_agents(client: &Client, ns: &str, tenant: &str) -> Result<(), Error> {
    let subjects = fuheng_api::agent::subjects(client, tenant).await?;
    let rb = RoleBinding {
        metadata: ObjectMeta {
            name: Some(AGENT_ROLE.into()),
            namespace: Some(ns.into()),
            labels: Some(BTreeMap::from([(labels::MANAGED_BY.into(), KERNEL_MANAGER.into())])),
            ..Default::default()
        },
        role_ref: RoleRef { api_group: Some("rbac.authorization.k8s.io".into()), kind: "ClusterRole".into(), name: AGENT_ROLE.into() },
        subjects: Some(subjects),
    };
    Api::<RoleBinding>::namespaced(client.clone(), ns)
        .patch(AGENT_ROLE, &PatchParams::apply(KERNEL_MANAGER).force(), &Patch::Apply(&rb))
        .await?;
    Ok(())
}

/// 按租户的 quota 策略核对这次变更（H3 的"超配额"在计划阶段拦下）。
/// 外层错误是读集群失败；内层 Err 是取不到能力包声明的默认规格（契约 K10），计划应拒绝生成
async fn quota_violations(
    client: &Client,
    providers: &crate::provider::Providers,
    tenant: &str,
    items: &[Item],
    this: &Plan,
) -> Result<Result<Vec<String>, String>, Error> {
    use std::collections::BTreeMap;
    let selector = ListParams::default().labels(&format!("{}={tenant}", labels::TENANT));
    let key_of = |i: &Item| {
        let kind = kind_of(&i.kind)?;
        Some((i.kind.clone(), namespace_of(tenant, kind, i.project.as_deref(), i.env.as_deref())?, i.name.clone()))
    };
    // 策略：集群里现有的，叠加这次计划里新写或删除的
    let mut policies: BTreeMap<String, Value> = BTreeMap::new();
    let pk = kind_of("Policy").expect("Policy");
    for p in objects(client, &tenant_namespace(tenant), pk).list(&ListParams::default()).await?.items {
        policies.insert(p.name_any(), p.data["spec"].clone());
    }
    for i in items.iter().filter(|i| i.kind == "Policy") {
        match &i.normalized {
            Some(n) => policies.insert(i.name.clone(), n["spec"].clone()),
            None => policies.remove(&i.name),
        };
    }
    let limits = crate::quota::merge_limits(policies.values());
    if limits.is_empty() {
        return Ok(Ok(Vec::new()));
    }
    let mut before = BTreeMap::new();
    // 已经交给过提供者的 Data：实例绑定在创建它的能力包上（K8），按它的声明估算
    let mut recorded: BTreeMap<(String, String, String), String> = BTreeMap::new();
    for kind in ["App", "Data"] {
        let k = kind_of(kind).expect("种类");
        for o in Api::<DynamicObject>::all_with(client.clone(), &ar(k)).list(&selector).await?.items {
            let key = (kind.to_string(), o.namespace().unwrap_or_default(), o.name_any());
            if let Some(p) = o.data["status"]["provider"].as_str().filter(|p| !p.is_empty()) {
                recorded.insert(key.clone(), p.to_string());
            }
            before.insert(key, o.data["spec"].clone());
        }
    }
    // 同租户里还没执行完的计划（待批准、已批准、执行中）视同已经生效：
    // 否则两个各自不超、合起来超的计划都能通过这一关
    let plans: Api<Plan> = Api::namespaced(client.clone(), &tenant_namespace(tenant));
    for p in plans.list(&ListParams::default()).await?.items {
        let st = p.status.as_ref().and_then(|s| s.status.clone()).unwrap_or_default();
        // 还没生成完的计划（几乎同时提交的）按创建先后：先提交的算进后提交的，反过来不算
        let earlier = (p.creation_timestamp(), p.name_any()) < (this.creation_timestamp(), this.name_any());
        let in_flight = matches!(st.as_str(), "pending_approval" | "approved" | "executing") || (st.is_empty() && earlier);
        if p.name_any() == this.name_any() || !in_flight {
            continue;
        }
        for d in &p.spec.desired {
            if let Ok(t) = describe::to_target(d)
                && matches!(t.kind.kind, "App" | "Data")
            {
                before.insert((t.kind.kind.to_string(), t.namespace.clone(), t.name.clone()), t.object["spec"].clone());
            }
        }
        for d in &p.spec.delete {
            if let (Some(k), true) = (kind_of(&d.kind), matches!(d.kind.as_str(), "App" | "Data"))
                && let Some(ns) = namespace_of(tenant, k, d.project.as_deref(), d.env.as_deref())
            {
                before.remove(&(d.kind.clone(), ns, d.name.clone()));
            }
        }
    }
    let mut after = before.clone();
    for i in items.iter().filter(|i| matches!(i.kind.as_str(), "App" | "Data")) {
        let Some(key) = key_of(i) else { continue };
        match &i.normalized {
            Some(n) => after.insert(key, n["spec"].clone()),
            None => after.remove(&key),
        };
    }
    // 用到默认规格的 Data，按"创建它的能力包"或"新建时的默认能力包"查声明，每个能力包只问一次
    let provider_of = |key: &(String, String, String), spec: &Value| {
        recorded.get(key).cloned().unwrap_or_else(|| {
            format!("data.{}.{}", spec["model"].as_str().unwrap_or_default(), spec["protocol"].as_str().unwrap_or_default())
        })
    };
    let mut declared: BTreeMap<String, Result<(String, crate::provider::Declared), String>> = BTreeMap::new();
    for (key, spec) in before.iter().chain(after.iter()) {
        if key.0 == "Data"
            && crate::quota::needs_defaults(spec)
            && let std::collections::btree_map::Entry::Vacant(slot) = declared.entry(provider_of(key, spec))
        {
            let d = providers.declared(slot.key()).await;
            slot.insert(d);
        }
    }
    let default_of = |key: &(String, String, String), spec: &Value, placement: crate::quota::Placement| {
        let name = provider_of(key, spec);
        let (pkg, d) = declared.get(&name).cloned().unwrap_or_else(|| Err(format!("没有查 {name} 的默认规格")))?;
        d.get(placement.as_str())
            .copied()
            .ok_or_else(|| format!("能力包 {pkg} 没有声明 {} 实例的默认规格（{} 要用）", placement.as_str(), key.2))
    };
    let usage = crate::quota::tenant_usage(&before, default_of).and_then(|b| Ok((b, crate::quota::tenant_usage(&after, default_of)?)));
    Ok(usage.map(|(b, a)| crate::quota::violations(b, a, limits)))
}

/// 资源请求写成 0（如 cpu: "0"、memory: "0Mi"）：等于不保证任何资源，又会被当成"写了值"而不补默认值
fn zero_resources(res: &Value) -> Vec<&'static str> {
    let zero = |s: &str| {
        let num: String = s.trim().chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
        !num.is_empty() && num.parse::<f64>().is_ok_and(|n| n == 0.0)
    };
    ["cpu", "memory"]
        .into_iter()
        .filter(|f| match &res[*f] {
            Value::String(s) => zero(s),
            Value::Number(n) => n.as_f64() == Some(0.0),
            _ => false,
        })
        .collect()
}

/// 审批策略只能收紧：比环境默认更宽的规则（如把生产发布改成自动）一律不接受，
/// 否则一个获准的策略变更就能让之后的生产变更绕过人
fn loosened_rules(reg: &Registry, spec: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for r in spec["approvals"].as_array().into_iter().flatten() {
        let class_id = r["actionClass"].as_str().unwrap_or_default();
        let Some(class) = reg.class(class_id) else {
            out.push(format!("未知的动作类别 {class_id}"));
            continue;
        };
        let envs: Vec<String> = match r["env"].as_str() {
            Some(e) => vec![e.to_string()],
            None => ["dev", "preview", "prod"].iter().map(|e| e.to_string()).collect(),
        };
        let require = r["require"].as_str().unwrap_or("human");
        for env in envs {
            let default = assemble::effective_approval(reg, &class.id, &class.approval, &env, &[]);
            let wanted = if require == "policy" { reg.policy_default(&env) } else { require.to_string() };
            if fuheng_api::actions::approval_rank(&wanted) < fuheng_api::actions::approval_rank(&default) {
                out.push(format!("{class_id} 在 {env} 环境默认为 {default}，策略写成 {require} 是放宽；审批策略只能比默认更严"));
            }
        }
    }
    out
}

/// 命名空间已存在、却不属于这个租户时的说明。
///
/// 命名规则 f-<租户> 与 f-<租户>-<项目>-<环境> 中都允许连字符，不同的租户可能拼出同一个命名空间
/// （如租户 acme-shop-dev 的租户命名空间就是租户 acme 的项目 shop、环境 dev 的命名空间）。
/// 先占用的租户拥有它，后来的一律拒绝，否则后者的 Agent 会被授予前者命名空间的权限
pub(crate) async fn foreign_namespace(client: &Client, ns: &str, tenant: &str) -> Result<Option<String>, Error> {
    let Some(n) = Api::<Namespace>::all(client.clone()).get_opt(ns).await? else { return Ok(None) };
    let owner = n.labels().get(labels::TENANT).cloned();
    Ok(match owner {
        Some(o) if o == tenant => None,
        Some(o) => Some(format!("命名空间 {ns} 已属于租户 {o}，与租户 {tenant} 的命名撞上了；请换一个租户名或项目名")),
        None => Some(format!("命名空间 {ns} 已存在且不归平台管理，不能使用")),
    })
}

/// 租户里在用某个凭证的 Data 和 App：(所在环境, 显示名)
async fn credential_users(client: &Client, tenant: &str, name: &str) -> Result<Vec<(String, String)>, Error> {
    let selector = ListParams::default().labels(&format!("{}={tenant}", labels::TENANT));
    let list = |k: &str| Api::<DynamicObject>::all_with(client.clone(), &ar(kind_of(k).expect("种类")));
    let label = |o: &DynamicObject, l: &str| o.labels().get(l).cloned().unwrap_or_default();
    let mut users = Vec::new();
    for d in list("Data").list(&selector).await?.items {
        if d.data["spec"]["credential"]["credential"] == name {
            let env = label(&d, labels::ENV);
            users.push((env.clone(), format!("Data {}（{}/{env}）", d.name_any(), label(&d, labels::PROJECT))));
        }
    }
    for a in list("App").list(&selector).await?.items {
        let spec = &a.data["spec"];
        let in_env = spec["env"].as_array().into_iter().flatten().any(|e| e["credentialRef"]["credential"] == name);
        if in_env || spec["source"]["pullSecret"]["credential"] == name {
            let env = label(&a, labels::ENV);
            users.push((env.clone(), format!("App {}（{}/{env}）", a.name_any(), label(&a, labels::PROJECT))));
        }
    }
    Ok(users)
}

/// 删除一个对象时仍依赖它的对象（审批页要让人看到影响面）
async fn dependents(
    client: &Client,
    tenant: &str,
    kind: &str,
    name: &str,
    project: Option<&str>,
    env: Option<&str>,
) -> Result<Vec<String>, Error> {
    let selector = ListParams::default().labels(&format!("{}={tenant}", labels::TENANT));
    let list = |k: &str| {
        let k = kind_of(k).expect("种类");
        Api::<DynamicObject>::all_with(client.clone(), &ar(k))
    };
    let label = |o: &DynamicObject, l: &str| o.labels().get(l).cloned().unwrap_or_default();
    let place = |o: &DynamicObject| format!("{}/{}", label(o, labels::PROJECT), label(o, labels::ENV));
    let mut users = Vec::new();
    match kind {
        "Data" => {
            for a in list("App").list(&selector).await?.items {
                let own = label(&a, labels::PROJECT);
                let hit = a.data["spec"]["dependsOn"].as_array().into_iter().flatten().any(|r| {
                    r["kind"] == "Data" && r["name"] == name && r["project"].as_str().unwrap_or(&own) == project.unwrap_or_default()
                });
                if hit && label(&a, labels::ENV) == env.unwrap_or_default() {
                    users.push(format!("App {}（{}）", a.name_any(), place(&a)));
                }
            }
            if !users.is_empty() {
                users = vec![format!("仍依赖它的对象：{}；删除后它们将连不上这个数据库", users.join("、"))];
            }
        }
        "Credential" => {
            users = credential_users(client, tenant, name).await?.into_iter().map(|(_, who)| who).collect();
            if !users.is_empty() {
                users = vec![format!("仍在使用它的对象：{}；删除后它们将拿不到口令", users.join("、"))];
            }
        }
        "App" => {
            for r in list("Route").list(&selector).await?.items {
                if r.data["spec"]["target"]["app"] == name
                    && label(&r, labels::PROJECT) == project.unwrap_or_default()
                    && label(&r, labels::ENV) == env.unwrap_or_default()
                {
                    users.push(format!("Route {}（{}）", r.name_any(), place(&r)));
                }
            }
            if !users.is_empty() {
                users = vec![format!("指向它的入口：{}；删除后入口不可用", users.join("、"))];
            }
        }
        _ => {}
    }
    Ok(users)
}

/// 租户里 approval 类型 Policy 的规则
async fn approval_rules(client: &Client, tenant: &str) -> Result<Vec<ApprovalRule>, Error> {
    let kind = kind_of("Policy").expect("Policy");
    let list = objects(client, &tenant_namespace(tenant), kind).list(&ListParams::default()).await?;
    let mut rules = Vec::new();
    for p in list.items {
        let spec = &p.data["spec"];
        if spec["type"] != "approval" {
            continue;
        }
        for r in spec["approvals"].as_array().into_iter().flatten() {
            rules.push(ApprovalRule {
                action_class: r["actionClass"].as_str().unwrap_or_default().into(),
                env: r["env"].as_str().map(String::from),
                require: r["require"].as_str().unwrap_or("human").into(),
            });
        }
    }
    Ok(rules)
}

/// 时间窗内由策略自动放行并已执行的动作的累计分值（KN-08）。人批准过的、回滚计划不计入
async fn recent_auto_score(client: &Client, plan: &Plan, reg: &Registry, now: i64) -> Result<i64, Error> {
    let api: Api<Plan> = Api::namespaced(client.clone(), &plan.namespace().unwrap_or_default());
    let window = reg.cumulative.window_minutes * 60;
    let mut score = 0;
    for p in api.list(&ListParams::default()).await?.items {
        if p.name_any() == plan.name_any() {
            continue;
        }
        let Some(st) = p.status else { continue };
        let auto = st.approval.as_ref().and_then(|a| a.approved_by.as_ref()).is_some_and(|a| a.kind == "system" && a.id == "policy");
        let ran = matches!(st.state(), "executing" | "succeeded" | "failed" | "rolling_back" | "rolled_back" | "frozen");
        let recent = st.created_at.as_deref().and_then(parse_rfc3339).is_some_and(|t| now - t <= window);
        if auto && ran && recent {
            let env = st.scope.as_ref().and_then(|s| s.env.as_deref());
            // 开发环境里的新建不计入（契约 cumulative.exempt）；步骤的变更方式从同一对象的 changes 里取
            let op =
                |o: &fuheng_api::plan::ObjectRef| st.changes.iter().find(|c| c.object == *o).map(|c| c.op.as_str()).unwrap_or_default();
            score += st
                .steps
                .iter()
                .filter(|s| !reg.cumulative.exempt(env, op(&s.object)))
                .filter_map(|s| reg.class(&s.action_class))
                .map(|c| reg.weight(&c.risk_level))
                .sum::<i64>();
        }
    }
    Ok(score)
}

fn expired(st: &PlanStatus) -> bool {
    st.expires_at.as_deref().and_then(parse_rfc3339).is_some_and(|t| unix_now() > t)
}

async fn decide(plan: &Plan, ctx: &Ctx, mut st: PlanStatus) -> Result<Action, Error> {
    if expired(&st) {
        st.status = Some("expired".into());
        st.message = Some("计划超过有效期未获批准，已作废；如仍需变更请重新提交".into());
        save(ctx, plan, st).await?;
        return Ok(Action::await_change());
    }
    let Some(d) = plan.spec.approval.clone() else {
        return Ok(Action::requeue(Duration::from_secs(60)));
    };
    if d.decision == "reject" {
        st.status = Some("rejected".into());
        st.message = Some(format!("由 {} 驳回{}", d.by, d.comment.map(|c| format!("：{c}")).unwrap_or_default()));
    } else if st.hash.as_deref() == Some(d.hash.as_str()) {
        let mode = st.approval.as_ref().map(|a| a.mode.clone()).unwrap_or_else(|| "human".into());
        st.approval = Some(Approval {
            mode,
            approved_by: Some(Actor { kind: "human".into(), id: d.by.clone(), on_behalf_of: None }),
            approved_at: Some(rfc3339(unix_now())),
            approved_hash: Some(d.hash),
        });
        st.status = Some("approved".into());
        st.message = None;
        info!(plan = %plan.name_any(), by = %d.by, "计划已批准");
    } else {
        // 批准绑定哈希（P1）：批的不是这一份，就不执行
        st.status = Some("expired".into());
        st.message = Some(format!("批准的哈希 {} 与计划的哈希不符，计划作废；请重新查看计划后再提交", d.hash));
    }
    save(ctx, plan, st).await?;
    Ok(Action::requeue(Duration::from_millis(300)))
}

/// 命名空间里另一个正在执行的计划（回滚计划与其原计划互不阻塞）
async fn busy_with(client: &Client, plan: &Plan) -> Result<Option<String>, Error> {
    let me = plan.name_any();
    let parent = rollback_parent(plan);
    let api: Api<Plan> = Api::namespaced(client.clone(), &plan.namespace().unwrap_or_default());
    for p in api.list(&ListParams::default()).await?.items {
        let name = p.name_any();
        if name == me || Some(&name) == parent.as_ref() {
            continue;
        }
        if p.status.as_ref().is_some_and(|s| s.state() == "executing") {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

/// 由计划里的对象引用找回命名空间
fn ns_for(st: &PlanStatus, kind: &KindInfo, project: Option<&str>) -> Option<String> {
    let scope = st.scope.as_ref()?;
    namespace_of(&scope.tenant, kind, project.or(scope.project.as_deref()), scope.env.as_deref())
}

async fn start(plan: &Plan, ctx: &Ctx, mut st: PlanStatus) -> Result<Action, Error> {
    let client = &ctx.client;
    if expired(&st) {
        st.status = Some("expired".into());
        st.message = Some("计划超过有效期未执行，已作废".into());
        save(ctx, plan, st).await?;
        return Ok(Action::await_change());
    }
    if let Some(other) = busy_with(client, plan).await? {
        let msg = Some(format!("等待计划 {other} 执行完"));
        if st.message != msg {
            st.message = msg;
            save(ctx, plan, st).await?;
        }
        return Ok(Action::requeue(Duration::from_secs(2)));
    }
    // 执行前重新核对前提（KN-13）：批准之后对象被别的变更改过，计划就作废
    for pre in &st.preconditions {
        // 核对不了的前提不能跳过：跳过等于在不知道对象现状的情况下执行
        let resolved = kind_of(&pre.object.kind).and_then(|k| ns_for(&st, k, pre.object.project.as_deref()).map(|ns| (k, ns)));
        let Some((kind, ns)) = resolved else {
            st.status = Some("superseded".into());
            st.message =
                Some(format!("无法核对前提 {} {}（类型或命名空间无法解析），计划作废，请重新提交", pre.object.kind, pre.object.name));
            save(ctx, plan, st).await?;
            return Ok(Action::await_change());
        };
        let cur = objects(client, &ns, kind).get_opt(&pre.object.name).await?;
        if cur.as_ref().is_some_and(|c| c.annotations().contains_key(FROZEN_ANNOTATION)) {
            st.status = Some("superseded".into());
            st.message = Some(format!("{} {} 已被冻结，计划作废", pre.object.kind, pre.object.name));
            save(ctx, plan, st).await?;
            return Ok(Action::await_change());
        }
        let actual = cur.and_then(|c| c.metadata.generation).map(|g| g.to_string()).unwrap_or_else(|| "absent".into());
        if actual != pre.expected {
            st.status = Some("superseded".into());
            st.message = Some(format!(
                "{} {} 在计划生成后被改动（预期版本 {}，实际 {actual}），计划作废，请重新提交",
                pre.object.kind, pre.object.name, pre.expected
            ));
            save(ctx, plan, st).await?;
            return Ok(Action::await_change());
        }
    }
    // 按"确认为空"放行的删除、换引擎版本，执行前再确认一次（KN-14、KN-21）：计划生成后已交给能力包的，可能已经有数据，计划作废
    for c in st.changes.iter().filter(|c| c.confirmed_empty == Some(true)) {
        let still_empty = match kind_of(&c.object.kind).and_then(|k| ns_for(&st, k, c.object.project.as_deref()).map(|ns| (k, ns))) {
            Some((kind, ns)) => match objects(client, &ns, kind).get_opt(&c.object.name).await? {
                Some(cur) => crate::data::never_provisioned(&serde_json::to_value(cur).unwrap_or_default()),
                None => true,
            },
            None => false,
        };
        if !still_empty {
            st.status = Some("superseded".into());
            st.message = Some(format!(
                "{} {} 在计划生成后已开始创建实例，可能已经有数据，{}需人确认；计划作废，请重新提交",
                c.object.kind,
                c.object.name,
                if c.op == "delete" { "删除" } else { "换引擎版本" }
            ));
            save(ctx, plan, st).await?;
            return Ok(Action::await_change());
        }
    }
    // 建好涉及的项目命名空间，带上租户、项目、环境标签
    for t in targets_of(&plan.spec).unwrap_or_default() {
        let nss: Api<Namespace> = Api::all(client.clone());
        let tenant = st.scope.as_ref().map(|s| s.tenant.clone()).unwrap_or_default();
        if let Some(m) = foreign_namespace(client, &t.namespace, &tenant).await? {
            st.status = Some("failed".into());
            st.message = Some(format!("执行前核对失败，未做任何改动：{m}"));
            save(ctx, plan, st).await?;
            return Ok(Action::await_change());
        }
        if nss.get_opt(&t.namespace).await?.is_none() {
            let ns = Namespace {
                metadata: ObjectMeta { name: Some(t.namespace.clone()), labels: Some(t.namespace_labels.clone()), ..Default::default() },
                ..Default::default()
            };
            nss.patch(&t.namespace, &PatchParams::apply(KERNEL_MANAGER), &Patch::Apply(&ns)).await?;
        }
        if let Some(scope) = &st.scope {
            grant_agents(client, &t.namespace, &scope.tenant).await?;
        }
    }
    st.status = Some("executing".into());
    st.message = None;
    info!(plan = %plan.name_any(), "开始执行计划");
    save(ctx, plan, st).await?;
    Ok(Action::requeue(Duration::from_millis(200)))
}

/// 每一步的超时（秒）
fn step_timeout(kind: &str, op: &str) -> i64 {
    match (kind, op) {
        ("Data", "delete") => 300,
        ("Data", _) => 600,
        ("App", _) => 300,
        _ => 120,
    }
}

/// 步骤执行后的核对：Ok(true) 完成，Ok(false) 还在进行，Err(原因) 失败
async fn post_check(client: &Client, st: &PlanStatus, s: &fuheng_api::plan::Step, op: &str) -> Result<Result<bool, String>, Error> {
    let kind = kind_of(&s.object.kind).expect("计划里的种类已校验");
    let ns = ns_for(st, kind, s.object.project.as_deref()).unwrap_or_default();
    let cur = objects(client, &ns, kind).get_opt(&s.object.name).await?;
    if op == "delete" {
        return Ok(Ok(cur.is_none()));
    }
    let Some(obj) = cur else { return Ok(Err("对象写入后不见了".into())) };
    let status = &obj.data["status"];
    let fresh = status["observedGeneration"].as_i64().is_some() && status["observedGeneration"].as_i64() == obj.metadata.generation;
    let phase = status["phase"].as_str().unwrap_or("");
    let message = status["message"].as_str().unwrap_or("").to_string();
    Ok(match (kind.kind, phase) {
        // 内核尚未协调的种类，写入即完成
        (k, _) if !matches!(k, "App" | "Data" | "Credential" | "Route") => Ok(true),
        (_, _) if !fresh => Ok(false),
        (_, "Running") => Ok(true),
        // 录入型凭证在等人录入值，对象本身已就位
        ("Credential", "Pending") => Ok(true),
        (_, "Failed" | "Unsupported") => Err(format!("{phase}：{message}")),
        _ => Ok(false),
    })
}

async fn step(plan: &Plan, ctx: &Ctx, mut st: PlanStatus) -> Result<Action, Error> {
    let client = &ctx.client;
    let Some(idx) = st.steps.iter().position(|s| s.status != "succeeded") else {
        st.status = Some("succeeded".into());
        st.message = Some(format!("{} 个步骤全部完成", st.steps.len()));
        st.step_started_at = None;
        info!(plan = %plan.name_any(), "计划执行成功");
        save(ctx, plan, st).await?;
        return Ok(Action::await_change());
    };
    let s = st.steps[idx].clone();
    let op = st.changes.get(idx).map(|c| c.op.clone()).unwrap_or_default();
    let kind = kind_of(&s.object.kind).expect("计划里的种类已校验");
    let ns = ns_for(&st, kind, s.object.project.as_deref()).unwrap_or_default();

    let failure = match s.status.as_str() {
        "pending" => {
            let res = if op == "delete" {
                // 回滚删除的是失败计划自己新建的数据对象时，实例和数据卷一并清掉，不留遗留：
                // 这些数据只存在于失败的那次执行里。原本就有的数据对象不会走到这里（回滚恢复的是上一版）
                if s.object.kind == "Data"
                    && let Some(parent) = rollback_parent(plan)
                    && let Some(cur) = objects(client, &ns, kind).get_opt(&s.object.name).await?
                    && cur.annotations().get(PLAN_STEP_ANNOTATION).is_some_and(|a| a.starts_with(&format!("{parent}/")))
                {
                    let body = json!({ "metadata": { "annotations": { crate::data::DISCARD_ANNOTATION: parent } } });
                    objects(client, &ns, kind).patch(&s.object.name, &PatchParams::default(), &Patch::Merge(&body)).await?;
                }
                match objects(client, &ns, kind).delete(&s.object.name, &DeleteParams::background()).await {
                    Ok(_) => Ok(()),
                    Err(kube::Error::Api(e)) if e.code == 404 => Ok(()),
                    Err(e) => Err(format!("删除失败：{e}")),
                }
            } else {
                let target = targets_of(&plan.spec)
                    .unwrap_or_default()
                    .into_iter()
                    .find(|t| t.kind.kind == s.object.kind && t.name == s.object.name && t.namespace == ns);
                match target {
                    None => Err("计划里找不到这一步对应的描述".into()),
                    Some(t) => {
                        let mut obj = t.object.clone();
                        obj["metadata"]["annotations"][PLAN_STEP_ANNOTATION] = json!(format!("{}/{}", plan.name_any(), s.id));
                        let mut pp = PatchParams::apply(KERNEL_MANAGER).force();
                        pp.field_validation = Some(ValidationDirective::Strict);
                        objects(client, &ns, kind)
                            .patch(&t.name, &pp, &Patch::Apply(&obj))
                            .await
                            .map(|_| ())
                            .map_err(|e| dry_run_error(e, &t.display()))
                    }
                }
            };
            match res {
                Ok(()) => {
                    st.steps[idx].status = "running".into();
                    st.step_started_at = Some(rfc3339(unix_now()));
                    st.message = Some(format!("步骤 {}：{}", s.id, st.changes.get(idx).map(|c| c.summary.as_str()).unwrap_or("")));
                    save(ctx, plan, st).await?;
                    return Ok(Action::requeue(Duration::from_millis(500)));
                }
                Err(e) => e,
            }
        }
        "running" => match post_check(client, &st, &s, &op).await? {
            Ok(true) => {
                st.steps[idx].status = "succeeded".into();
                st.step_started_at = None;
                save(ctx, plan, st).await?;
                return Ok(Action::requeue(Duration::from_millis(200)));
            }
            Ok(false) => {
                let started = st.step_started_at.as_deref().and_then(parse_rfc3339).unwrap_or_else(unix_now);
                let limit = step_timeout(kind.kind, &op);
                if unix_now() - started <= limit {
                    return Ok(Action::requeue(Duration::from_secs(1)));
                }
                format!("超过 {limit} 秒仍未就绪")
            }
            Err(reason) => reason,
        },
        other => format!("步骤处于意外的状态 {other}"),
    };

    // 步骤失败
    st.steps[idx].status = "failed".into();
    let what = st.changes.get(idx).map(|c| c.summary.clone()).unwrap_or_default();
    let msg = format!("步骤 {}（{what}）失败：{failure}", s.id);
    info!(plan = %plan.name_any(), %msg, "计划执行失败");
    if st.rollback_of.is_some() {
        // 回滚本身不再自动回滚（架构文档 5.2）
        st.status = Some("failed".into());
        st.message = Some(msg);
        save(ctx, plan, st).await?;
        return Ok(Action::await_change());
    }
    match create_rollback(client, plan, &st).await? {
        Some(rb) => {
            st.status = Some("rolling_back".into());
            st.message = Some(format!("{msg}；已生成回滚计划 {rb}"));
            st.rollback_plan = Some(rb);
        }
        None => {
            st.status = Some("failed".into());
            st.message = Some(format!("{msg}；没有需要回滚的对象"));
        }
    }
    save(ctx, plan, st).await?;
    Ok(Action::requeue(Duration::from_secs(1)))
}

/// 由快照生成回滚计划：已执行过的步骤按原样恢复，新建的对象删除（凭证保留，删除凭证要人确认）
async fn create_rollback(client: &Client, plan: &Plan, st: &PlanStatus) -> Result<Option<String>, Error> {
    let mut desired = Vec::new();
    let mut delete = Vec::new();
    for (i, s) in st.steps.iter().enumerate() {
        if s.status == "pending" {
            continue;
        }
        let Some(snap) = st.snapshot.get(i) else { continue };
        match &snap.previous {
            Some(prev) => desired.push(prev.clone()),
            None if snap.object.kind != "Credential" => delete.push(DeleteRef {
                kind: snap.object.kind.clone(),
                name: snap.object.name.clone(),
                project: snap.object.project.clone(),
                env: snap.object.env.clone(),
            }),
            None => {}
        }
    }
    if desired.is_empty() && delete.is_empty() {
        return Ok(None);
    }
    let id = new_plan_id(rand::random());
    let tenant = st.scope.as_ref().map(|s| s.tenant.clone()).unwrap_or_default();
    let rb = Plan {
        metadata: ObjectMeta {
            name: Some(id.clone()),
            namespace: plan.namespace(),
            labels: Some(BTreeMap::from([(labels::TENANT.into(), tenant), (ROLLBACK_OF_LABEL.into(), plan.name_any())])),
            ..Default::default()
        },
        spec: PlanSpec {
            requested_by: KERNEL_USER.into(),
            reason: Some(format!("计划 {} 执行失败，恢复到执行前的状态", plan.name_any())),
            desired,
            delete,
            approval: None,
        },
        status: None,
    };
    Api::<Plan>::namespaced(client.clone(), &plan.namespace().unwrap_or_default()).create(&PostParams::default(), &rb).await?;
    info!(plan = %plan.name_any(), rollback = %id, "已生成回滚计划");
    Ok(Some(id))
}

async fn watch_rollback(plan: &Plan, ctx: &Ctx, mut st: PlanStatus) -> Result<Action, Error> {
    let client = &ctx.client;
    let Some(rb) = st.rollback_plan.clone() else {
        st.status = Some("failed".into());
        save(ctx, plan, st).await?;
        return Ok(Action::await_change());
    };
    // 回滚计划刚建好、内核还没生成内容时没有 status，按"生成中"处理；对象不存在才算丢失
    let rb_state = match Api::<Plan>::namespaced(client.clone(), &plan.namespace().unwrap_or_default()).get_opt(&rb).await? {
        None => ("missing".to_string(), "回滚计划不见了".to_string()),
        Some(p) => {
            p.status.map(|s| (s.state().to_string(), s.message.unwrap_or_default())).unwrap_or_else(|| ("draft".into(), String::new()))
        }
    };
    match rb_state.0.as_str() {
        "succeeded" => {
            st.status = Some("rolled_back".into());
            let first = st.message.clone().unwrap_or_default();
            st.message = Some(format!("{}；已回滚到执行前的状态", first.split("；已生成回滚计划").next().unwrap_or(&first)));
        }
        "pending_approval" => {
            let msg = Some(format!("回滚计划 {rb} 含须人确认的步骤，等待批准"));
            if st.message != msg {
                st.message = msg;
                save(ctx, plan, st).await?;
            }
            return Ok(Action::requeue(Duration::from_secs(5)));
        }
        s if is_final(s) || s == "missing" => {
            // 回滚失败：冻结涉及的对象，等人处理（架构文档 5.2）
            for step in &st.steps {
                let Some(kind) = kind_of(&step.object.kind) else { continue };
                let Some(ns) = ns_for(&st, kind, step.object.project.as_deref()) else { continue };
                let patch = json!({ "metadata": { "annotations": { FROZEN_ANNOTATION: plan.name_any() } } });
                let _ = objects(client, &ns, kind).patch(&step.object.name, &PatchParams::default(), &Patch::Merge(&patch)).await;
            }
            st.status = Some("frozen".into());
            st.message = Some(format!("回滚计划 {rb} 未能完成（{}），涉及的对象已冻结，需人工处理", rb_state.1));
        }
        _ => return Ok(Action::requeue(Duration::from_secs(1))),
    }
    save(ctx, plan, st).await?;
    Ok(Action::await_change())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollback_label_trusted_only_from_kernel() {
        let mk = |who: &str| Plan {
            metadata: ObjectMeta {
                name: Some("plan-y".into()),
                labels: Some(BTreeMap::from([(ROLLBACK_OF_LABEL.into(), "plan-x".into())])),
                ..Default::default()
            },
            spec: PlanSpec { requested_by: who.into(), ..Default::default() },
            status: None,
        };
        assert_eq!(rollback_parent(&mk(KERNEL_USER)), Some("plan-x".into()));
        assert_eq!(rollback_parent(&mk("system:serviceaccount:f-acme:agent-harness")), None);
        assert_eq!(rollback_parent(&mk("system:admin")), None);
    }

    #[test]
    fn plan_transitions_become_audit_records() {
        use fuheng_api::plan::{Decision, Scope};
        let agent =
            Actor { kind: "agent".into(), id: "system:serviceaccount:f-acme:agent-harness".into(), on_behalf_of: Some("alice".into()) };
        let mut plan = Plan {
            metadata: ObjectMeta { name: Some("plan-1".into()), ..Default::default() },
            spec: PlanSpec { requested_by: agent.id.clone(), ..Default::default() },
            status: None,
        };
        let mut st = PlanStatus {
            id: Some("plan-1".into()),
            hash: Some(audit::GENESIS.into()),
            scope: Some(Scope { tenant: "acme".into(), project: Some("shop".into()), env: Some("prod".into()) }),
            created_by: Some(agent.clone()),
            status: Some("pending_approval".into()),
            ..Default::default()
        };
        let r = plan_record(&plan, "draft", &st);
        assert_eq!((r.action.name.as_str(), r.result.as_str(), r.actor.kind.as_str()), ("plan.submit", "queued", "agent"));
        assert_eq!(r.actor.on_behalf_of.as_deref(), Some("alice"));
        assert_eq!((r.scope.tenant.as_deref(), r.scope.env.as_deref()), (Some("acme"), Some("prod")));
        assert_eq!(r.plan.as_ref().map(|p| p.id.as_str()), Some("plan-1"));
        // 人批准：记批准人
        st.status = Some("approved".into());
        st.approval = Some(Approval {
            mode: "human".into(),
            approved_by: Some(Actor { kind: "human".into(), id: "bob".into(), on_behalf_of: None }),
            ..Default::default()
        });
        let r = plan_record(&plan, "pending_approval", &st);
        assert_eq!((r.action.name.as_str(), r.actor.id.as_str(), r.result.as_str()), ("plan.approve", "bob", "allowed"));
        // 人驳回：记驳回人和原因
        plan.spec.approval = Some(Decision { decision: "reject".into(), hash: String::new(), by: "carol".into(), comment: None });
        st.status = Some("rejected".into());
        st.message = Some("由 carol 驳回".into());
        let r = plan_record(&plan, "pending_approval", &st);
        assert_eq!((r.action.name.as_str(), r.actor.id.as_str(), r.result.as_str()), ("plan.reject", "carol", "denied"));
        assert_eq!(r.reason.as_deref(), Some("由 carol 驳回"));
        // 执行失败：内核记
        st.status = Some("failed".into());
        let r = plan_record(&plan, "executing", &st);
        assert_eq!((r.action.name.as_str(), r.actor.kind.as_str(), r.result.as_str()), ("plan.execute", "system", "failed"));
        // 没生成就被拒绝的计划没有哈希：在原因里写计划编号
        let refused =
            PlanStatus { id: Some("plan-1".into()), status: Some("rejected".into()), message: Some("x".into()), ..Default::default() };
        let r = plan_record(&Plan { status: None, ..plan.clone() }, "draft", &refused);
        assert!(r.plan.is_none() && r.reason.as_deref() == Some("计划 plan-1：x") && r.scope.scope.as_deref() == Some("platform"));
    }

    #[test]
    fn zero_resources_found() {
        assert_eq!(zero_resources(&json!({ "cpu": "0", "memory": "64Mi" })), vec!["cpu"]);
        assert_eq!(zero_resources(&json!({ "cpu": "0m", "memory": "0Mi" })), vec!["cpu", "memory"]);
        assert!(zero_resources(&json!({ "cpu": "0.5", "memory": "64Mi" })).is_empty());
        assert!(zero_resources(&Value::Null).is_empty());
    }

    #[test]
    fn time_roundtrip() {
        for t in [0, 951782400, 1764547200, 1798761599, 4102444800] {
            assert_eq!(parse_rfc3339(&rfc3339(t)), Some(t), "{}", rfc3339(t));
        }
        assert_eq!(rfc3339(1764547200), "2025-12-01T00:00:00Z");
        assert_eq!(parse_rfc3339("2026-12-01T08:30:15.123Z"), Some(1796113815));
    }

    #[test]
    fn step_timeouts() {
        assert_eq!(step_timeout("Data", "create"), 600);
        assert_eq!(step_timeout("App", "update"), 300);
    }
}
