// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! Data：经能力提供者的生命周期接口创建和维护。
//!
//! 每个"目标"（描述的版本 + 凭证版本）依次调用 Install、Start；完成后记入注解，此后定期 Health。
//! 幂等键由内核生成且全局唯一（契约 K7）：noplan/<实例编号>/<目标>/<方法名>。
//! 删除时调用 Uninstall 且保留数据（keep_data=true），删除数据属于要人确认的动作，留给计划流程。

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use fuheng_api::released::{self, Released};
use fuheng_api::{
    Credential, Data, DataStatus, KERNEL_MANAGER, Phase,
    data::{Endpoint, OperationRef},
    keystore::{KEYSTORE_LABEL, credential_secret, data_secret, secret_ref},
    labels,
    plan::FROZEN_ANNOTATION,
};
use fuheng_proto::v0::{self as pb, health_response::Status as HStatus, operation::State};
use k8s_openapi::api::core::v1::Secret;
use kube::{
    Resource, ResourceExt,
    api::{Api, ObjectMeta, Patch, PatchParams},
    runtime::controller::Action,
};
use serde_json::json;
use tracing::{info, warn};

use crate::common::{Ctx, Error, Owner, is_not_found, owner_of, random_secret, short_hash, write_status};

/// 回滚删除失败计划新建的数据对象时，由内核打上，值是失败的计划编号
pub const DISCARD_ANNOTATION: &str = "fuheng.dev/discard-data";

pub const FINALIZER: &str = "fuheng.dev/provider-cleanup";
const APPLIED: &str = "fuheng.dev/applied";
const ATTEMPT: &str = "fuheng.dev/attempt";
/// 记录失败且不再自动重试的那一次（目标加尝试序号），避免反复提交同一个失败的操作
const FAILED: &str = "fuheng.dev/failed";
/// 进行中的操作是为哪个目标发起的。描述或凭证变了之后，不再等上一版的操作，也不把它的结果算到新版本上
const OP_TARGET: &str = "fuheng.dev/op-target";
const MAX_ATTEMPTS: u32 = 3;
/// 进行中的验证是哪个备份（失败时据此把它标为不可用）
const VERIFY_OF: &str = "fuheng.dev/verify-of";

/// 删除前判断 Data 是否确认为空（契约 P10、KN-14）：从未交给能力包，也就从未创建过实例、没有数据。
/// 只看内核写入的状态与注解。有任何交给过能力包的痕迹（含接回已释放的实例），或者无法判断，都按有数据处理
pub fn never_provisioned(obj: &serde_json::Value) -> bool {
    let absent = |v: Option<&serde_json::Value>| v.is_none_or(serde_json::Value::is_null);
    let st = &obj["status"];
    let ann = &obj["metadata"]["annotations"];
    obj.is_object()
        && ["provider", "endpoint", "operation"].iter().all(|k| absent(st.get(*k)))
        && [APPLIED, ATTEMPT, FAILED, OP_TARGET, FROZEN_ANNOTATION].iter().all(|k| absent(ann.get(*k)))
}

/// 迭代 2 的内核与参考能力包还做不到的写法
pub fn check_supported(data: &Data) -> Result<(), String> {
    let s = &data.spec;
    let mut missing = Vec::new();
    if s.backup.is_some() {
        missing.push("定时备份（backup.schedule）；可用 fuheng backup 手动备份");
    }
    if !s.init.is_empty() {
        missing.push("初始化脚本（init）");
    }
    if s.replicas.is_some_and(|r| r.min > 1) {
        missing.push("多副本（replicas.min 大于 1，托管级只提供单副本）");
    }
    if missing.is_empty() { Ok(()) } else { Err(format!("当前版本尚不支持：{}", missing.join("、"))) }
}

/// 回滚要求丢弃数据时，是否真的丢弃：只有这个 Data 自己新建的实例（编号 d-<UID>）才丢弃。
/// 接回的实例编号属于先前那个 Data，里面是原有数据，回滚只释放、保留数据
fn discards_data(data: &Data, inst: &str) -> bool {
    data.annotations().contains_key(DISCARD_ANNOTATION) && inst == format!("d-{}", data.uid().unwrap_or_default())
}

fn instance_id(data: &Data) -> String {
    data.status.as_ref().and_then(|s| s.instance_id.clone()).unwrap_or_else(|| format!("d-{}", data.uid().unwrap_or_default()))
}

/// 释放（保留数据）后的实例按实例编号登记在 Data 所在命名空间的注解上（契约 K9，见 fuheng_api::released）。
/// 之后重建同名、同模型、同协议、同实例类型的 Data 时接回其中最近释放的那个，数据随之回来。
fn released_of(data: &Data, instance: &str, provider: &str) -> Released {
    Released {
        data: data.name_any(),
        instance: instance.into(),
        provider: provider.into(),
        model: data.spec.model.clone(),
        protocol: data.spec.protocol.clone(),
        kind: data.spec.instance.clone().unwrap_or_default(),
        released_at: released::now(),
    }
}

