// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 规则层自愈：契约 `action-classes.yaml` 恢复类白名单里的 recover.restart（重启卡住的副本）和
//! recover.replenish_replica（把被改少的副本数补回描述的期望值）。
//!
//! 恢复类不改描述、不走计划，由内核按契约约束执行：
//! - 频率上限（KN-09）：每个对象每小时的次数取自动作类别表的 bounds，超过即不再执行、转人工；
//! - 累计分值（KN-08）：窗口内自愈动作按风险权重累计，达到阈值同样转人工；
//! - 事前核对（KN-10）：不在发布中、描述已生效，补副本时目标不超过期望值；
//! - 事后核对（KN-11，auto_post_checks）：描述版本、数据卷数量、副本区间、资源、网络策略与对外端口都没有变化，
//!   任一项不成立就冻结对象并告警；
//! - 记录（KN-12 的依据）：每次动作写一条 K8s 事件，并记在对象注解 `fuheng.dev/recover-log` 里供人复核。
//!
//! 进程崩溃后的重启、节点上丢失副本的重建由 K8s 自己完成，这里处理的是它不会处理的两种情况：
//! 进程还在但一直不就绪（卡死），以及有人绕过计划把副本数改少了。

use fuheng_api::{App, actions::Registry, labels, plan::FROZEN_ANNOTATION};
use k8s_openapi::api::{
    apps::v1::Deployment,
    core::v1::{ConfigMap, PersistentVolumeClaim, Pod, Service},
    networking::v1::NetworkPolicy,
};
use kube::{
    Client, Resource, ResourceExt,
    api::{Api, DeleteParams, ListParams, Patch, PatchParams},
    runtime::events::{Event, EventType, Recorder, Reporter},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::{info, warn};

use crate::common::Error;

pub const RESTART: &str = "recover.restart";
pub const REPLENISH: &str = "recover.replenish_replica";
pub const LOG_ANNOTATION: &str = "fuheng.dev/recover-log";
/// 就绪条件在副本启动多少秒之后才变为未就绪，才算"就绪过"
const WAS_READY_SECS: i64 = 10;
/// 注解里最多保留的记录条数
const KEEP: usize = 50;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Entry {
    pub at: i64,
    pub class: String,
    pub target: String,
    pub reason: String,
}

pub fn log_of(app: &App) -> Vec<Entry> {
    app.annotations().get(LOG_ANNOTATION).and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default()
}

/// 副本持续未就绪多久算卡住（秒）：fuheng-config 的 recoverNotReadySeconds，默认 180
pub async fn not_ready_after(client: &Client) -> Result<i64, Error> {
    let cm = Api::<ConfigMap>::namespaced(client.clone(), "fuheng-system").get_opt(crate::route::CONFIG).await?;
    Ok(cm.and_then(|c| c.data).and_then(|d| d.get("recoverNotReadySeconds").and_then(|v| v.parse().ok())).unwrap_or(180))
}

/// 频率上限与累计分值。Ok 表示可以执行，Err 是转人工的原因
pub fn admit(reg: &Registry, log: &[Entry], class: &str, now: i64) -> Result<(), String> {
    let c = reg.class(class).ok_or_else(|| format!("{class} 不在动作类别表里"))?;
    if c.kind != "recovery" || c.plan_required {
        return Err(format!("{class} 不是恢复类动作，不能自动执行"));
    }
    let max = c.bounds.as_ref().and_then(|b| b.max_per_object_per_hour);
    let in_hour = log.iter().filter(|e| e.class == class && now - e.at < 3600).count() as u32;
    if let Some(max) = max
        && in_hour >= max
    {
        return Err(format!("{}一小时内已执行 {in_hour} 次，达到上限 {max}，不再自动执行，请人工处理", c.title));
    }
    let window = reg.cumulative.window_minutes * 60;
    let weight = |id: &str| reg.class(id).map(|c| reg.weight(&c.risk_level)).unwrap_or(10);
    let score: i64 = log.iter().filter(|e| now - e.at < window).map(|e| weight(&e.class)).sum::<i64>() + weight(class);
    if score >= reg.cumulative.escalate_at {
        return Err(format!(
            "{} 分钟内的自愈动作累计分值 {score} 达到阈值 {}，不再自动执行，请人工处理",
            reg.cumulative.window_minutes, reg.cumulative.escalate_at
        ));
    }
    Ok(())
}

/// 卡住的副本：在运行、容器都在跑（崩溃重启中的由 K8s 处理），就绪过，之后持续未就绪超过 after 秒。返回 (名称, 未就绪秒数)
pub fn stuck_pod(pods: &[Pod], now: i64, after: i64) -> Option<(String, i64)> {
    pods.iter()
        .filter(|p| p.metadata.deletion_timestamp.is_none())
        .filter_map(|p| {
            let st = p.status.as_ref()?;
            if st.phase.as_deref() != Some("Running") {
                return None;
            }
            let cs = st.container_statuses.as_ref()?;
            if cs.is_empty() || !cs.iter().all(|c| c.state.as_ref().is_some_and(|s| s.running.is_some())) {
                return None;
            }
            let ready = st.conditions.as_ref()?.iter().find(|c| c.type_ == "Ready")?;
            if ready.status != "False" {
                return None;
            }
            let since = ready.last_transition_time.as_ref()?.0.as_second();
            // 从未就绪过的（新版本起不来）属于发布失败，由计划的验证和回滚处理；这里只管就绪过之后卡住的
            let started = st.start_time.as_ref()?.0.as_second();
            if since - started < WAS_READY_SECS {
                return None;
            }
            let secs = now - since;
            (secs >= after).then(|| (p.name_any(), secs))
        })
        .max_by_key(|(_, s)| *s)
}

/// 事后核对比较的内容（auto_post_checks）
#[derive(Debug, PartialEq, Clone)]
pub struct Snapshot {
    pub generation: Option<i64>,
    pub volumes: usize,
    pub replicas: Option<i32>,
    /// 各容器的资源设置
    pub resources: Vec<String>,
    pub network: Vec<String>,
}

pub async fn snapshot(client: &Client, app: &App) -> Result<Snapshot, Error> {
    let ns = app.namespace().unwrap_or_default();
    let name = app.name_any();
    let cur = Api::<App>::namespaced(client.clone(), &ns).get_opt(&name).await?;
    let volumes = Api::<PersistentVolumeClaim>::namespaced(client.clone(), &ns).list(&ListParams::default()).await?.items.len();
    let deploy = Api::<Deployment>::namespaced(client.clone(), &ns).get_opt(&name).await?;
    let replicas = deploy.as_ref().and_then(|d| d.spec.replicas);
    let resources = deploy
        .and_then(|d| d.spec.template.spec)
        .map(|p| p.containers.iter().map(|c| serde_json::to_string(&c.resources).unwrap_or_default()).collect())
        .unwrap_or_default();
    let mut network: Vec<String> = Api::<NetworkPolicy>::namespaced(client.clone(), &ns)
        .list(&ListParams::default())
        .await?
        .items
        .iter()
        .map(|p| format!("netpol/{}/{}", p.name_any(), serde_json::to_string(&p.spec).unwrap_or_default()))
        .collect();
    if let Some(svc) = Api::<Service>::namespaced(client.clone(), &ns).get_opt(&name).await? {
        for p in svc.spec.and_then(|s| s.ports).unwrap_or_default() {
            network.push(format!("port/{}/{}", p.name.unwrap_or_default(), p.port));
        }
    }
    network.sort();
    Ok(Snapshot { generation: cur.and_then(|a| a.metadata.generation), volumes, replicas, resources, network })
}

/// 事后核对：返回不成立的项
pub fn post_check(before: &Snapshot, after: &Snapshot, range: (i32, i32)) -> Vec<String> {
    let mut bad = Vec::new();
    if before.generation != after.generation {
        bad.push("对象描述的版本变了".to_string());
    }
    if after.volumes < before.volumes {
        bad.push(format!("数据卷数量由 {} 减少为 {}", before.volumes, after.volumes));
    }
    if let Some(r) = after.replicas
        && (r < range.0 || r > range.1)
    {
        bad.push(format!("副本数 {r} 不在描述的区间 {}～{} 内", range.0, range.1));
    }
    if before.resources != after.resources {
        bad.push("容器的资源设置变了".to_string());
    }
    if before.network != after.network {
        bad.push("网络策略或对外端口变了".to_string());
    }
    bad
}

fn recorder(client: &Client) -> Recorder {
    Recorder::new(client.clone(), Reporter { controller: "fuheng-kernel".into(), instance: None })
}

async fn event(client: &Client, app: &App, warning: bool, reason: &str, action: &str, note: String) {
    let ev = Event {
        type_: if warning { EventType::Warning } else { EventType::Normal },
        reason: reason.into(),
        note: Some(note),
        action: action.into(),
        secondary: None,
    };
    if let Err(e) = recorder(client).publish(&ev, &app.object_ref(&())).await {
        warn!(error = %e, "写自愈事件失败");
    }
}

async fn record(client: &Client, app: &App, entry: Entry) -> Result<(), Error> {
    // 不走计划的恢复动作同样记审计（G-04、契约 SE-06）
    let l = app.labels();
    let tenant = l.get(labels::TENANT).cloned();
    let scope = fuheng_api::audit::Scope {
        scope: tenant.is_none().then(|| "platform".into()),
        tenant,
        project: l.get(labels::PROJECT).cloned(),
        env: l.get(labels::ENV).cloned(),
    };
    let actor = fuheng_api::audit::Actor { kind: "system".into(), id: crate::plan::KERNEL_USER.into(), on_behalf_of: None };
    let mut r = fuheng_api::audit::Record::new(scope, actor, &format!("recover.{}", entry.class), "succeeded");
    r.action.class = Some(entry.class.clone());
    r.object = Some(fuheng_api::audit::ObjectRef { kind: "App".into(), name: app.name_any(), project: l.get(labels::PROJECT).cloned() });
    r.reason = Some(format!("{}：{}", entry.target, entry.reason));
    crate::audit::record(r).await;
    let mut log = log_of(app);
    log.push(entry);
    let skip = log.len().saturating_sub(KEEP);
    let log: Vec<Entry> = log.into_iter().skip(skip).collect();
    let api: Api<App> = Api::namespaced(client.clone(), &app.namespace().unwrap_or_default());
    let patch = json!({ "metadata": { "annotations": { LOG_ANNOTATION: serde_json::to_string(&log).unwrap_or_default() } } });
    api.patch(&app.name_any(), &PatchParams::default(), &Patch::Merge(patch)).await?;
    Ok(())
}

/// 事后核对不成立：冻结对象（之后的计划和自愈都不再动它）并告警
async fn freeze(client: &Client, app: &App, class: &str, bad: &[String]) -> Result<String, Error> {
    let api: Api<App> = Api::namespaced(client.clone(), &app.namespace().unwrap_or_default());
    let patch = json!({ "metadata": { "annotations": { FROZEN_ANNOTATION: format!("recover:{class}") } } });
    api.patch(&app.name_any(), &PatchParams::default(), &Patch::Merge(patch)).await?;
    let msg = format!("自愈动作 {class} 之后核对不通过（{}），已冻结，请人工处理", bad.join("；"));
    warn!(app = %app.name_any(), %msg, "自愈事后核对不通过");
    event(client, app, true, "RecoverFrozen", class, msg.clone()).await;
    Ok(msg)
}

fn frozen(app: &App) -> bool {
    app.annotations().contains_key(FROZEN_ANNOTATION)
}

/// 转人工：同一原因只记一次事件
async fn refuse(client: &Client, app: &App, class: &str, why: String) -> String {
    let already = app.status.as_ref().and_then(|s| s.message.as_deref()) == Some(why.as_str());
    if !already {
        info!(app = %app.name_any(), %why, "自愈转人工");
        event(client, app, true, "RecoverRefused", class, why.clone()).await;
    }
    why
}

/// recover.restart：重启一个卡住的副本。返回需要写进状态的说明（转人工、冻结时）
pub async fn restart(
    client: &Client,
    app: &App,
    deploy: &Deployment,
    pods: &[Pod],
    range: (i32, i32),
    now: i64,
) -> Result<Option<String>, Error> {
    if frozen(app) {
        return Ok(None);
    }
    // 事前核对：描述已生效、发布已完成（发布中的未就绪由计划和回滚处理，不归自愈）
    let settled = app.status.as_ref().and_then(|s| s.observed_generation) == app.metadata.generation
        && deploy.status.as_ref().and_then(|s| s.observed_generation) == deploy.metadata.generation
        && deploy.status.as_ref().and_then(|s| s.updated_replicas) == deploy.spec.replicas;
    if !settled {
        return Ok(None);
    }
    if stuck_pod(pods, now, 0).is_none() {
        return Ok(None);
    }
    let Some((pod, secs)) = stuck_pod(pods, now, not_ready_after(client).await?) else { return Ok(None) };
    let reg = Registry::load();
    if let Err(why) = admit(&reg, &log_of(app), RESTART, now) {
        return Ok(Some(refuse(client, app, RESTART, why).await));
    }
    let ns = app.namespace().unwrap_or_default();
    let before = snapshot(client, app).await?;
    Api::<Pod>::namespaced(client.clone(), &ns).delete(&pod, &DeleteParams::default()).await?;
    let reason = format!("副本 {pod} 在运行但已 {secs} 秒未就绪");
    info!(app = %app.name_any(), %pod, secs, "自愈：重启卡住的副本");
    record(client, app, Entry { at: now, class: RESTART.into(), target: pod.clone(), reason: reason.clone() }).await?;
    event(client, app, false, "RecoverRestart", RESTART, format!("{reason}，已重启（由 Deployment 重建）")).await;
    let after = snapshot(client, app).await?;
    let bad = post_check(&before, &after, range);
    if !bad.is_empty() {
        return Ok(Some(freeze(client, app, RESTART, &bad).await?));
    }
    Ok(None)
}

/// recover.replenish_replica 的判断：有人绕过计划把副本数改少了（描述没变）。
/// 返回 Ok(true) 可以补回；Ok(false) 不是这种情况（如描述刚改过，按新描述应用即可）；
/// Err 不补、保持现有副本数：冻结时不带说明，转人工时带原因
pub async fn replenish_admit(client: &Client, app: &App, current: i32, desired: i32, now: i64) -> Result<bool, Option<String>> {
    let described = app.status.as_ref().and_then(|s| s.observed_generation) == app.metadata.generation;
    if !described || current >= desired {
        return Ok(false);
    }
    if frozen(app) {
        return Err(None);
    }
    // 事前核对：补建后的副本数不超过描述中的期望值（这里补到的就是期望值）
    let reg = Registry::load();
    if let Err(why) = admit(&reg, &log_of(app), REPLENISH, now) {
        return Err(Some(refuse(client, app, REPLENISH, why).await));
    }
    Ok(true)
}

/// 补回之后记录并做事后核对
pub async fn replenish_done(
    client: &Client,
    app: &App,
    before: &Snapshot,
    current: i32,
    desired: i32,
    range: (i32, i32),
    now: i64,
) -> Result<Option<String>, Error> {
    let reason = format!("Deployment 的副本数被改为 {current}，描述的期望值是 {desired}");
    info!(app = %app.name_any(), current, desired, "自愈：补回副本");
    record(client, app, Entry { at: now, class: REPLENISH.into(), target: app.name_any(), reason: reason.clone() }).await?;
    event(client, app, false, "RecoverReplenish", REPLENISH, format!("{reason}，已补回")).await;
    let after = snapshot(client, app).await?;
    // 补副本本身会改副本数：前后的副本数不比，只核对是否在区间内
    let before = Snapshot { replicas: after.replicas, ..before.clone() };
    let bad = post_check(&before, &after, range);
    if !bad.is_empty() {
        return Ok(Some(freeze(client, app, REPLENISH, &bad).await?));
    }
    Ok(None)
}

/// 描述声明的副本区间（未声明时为 1～1）
pub fn range_of(app: &App) -> (i32, i32) {
    let min = crate::workload::desired_replicas(app);
    (min, app.spec.replicas.map(|r| r.max.max(min)).unwrap_or(min))
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::{
        api::core::v1::{ContainerState, ContainerStateRunning, ContainerStatus, PodCondition, PodStatus},
        apimachinery::pkg::apis::meta::v1::Time,
        jiff::Timestamp,
    };

    fn entry(at: i64, class: &str) -> Entry {
        Entry { at, class: class.into(), target: "x".into(), reason: String::new() }
    }

    #[test]
    fn bounded_per_hour_and_by_cumulative_score() {
        let reg = Registry::load();
        let now = 100_000;
        assert!(admit(&reg, &[], RESTART, now).is_ok());
        let six: Vec<Entry> = (0..6).map(|i| entry(now - 60 * i, RESTART)).collect();
        assert!(admit(&reg, &six, RESTART, now).unwrap_err().contains("上限"));
        // 一小时以前的不算
        let old: Vec<Entry> = (0..6).map(|i| entry(now - 3700 - i, RESTART)).collect();
        assert!(admit(&reg, &old, RESTART, now).is_ok());
        // 两类合计达到累计阈值（低风险权重 1，阈值 10）
        let mixed: Vec<Entry> = (0..5).map(|i| entry(now - i, RESTART)).chain((0..4).map(|i| entry(now - i, REPLENISH))).collect();
        assert!(admit(&reg, &mixed, REPLENISH, now).unwrap_err().contains("累计分值"));
        assert!(admit(&reg, &[], "app.deploy", now).is_err(), "只允许恢复类");
    }

    fn pod(name: &str, running: bool, ready: &str, since: i64) -> Pod {
        pod_started(name, running, ready, since, since - 600)
    }

    fn pod_started(name: &str, running: bool, ready: &str, since: i64, started: i64) -> Pod {
        Pod {
            metadata: kube::api::ObjectMeta { name: Some(name.into()), ..Default::default() },
            status: Some(PodStatus {
                phase: Some("Running".into()),
                start_time: Some(Time(Timestamp::from_second(started).unwrap())),
                container_statuses: Some(vec![ContainerStatus {
                    state: Some(ContainerState { running: running.then(ContainerStateRunning::default), ..Default::default() }),
                    ..Default::default()
                }]),
                conditions: Some(vec![PodCondition {
                    type_: "Ready".into(),
                    status: ready.into(),
                    last_transition_time: Some(Time(Timestamp::from_second(since).unwrap())),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn only_running_but_not_ready_for_long_is_stuck() {
        let now = 10_000;
        assert_eq!(stuck_pod(&[pod("a", true, "False", now - 300)], now, 180), Some(("a".into(), 300)));
        assert_eq!(stuck_pod(&[pod("a", true, "False", now - 60)], now, 180), None, "刚变成未就绪");
        assert_eq!(stuck_pod(&[pod("a", false, "False", now - 300)], now, 180), None, "崩溃重启中由 K8s 处理");
        assert_eq!(stuck_pod(&[pod("a", true, "True", now - 300)], now, 180), None);
        assert_eq!(stuck_pod(&[pod_started("a", true, "False", now - 300, now - 301)], now, 180), None, "从未就绪过的归发布处理");
        let two = [pod("a", true, "False", now - 200), pod("b", true, "False", now - 500)];
        assert_eq!(stuck_pod(&two, now, 180).unwrap().0, "b", "先处理卡得最久的");
    }

    #[test]
    fn post_checks() {
        let s = Snapshot {
            generation: Some(3),
            volumes: 2,
            replicas: Some(2),
            resources: vec!["{\"limits\":{\"memory\":\"32Mi\"}}".into()],
            network: vec!["port/http/80".into()],
        };
        assert!(post_check(&s, &s, (2, 3)).is_empty());
        let changed = Snapshot { generation: Some(4), volumes: 1, replicas: Some(5), resources: vec![], network: vec![] };
        assert_eq!(post_check(&s, &changed, (2, 3)).len(), 5);
    }
}