async fn patch_ns_annotation(ctx: &Ctx, ns: &str, key: &str, value: serde_json::Value) -> Result<(), Error> {
    let api: Api<k8s_openapi::api::core::v1::Namespace> = Api::all(ctx.client.clone());
    api.patch(ns, &PatchParams::default(), &Patch::Merge(json!({ "metadata": { "annotations": { key: value } } }))).await?;
    Ok(())
}

/// 新建的 Data 若有可接回的已释放实例，返回（登记键, 登记）
async fn adoptable(ctx: &Ctx, data: &Data) -> Result<Option<(String, Released)>, Error> {
    let ns = data.namespace().unwrap_or_default();
    let api: Api<k8s_openapi::api::core::v1::Namespace> = Api::all(ctx.client.clone());
    let Some(n) = api.get_opt(&ns).await? else { return Ok(None) };
    let all = released::entries(n.annotations());
    let name = data.name_any();
    let kind = data.spec.instance.clone().unwrap_or_default();
    let Some((key, r)) = released::pick(&all, &name, &data.spec.model, &data.spec.protocol, &kind).cloned() else {
        if all.iter().any(|(_, r)| r.data == name) {
            // 不是故障：新描述换了模型、协议或实例类型，按新建处理，原实例的登记保留，可用 fuheng released 查看
            info!(data = %name, "已释放的同名实例与新描述的模型、协议或实例类型不同，不接回");
        }
        return Ok(None);
    };
    // 默认能力包已经换了：按"删除后重建即换到当前默认能力包"的约定新建（H2），不接回旧实例
    let cap = format!("data.{}", data.spec.model);
    let default = ctx.providers.find(&cap, &data.spec.protocol).await?;
    if default.as_ref().map(|f| f.key.as_str()) != Some(r.provider.as_str()) {
        return Ok(None);
    }
    Ok(Some((key, r)))
}

/// 契约 L4、K4：失败的操作 retry_safe 与 rollback_safe 都为 false 时冻结实例
fn needs_freeze(op: &pb::Operation) -> bool {
    State::try_from(op.state).is_ok_and(|s| s == State::Failed || s == State::Partial) && !op.retry_safe && !op.rollback_safe
}

fn context(key: String, o: &Owner) -> Option<pb::OperationContext> {
    // 由计划写入的对象，幂等键形如 <计划编号>/<步骤编号>/<方法名>（契约 K2、K7）
    let mut parts = key.splitn(3, '/');
    let (plan_id, step_id) = match (parts.next(), parts.next()) {
        (Some(p), Some(s)) if p.starts_with("plan-") => (p.to_string(), s.to_string()),
        _ => (String::new(), String::new()),
    };
    Some(pb::OperationContext {
        idempotency_key: key,
        plan_id,
        step_id,
        tenant: o.tenant.clone(),
        project: o.project.clone().unwrap_or_default(),
        env: o.env.clone().unwrap_or_default(),
        ..Default::default()
    })
}

fn annotation(data: &Data, k: &str) -> Option<String> {
    data.annotations().get(k).cloned()
}

async fn set_annotations(ctx: &Ctx, data: &Data, values: serde_json::Value) -> Result<(), Error> {
    let api: Api<Data> = Api::namespaced(ctx.client.clone(), &data.namespace().unwrap_or_default());
    api.patch(&data.name_any(), &PatchParams::default(), &Patch::Merge(json!({ "metadata": { "annotations": values } }))).await?;
    Ok(())
}

/// 访问账号在密钥库里的位置与版本。凭证还没就绪时返回 Err(等待原因)
async fn access_account(ctx: &Ctx, data: &Data, o: &Owner, inst: &str) -> Result<Result<(String, i64), String>, Error> {
    if let Some(c) = &data.spec.credential {
        let (ns, secret) = credential_secret(&o.tenant, &c.credential);
        let cred = Api::<Credential>::namespaced(ctx.client.clone(), &ns).get_opt(&c.credential).await?;
        let Some(cred) = cred else {
            return Ok(Err(format!("等待凭证 {} 创建", c.credential)));
        };
        let st = cred.status.clone().unwrap_or_default();
        if st.phase != Phase::Running {
            return Ok(Err(format!("等待凭证 {} 就绪：{}", c.credential, st.message.unwrap_or_else(|| st.phase.to_string()))));
        }
        return Ok(Ok((secret_ref(&ns, &secret), st.version.unwrap_or(1))));
    }
    // 没指定凭证：生成一个只属于本对象的账号，随对象删除
    let ns = data.namespace().unwrap_or_default();
    let name = data_secret(&data.name_any());
    let secrets: Api<Secret> = Api::namespaced(ctx.client.clone(), &ns);
    if secrets.get_opt(&name).await?.is_none() {
        let s = Secret {
            metadata: ObjectMeta {
                name: Some(name.clone()),
                namespace: Some(ns.clone()),
                labels: Some(BTreeMap::from([
                    (KEYSTORE_LABEL.into(), "true".into()),
                    (labels::MANAGED_BY.into(), KERNEL_MANAGER.into()),
                    (labels::TENANT.into(), o.tenant.clone()),
                ])),
                owner_references: data.controller_owner_ref(&()).map(|r| vec![r]),
                ..Default::default()
            },
            string_data: Some(BTreeMap::from([
                ("username".into(), format!("u_{}", short_hash(inst, 12))),
                ("password".into(), random_secret(32)),
            ])),
            type_: Some("Opaque".into()),
            ..Default::default()
        };
        secrets.patch(&name, &PatchParams::apply(KERNEL_MANAGER).force(), &Patch::Apply(&s)).await?;
    }
    Ok(Ok((secret_ref(&ns, &name), 1)))
}

pub async fn reconcile(data: Arc<Data>, ctx: Arc<Ctx>) -> Result<Action, Error> {
    let cur = data.status.clone().unwrap_or_default();
    let inst = instance_id(&data);
    let generation = data.metadata.generation;
    let base = DataStatus {
        instance_id: Some(inst.clone()),
        observed_generation: generation,
        provider: cur.provider.clone(),
        backups: cur.backups.clone(),
        restored: cur.restored.clone(),
        ..Default::default()
    };
    let write = |st: DataStatus| {
        let data = data.clone();
        let ctx = ctx.clone();
        async move { write_status(&ctx.client, data.as_ref(), data.status.as_ref(), &st).await }
    };

    // 能力包报告过"既不能重试也不能恢复"的实例：不再发起任何会改变状态的调用，删除也不例外，等人工解除（契约 K4）
    if let Some(f) = data.annotations().get(FROZEN_ANNOTATION) {
        let msg = format!("已冻结（{f}），不再调用能力包；人工处理后删除注解 {FROZEN_ANNOTATION} 解除");
        if cur.message.as_deref() != Some(msg.as_str()) {
            write(DataStatus { phase: Phase::Failed, message: Some(msg), endpoint: cur.endpoint.clone(), ..base }).await?;
        }
        return Ok(Action::await_change());
    }
    if data.metadata.deletion_timestamp.is_some() {
        return delete(&data, &ctx, &cur, &inst).await;
    }
    if !data.finalizers().iter().any(|f| f == FINALIZER) {
        let mut fins = data.finalizers().to_vec();
        fins.push(FINALIZER.into());
        let api: Api<Data> = Api::namespaced(ctx.client.clone(), &data.namespace().unwrap_or_default());
        api.patch(&data.name_any(), &PatchParams::default(), &Patch::Merge(json!({ "metadata": { "finalizers": fins } }))).await?;
        return Ok(Action::requeue(Duration::from_millis(200)));
    }
    let Some(owner) = owner_of(data.as_ref()) else {
        write(DataStatus { phase: Phase::Failed, message: Some("缺少租户标签，请用 fuheng apply 提交".into()), ..base }).await?;
        return Ok(Action::await_change());
    };
    // 新建的对象：先看有没有同名的已释放实例可以接回
    if cur.instance_id.is_none()
        && let Some((key, r)) = adoptable(&ctx, &data).await?
    {
        let st = DataStatus {
            phase: Phase::Progressing,
            message: Some(format!("接回此前释放、保留了数据的实例 {}", r.instance)),
            instance_id: Some(r.instance.clone()),
            provider: Some(r.provider.clone()),
            observed_generation: generation,
            ..Default::default()
        };
        write(st).await?;
        let ns = data.namespace().unwrap_or_default();
        // 只注销接回的这一个，同名的其他登记不动
        patch_ns_annotation(&ctx, &ns, &key, serde_json::Value::Null).await?;
        return Ok(Action::requeue(Duration::from_millis(500)));
    }
    if let Err(msg) = check_supported(&data) {
        write(DataStatus { phase: Phase::Unsupported, message: Some(msg), ..base }).await?;
        return Ok(Action::await_change());
    }
    let capability = format!("data.{}", data.spec.model);
    // 已交给过提供者的实例绑定在它上面：改登记表的默认值只影响新建的实例
    let Some(mut provider) = ctx.providers.bound(cur.provider.as_deref(), &capability, &data.spec.protocol).await? else {
        let (phase, msg) = match &cur.provider {
            Some(p) => (
                Phase::Failed,
                format!("实例由能力包 {p} 创建，但它现在没有登记；请重新安装它，或删除这个 Data 后重建（会换到当前默认的能力包）"),
            ),
            None => (Phase::Unsupported, format!("没有提供 {capability}（协议 {}）的能力包，请先安装", data.spec.protocol)),
        };
        write(DataStatus { phase, message: Some(msg), ..base }).await?;
        return Ok(Action::requeue(Duration::from_secs(60)));
    };
    let base = DataStatus { provider: Some(provider.key.clone()), ..base };

    let (access_ref, cred_version) = match access_account(&ctx, &data, &owner, &inst).await? {
        Ok(v) => v,
        Err(wait) => {
            write(DataStatus { phase: Phase::Progressing, message: Some(wait), ..base }).await?;
            return Ok(Action::requeue(Duration::from_secs(3)));
        }
    };
    let target = format!("g{}-c{cred_version}", generation.unwrap_or(0));
    let attempt: u32 =
        annotation(&data, ATTEMPT).and_then(|a| a.strip_prefix(&format!("{target}#")).and_then(|n| n.parse().ok())).unwrap_or(0);
    // 来自计划的写入用计划给定的编号；其余（如凭证轮换触发的重新配置）由内核另行生成
    let plan_step = data.annotations().get(fuheng_api::plan::PLAN_STEP_ANNOTATION).cloned();
    let key = |method: &str| match &plan_step {
        Some(ps) if attempt == 0 && cred_version == 1 => format!("{ps}/{method}"),
        _ => format!("noplan/{inst}/{target}-a{attempt}/{method}"),
    };
    let unreachable = |e: tonic::Status| {
        warn!(data = %data.name_any(), error = %e, "调用能力包失败");
        DataStatus {
            phase: Phase::Progressing,
            message: Some(format!("能力包 {} 暂不可达，稍后重试：{}", provider.key, e.message())),
            ..base.clone()
        }
    };

    // 0. 进行中的操作属于上一版描述：不再等它（能力包对同一实例的操作各自执行），按新描述重新发起。
    //    否则回滚改回正确规格后，还要等错误规格的操作超时，并把它的失败当成回滚的失败
    if let Some(op_ref) = &cur.operation
        && annotation(&data, OP_TARGET).is_some_and(|t| t != target)
    {
        write(DataStatus {
            phase: Phase::Progressing,
            message: Some(format!("描述已更新，不再等待上一版的 {}（{}），按新描述重新执行", op_ref.method, op_ref.id)),
            operation: None,
            endpoint: cur.endpoint.clone(),
            ..base
        })
        .await?;
        set_annotations(&ctx, &data, json!({ OP_TARGET: null })).await?;
        return Ok(Action::requeue(Duration::from_millis(500)));
    }

    // 1. 有进行中的操作：查结果
    if let Some(op_ref) = &cur.operation {
        let op = match provider.client.get_operation(pb::GetOperationRequest { operation_id: op_ref.id.clone() }).await {
            Ok(r) => r.into_inner(),
            Err(e) if e.code() == tonic::Code::NotFound => {
                // 提供者丢了这次操作：重新发起，幂等键不变
                write(DataStatus {
                    phase: Phase::Progressing,
                    message: Some("能力包没有这次操作的记录，重新发起".into()),
                    operation: None,
                    ..base
                })
                .await?;
                return Ok(Action::requeue(Duration::from_secs(1)));
            }
            Err(e) => {
                write(DataStatus { operation: cur.operation.clone(), ..unreachable(e) }).await?;
                return Ok(Action::requeue(Duration::from_secs(10)));
            }
        };
        if !fuheng_proto::is_done(&op) {
            let msg = format!(
                "{} 进行中（{}%）{}",
                op_ref.method,
                op.progress_percent,
                op.completed_substeps.last().map(|s| format!("，已完成 {s}")).unwrap_or_default()
            );
            write(DataStatus { phase: Phase::Progressing, message: Some(msg), operation: cur.operation.clone(), ..base }).await?;
            return Ok(Action::requeue(Duration::from_secs(2)));
        }
        // 备份、验证是调整类动作：成败都不改变对象的可用状态，只记录结果（契约 K11）
        if op_ref.method == "Backup" || op_ref.method == "VerifyBackup" {
            let ok = State::try_from(op.state) == Ok(State::Succeeded);
            let (backups, msg) = match (op_ref.method.as_str(), ok) {
                ("Backup", true) => (
                    crate::backup::push(&cur.backups, &op.outputs, &inst),
                    format!(
                        "备份 {} 完成（{} 字节）",
                        op.outputs.get("backup_id").cloned().unwrap_or_default(),
                        op.outputs.get("size_bytes").cloned().unwrap_or_default()
                    ),
                ),
                ("Backup", false) => (cur.backups.clone(), format!("备份失败：{}", fuheng_proto::error_text(&op))),
                (_, true) => {
                    let id = op.outputs.get("backup_id").cloned().unwrap_or_default();
                    (
                        crate::backup::set_verified(&cur.backups, &id, "passed"),
                        format!("备份 {id} 验证通过：{}", op.outputs.get("detail").cloned().unwrap_or_default()),
                    )
                }
                (_, false) => {
                    let id = annotation(&data, VERIFY_OF).unwrap_or_default();
                    let unusable = op.error.as_ref().is_some_and(|e| !e.retryable);
                    let list = if unusable { crate::backup::set_verified(&cur.backups, &id, "failed") } else { cur.backups.clone() };
                    (list, format!("备份 {id} 验证未通过：{}", fuheng_proto::error_text(&op)))
                }
            };
            audit_adjust(&data, &owner, if op_ref.method == "Backup" { "backup.create" } else { "backup.verify" }, ok, &msg).await;
            let st =
                DataStatus { phase: Phase::Running, message: Some(msg), endpoint: cur.endpoint.clone(), backups, operation: None, ..base };
            write(st).await?;
            return Ok(Action::requeue(Duration::from_secs(5)));
        }
        if State::try_from(op.state) != Ok(State::Succeeded) {
            if needs_freeze(&op) {
                let mark = format!("provider:{}", op_ref.id);
                set_annotations(&ctx, &data, json!({ FROZEN_ANNOTATION: mark })).await?;
                let msg = format!("{} 失败且能力包报告无法重试、无法恢复，已冻结转人工：{}", op_ref.method, fuheng_proto::error_text(&op));
                write(DataStatus { phase: Phase::Failed, message: Some(msg), operation: None, ..base }).await?;
                return Ok(Action::await_change());
            }
            let retryable = op.error.as_ref().is_some_and(|e| e.retryable) && attempt + 1 < MAX_ATTEMPTS;
            let msg = format!("{} 失败：{}{}", op_ref.method, fuheng_proto::error_text(&op), if retryable { "；稍后自动重试" } else { "" });
            if retryable {
                set_annotations(&ctx, &data, json!({ ATTEMPT: format!("{target}#{}", attempt + 1) })).await?;
            } else {
                set_annotations(&ctx, &data, json!({ FAILED: format!("{target}-a{attempt}") })).await?;
            }
            write(DataStatus { phase: Phase::Failed, message: Some(msg), operation: None, ..base }).await?;
            // 不重试时也定期回看：凭证轮换等外部变化会产生新的目标
            return Ok(Action::requeue(Duration::from_secs(if retryable { 10 } else { 60 })));
        }
        if op_ref.method == "Install" {
            let r = pb::InstanceRequest {
                context: context(key("Start"), &owner),
                instance: Some(pb::InstanceRef { instance_id: inst.clone() }),
            };
            return match provider.client.start(r).await {
                Ok(op) => {
                    let op = op.into_inner();
                    let st = DataStatus {
                        phase: Phase::Progressing,
                        message: Some("Start 进行中".into()),
                        operation: Some(OperationRef { id: op.id, method: "Start".into() }),
                        ..base
                    };
                    write(st).await?;
                    Ok(Action::requeue(Duration::from_secs(1)))
                }
                Err(e) => {
                    write(DataStatus { operation: cur.operation.clone(), ..unreachable(e) }).await?;
                    Ok(Action::requeue(Duration::from_secs(10)))
                }
            };
        }
        // 恢复成功：记下恢复了哪个备份，同一个值不再恢复（契约 K11）
        if op_ref.method == "Restore" {
            let backup = op.outputs.get("backup_id").cloned().unwrap_or_default();
            let restored = fuheng_api::data::Restored { backup: backup.clone(), at: released::now(), operation: Some(op_ref.id.clone()) };
            set_annotations(&ctx, &data, json!({ APPLIED: target, ATTEMPT: null, FAILED: null })).await?;
            let st = DataStatus {
                phase: Phase::Running,
                message: Some(format!("已从备份 {backup} 恢复")),
                endpoint: cur.endpoint.clone(),
                restored: Some(restored),
                ..base
            };
            write(st).await?;
            return Ok(Action::requeue(Duration::from_secs(60)));
        }
        // Start 成功：可用
        let out = &op.outputs;
        let endpoint = Endpoint {
            host: out.get("host").cloned().unwrap_or_default(),
            port: out.get("port").and_then(|p| p.parse().ok()).unwrap_or_default(),
            database: out.get("database").cloned().unwrap_or_default(),
        };
        // 描述要求从备份恢复（新建时即恢复到新实例，已有实例即覆盖）：先恢复再算就绪
        if let Some(b) = crate::backup::pending_restore(&data, &cur) {
            let cur = DataStatus { endpoint: Some(endpoint), ..cur.clone() };
            return start_restore(&data, &ctx, &owner, &mut provider, &cur, base, &inst, &b, key("Restore")).await;
        }
        set_annotations(&ctx, &data, json!({ APPLIED: target, ATTEMPT: null, FAILED: null })).await?;
        write(DataStatus { phase: Phase::Running, endpoint: Some(endpoint), ..base }).await?;
        return Ok(Action::requeue(Duration::from_secs(60)));
    }

    // 2. 当前目标已完成：先处理备份、验证请求，再定期检查健康
    if annotation(&data, APPLIED).as_deref() == Some(target.as_str()) && cur.endpoint.is_some() {
        if let Some(a) = adjust(&data, &ctx, &owner, &mut provider, &cur, &base, &inst).await? {
            return Ok(a);
        }
        let health = provider.client.health(pb::HealthRequest { instance: Some(pb::InstanceRef { instance_id: inst.clone() }) }).await;
        let st = match health.map(|h| h.into_inner()) {
            Ok(h) => match HStatus::try_from(h.status) {
                // 健康时保留上一次调整（备份、验证、恢复）的结果说明，直到下一次调整
                Ok(HStatus::Healthy) => DataStatus {
                    phase: Phase::Running,
                    endpoint: cur.endpoint.clone(),
                    message: cur.message.clone().filter(|_| cur.phase == Phase::Running),
                    ..base
                },
                // 健康状态不明（如检查超时）不当作故障，保持现状
                Ok(HStatus::Unknown) | Ok(HStatus::Unspecified) | Err(_) => cur.clone(),
                Ok(_) => DataStatus {
                    phase: Phase::Failed,
                    message: Some(format!("健康检查未通过：{}", h.detail)),
                    endpoint: cur.endpoint.clone(),
                    ..base
                },
            },
            Err(_) => cur.clone(),
        };
        write(st).await?;
        return Ok(Action::requeue(Duration::from_secs(60)));
    }

    // 3. 当前目标尚未完成：发起 Install（对已存在的实例，Install 只补齐差异并更新口令）
    if annotation(&data, FAILED).as_deref() == Some(format!("{target}-a{attempt}").as_str()) {
        return Ok(Action::requeue(Duration::from_secs(60)));
    }
    let spec_json = serde_json::to_value(&data.spec).unwrap_or_default();
    let res = data.spec.resources.clone().unwrap_or_default();
    let req = pb::InstallRequest {
        context: context(key("Install"), &owner),
        instance_id: inst.clone(),
        engine_version: data.spec.engine.as_ref().map(|e| e.version.clone()).unwrap_or_default(),
        spec: Some(fuheng_proto::json_to_struct(&spec_json)),
        resources: Some(pb::Resources {
            cpu: res.cpu.unwrap_or_default(),
            memory: res.memory.unwrap_or_default(),
            storage: spec_json.pointer("/targets/size").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
            replicas: 1,
        }),
        secrets: vec![pb::SecretMount { name: "access".into(), r#ref: access_ref }],
    };
    match provider.client.install(req).await {
        Ok(op) => {
            let op = op.into_inner();
            set_annotations(&ctx, &data, json!({ OP_TARGET: target })).await?;
            let st = DataStatus {
                phase: Phase::Progressing,
                message: Some(format!("正在由能力包 {} 创建", provider.key)),
                operation: Some(OperationRef { id: op.id, method: "Install".into() }),
                endpoint: cur.endpoint.clone(),
                ..base
            };
            write(st).await?;
            Ok(Action::requeue(Duration::from_secs(1)))
        }
        Err(e) => {
            write(unreachable(e)).await?;
            Ok(Action::requeue(Duration::from_secs(10)))
        }
    }
}

/// 发起 Restore：恢复到本实例（契约 L13；新建的 Data 即"恢复到新实例"）
#[allow(clippy::too_many_arguments)]
async fn start_restore(
    data: &Data,
    ctx: &Ctx,
    owner: &Owner,
    provider: &mut crate::provider::Found,
    cur: &DataStatus,
    base: DataStatus,
    inst: &str,
    backup: &str,
    key: String,
) -> Result<Action, Error> {
    let req = pb::RestoreRequest {
        context: context(key, owner),
        instance: Some(pb::InstanceRef { instance_id: inst.to_string() }),
        backup_id: backup.to_string(),
        point_in_time: None,
        target_instance_id: String::new(),
    };
    let st = match provider.client.restore(req).await {
        Ok(op) => DataStatus {
            phase: Phase::Progressing,
            message: Some(format!("正在从备份 {backup} 恢复")),
            operation: Some(OperationRef { id: op.into_inner().id, method: "Restore".into() }),
            endpoint: cur.endpoint.clone(),
            ..base
        },
        Err(e) => DataStatus {
            phase: Phase::Progressing,
            message: Some(format!("能力包 {} 暂不可达，稍后重试：{}", provider.key, e.message())),
            endpoint: cur.endpoint.clone(),
            ..base
        },
    };
    write_status(&ctx.client, data, data.status.as_ref(), &st).await?;
    Ok(Action::requeue(Duration::from_secs(2)))
}

/// 对象健康时处理调整类请求：还没做的恢复（内核重启等情形）、备份请求、验证请求。没有要做的返回 None
async fn adjust(
    data: &Data,
    ctx: &Ctx,
    owner: &Owner,
    provider: &mut crate::provider::Found,
    cur: &DataStatus,
    base: &DataStatus,
    inst: &str,
) -> Result<Option<Action>, Error> {
    if let Some(b) = crate::backup::pending_restore(data, cur) {
        let ps = data.annotations().get(fuheng_api::plan::PLAN_STEP_ANNOTATION).cloned();
        let key = ps.map(|p| format!("{p}/Restore")).unwrap_or_else(|| format!("noplan/{inst}/restore-{b}/Restore"));
        return start_restore(data, ctx, owner, provider, cur, base.clone(), inst, &b, key).await.map(Some);
    }
    let (want_backup, want_verify) = crate::backup::requests(&ctx.client, data).await?;
    let write_msg = |msg: String| DataStatus { phase: Phase::Running, message: Some(msg), endpoint: cur.endpoint.clone(), ..base.clone() };
    if let Some(nonce) = want_backup {
        crate::backup::take(&ctx.client, data, &crate::backup::backup_key(&data.name_any())).await?;
        let now = k8s_openapi::jiff::Timestamp::now().as_second();
        if crate::backup::over_limit(&cur.backups, now) {
            let msg =
                format!("备份请求 {nonce} 未执行：每个对象每小时最多备份 {} 次（backup.create 的频率上限）", crate::backup::MAX_PER_HOUR);
            audit_adjust(data, owner, "backup.create", false, &msg).await;
            write_status(&ctx.client, data, data.status.as_ref(), &write_msg(msg)).await?;
            return Ok(Some(Action::requeue(Duration::from_secs(5))));
        }
        let req = pb::BackupRequest {
            context: context(format!("backup/{inst}/{nonce}"), owner),
            instance: Some(pb::InstanceRef { instance_id: inst.to_string() }),
            r#type: "full".into(),
            destination: crate::backup::destination(&owner.tenant),
        };
        let st = match provider.client.backup(req).await {
            Ok(op) => DataStatus {
                phase: Phase::Running,
                message: Some("备份进行中".into()),
                operation: Some(OperationRef { id: op.into_inner().id, method: "Backup".into() }),
                endpoint: cur.endpoint.clone(),
                ..base.clone()
            },
            Err(e) => write_msg(format!("备份请求 {nonce} 未执行：能力包 {} 不可达：{}", provider.key, e.message())),
        };
        write_status(&ctx.client, data, data.status.as_ref(), &st).await?;
        return Ok(Some(Action::requeue(Duration::from_secs(2))));
    }
    if let Some((id, nonce)) = want_verify {
        crate::backup::take(&ctx.client, data, &crate::backup::verify_key(&data.name_any())).await?;
        if !cur.backups.iter().any(|b| b.id == id) {
            let msg = format!("验证请求 {nonce} 未执行：{} 的状态里没有备份 {id}", data.name_any());
            write_status(&ctx.client, data, data.status.as_ref(), &write_msg(msg)).await?;
            return Ok(Some(Action::requeue(Duration::from_secs(5))));
        }
        set_annotations(ctx, data, json!({ VERIFY_OF: id })).await?;
        let req = pb::VerifyBackupRequest {
            context: context(format!("verify/{id}/{nonce}"), owner),
            backup_id: id.clone(),
            scratch_instance_id: format!("v{}", short_hash(&nonce, 10)),
        };
        let st = match provider.client.verify_backup(req).await {
            Ok(op) => DataStatus {
                phase: Phase::Running,
                message: Some(format!("正在验证备份 {id}")),
                operation: Some(OperationRef { id: op.into_inner().id, method: "VerifyBackup".into() }),
                endpoint: cur.endpoint.clone(),
                ..base.clone()
            },
            Err(e) => write_msg(format!("验证请求 {nonce} 未执行：能力包 {} 不可达：{}", provider.key, e.message())),
        };
        write_status(&ctx.client, data, data.status.as_ref(), &st).await?;
        return Ok(Some(Action::requeue(Duration::from_secs(2))));
    }
    Ok(None)
}

/// 调整类动作（备份、验证）的审计记录：发起方是内核，按请求表里的请求执行
async fn audit_adjust(data: &Data, owner: &Owner, class: &str, ok: bool, reason: &str) {
    let scope = fuheng_api::audit::Scope {
        scope: None,
        tenant: Some(owner.tenant.clone()),
        project: owner.project.clone(),
        env: owner.env.clone(),
    };
    let actor = fuheng_api::audit::Actor { kind: "system".into(), id: crate::plan::KERNEL_USER.into(), on_behalf_of: None };
    let mut r = fuheng_api::audit::Record::new(scope, actor, class, if ok { "succeeded" } else { "failed" });
    r.action.class = Some(class.into());
    r.object = Some(fuheng_api::audit::ObjectRef { kind: "Data".into(), name: data.name_any(), project: owner.project.clone() });
    r.reason = Some(reason.to_string());
    crate::audit::record(r).await;
}

async fn delete(data: &Data, ctx: &Ctx, cur: &DataStatus, inst: &str) -> Result<Action, Error> {
    if !data.finalizers().iter().any(|f| f == FINALIZER) {
        return Ok(Action::await_change());
    }
    let release = || async {
        let api: Api<Data> = Api::namespaced(ctx.client.clone(), &data.namespace().unwrap_or_default());
        let fins: Vec<String> = data.finalizers().iter().filter(|f| *f != FINALIZER).cloned().collect();
        match api.patch(&data.name_any(), &PatchParams::default(), &Patch::Merge(json!({ "metadata": { "finalizers": fins } }))).await {
            Ok(_) => Ok(()),
            Err(e) if is_not_found(&e) => Ok(()),
            Err(e) => Err(Error::from(e)),
        }
    };
    let owner = owner_of(data);
    // 只找创建它的提供者：交给别的能力包，它不认识这个实例，原实例会无人清理
    let provider = match cur.provider.as_deref() {
        Some(p) => ctx.providers.named(p).await?,
        None => None,
    };
    // 从没交给过提供者，或提供者已被移除：直接放行
    let (Some(mut provider), Some(owner), Some(_)) = (provider, owner, cur.provider.as_ref()) else {
        release().await?;
        return Ok(Action::await_change());
    };
    let deleting = |msg: String, op: Option<OperationRef>| DataStatus {
        phase: Phase::Deleting,
        message: Some(msg),
        operation: op,
        instance_id: Some(inst.to_string()),
        provider: cur.provider.clone(),
        observed_generation: data.metadata.generation,
        ..Default::default()
    };
    if let Some(op_ref) = cur.operation.as_ref().filter(|o| o.method == "Uninstall") {
        let op = match provider.client.get_operation(pb::GetOperationRequest { operation_id: op_ref.id.clone() }).await {
            Ok(r) => r.into_inner(),
            Err(e) if e.code() == tonic::Code::NotFound => {
                write_status(&ctx.client, data, data.status.as_ref(), &deleting("重新发起 Uninstall".into(), None)).await?;
                return Ok(Action::requeue(Duration::from_secs(1)));
            }
            Err(_) => return Ok(Action::requeue(Duration::from_secs(10))),
        };
        if !fuheng_proto::is_done(&op) {
            return Ok(Action::requeue(Duration::from_secs(2)));
        }
        if State::try_from(op.state) == Ok(State::Succeeded) {
            if !discards_data(data, inst) {
                let r = released_of(data, inst, cur.provider.as_deref().unwrap_or_default());
                let ns = data.namespace().unwrap_or_default();
                patch_ns_annotation(
                    ctx,
                    &ns,
                    &released::key(inst),
                    serde_json::Value::String(serde_json::to_string(&r).unwrap_or_default()),
                )
                .await?;
            }
            release().await?;
            return Ok(Action::await_change());
        }
        let msg = format!("Uninstall 失败：{}；排除后可再次删除", fuheng_proto::error_text(&op));
        write_status(&ctx.client, data, data.status.as_ref(), &deleting(msg, None)).await?;
        return Ok(Action::requeue(Duration::from_secs(30)));
    }
    // 只有回滚删除"失败计划自己新建的数据对象"、且实例确是它新建的时，才连数据一起清掉
    let discard = discards_data(data, inst);
    let req = pb::UninstallRequest {
        // 幂等键带上 Data 的 UID：同一实例被接回后再次释放是新的一次操作，不能拿上次的结果顶替
        context: context(format!("noplan/{inst}/delete-{}/Uninstall", data.uid().unwrap_or_default()), &owner),
        instance: Some(pb::InstanceRef { instance_id: inst.to_string() }),
        keep_data: !discard,
    };
    match provider.client.uninstall(req).await {
        Ok(op) => {
            let op = op.into_inner();
            let what = if discard {
                "正在移除回滚中新建的实例（连同数据）"
            } else if data.annotations().contains_key(DISCARD_ANNOTATION) {
                "回滚删除的是接回的原有实例：只释放，保留数据"
            } else {
                "正在释放实例（保留数据）"
            };
            let st = deleting(what.into(), Some(OperationRef { id: op.id, method: "Uninstall".into() }));
            write_status(&ctx.client, data, data.status.as_ref(), &st).await?;
            Ok(Action::requeue(Duration::from_secs(1)))
        }
        Err(_) => Ok(Action::requeue(Duration::from_secs(10))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_provisioned_only_without_any_trace() {
        let unborn = json!({ "metadata": { "name": "db" }, "status": { "phase": "Unsupported", "instanceId": "d-1" } });
        assert!(never_provisioned(&unborn));
        assert!(never_provisioned(&json!({ "metadata": { "name": "db" } })), "内核还没处理过");
        // 交给过能力包、接回过实例、操作进行中、完成过、失败过、冻结：都可能有数据
        for st in [
            json!({ "provider": "pg" }),
            json!({ "endpoint": { "host": "h", "port": 5432 } }),
            json!({ "operation": { "id": "o", "method": "Install" } }),
        ] {
            assert!(!never_provisioned(&json!({ "metadata": {}, "status": st })), "{st}");
        }
        for a in [APPLIED, ATTEMPT, FAILED, OP_TARGET, FROZEN_ANNOTATION] {
            assert!(!never_provisioned(&json!({ "metadata": { "annotations": { a: "x" } } })), "{a}");
        }
        assert!(!never_provisioned(&serde_json::Value::Null), "读不出来的按有数据处理");
    }

    #[test]
    fn freeze_only_when_neither_retry_nor_rollback_is_safe() {
        let mut op = fuheng_proto::failed("op-1".into(), pb::error::Code::Internal, "x".into(), false);
        assert!(!needs_freeze(&op), "默认失败：调用前没有改变状态，不冻结");
        op.retry_safe = false;
        assert!(!needs_freeze(&op), "还能按上一版恢复，不冻结");
        op.rollback_safe = false;
        assert!(needs_freeze(&op));
        op.state = State::Partial as i32;
        assert!(needs_freeze(&op));
        op.state = State::Succeeded as i32;
        assert!(!needs_freeze(&op));
    }

    #[test]
    fn rollback_never_discards_adopted_instance() {
        let mut d = data(
            "model: relational
protocol: postgres
data_class: internal
",
        );
        d.metadata.uid = Some("u1".into());
        // 没有丢弃标记：一律保留
        assert!(!discards_data(&d, "d-u1"));
        d.metadata.annotations = Some(std::collections::BTreeMap::from([(DISCARD_ANNOTATION.into(), "plan-x".into())]));
        // 本对象新建的实例：丢弃
        assert!(discards_data(&d, "d-u1"));
        // 接回的实例（编号属于先前的 Data）：保留
        assert!(!discards_data(&d, "d-old-uid"));
    }

    fn data(y: &str) -> Data {
        Data::new("orders", serde_yaml::from_str(y).unwrap())
    }

    #[test]
    fn unsupported_features_listed() {
        let d = data(
            "model: relational\nprotocol: postgres\ndata_class: internal\nbackup: { schedule: '0 3 * * *' }\nreplicas: { min: 2, max: 3 }\n",
        );
        let msg = check_supported(&d).unwrap_err();
        assert!(msg.contains("backup") && msg.contains("replicas.min"), "{msg}");
        assert!(check_supported(&data("model: relational\nprotocol: postgres\ndata_class: internal\n")).is_ok());
    }
}
