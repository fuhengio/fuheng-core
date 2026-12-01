// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0
//
// S4 摸底：模拟内核调用适配器，逐条检验契约生命周期语义。

use std::time::{Duration, Instant};

use s4_provider::v0::{
    self as pb, error::Code, health_response::Status as HStatus, operation::State,
    provider_lifecycle_client::ProviderLifecycleClient,
};

fn ctx(key: &str, dry: bool) -> Option<pb::OperationContext> {
    Some(pb::OperationContext {
        idempotency_key: key.into(),
        plan_id: "plan-s4".into(),
        step_id: "s1".into(),
        tenant: "acme".into(),
        project: "demo".into(),
        env: "dev".into(),
        dry_run: dry,
        ..Default::default()
    })
}

fn inst(id: &str) -> Option<pb::InstanceRef> {
    Some(pb::InstanceRef { instance_id: id.into() })
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut c = ProviderLifecycleClient::connect("http://127.0.0.1:50051").await?;
    let mut pass = 0;
    let mut total = 0;
    let mut check = |name: &str, ok: bool, detail: String| {
        total += 1;
        if ok { pass += 1; }
        println!("[{}] {name}{}", if ok { "通过" } else { "失败" }, if detail.is_empty() { String::new() } else { format!("  —— {detail}") });
    };
    let id = "redis-s4";
    let run = format!("{}", std::process::id());

    let d = c.describe(pb::DescribeRequest {}).await?.into_inner();
    check("Describe 返回能力与合规级别", d.capability == "data.kv" && d.conformance_level == "hosted", format!("{} / {}", d.capability, d.conformance_level));

    let dry = c.install(pb::InstallRequest { context: ctx(&format!("{run}-dry"), true), instance_id: id.into(), engine_version: "7".into(), ..Default::default() }).await?.into_inner();
    let h0 = c.health(pb::HealthRequest { instance: inst(id) }).await?.into_inner();
    check("L5 试运行返回将要发生的事且不改状态", dry.state == State::Succeeded as i32 && h0.status == HStatus::Unknown as i32,
          dry.outputs.values().next().cloned().unwrap_or_default());

    let t0 = Instant::now();
    let key = format!("{run}-install");
    let a = c.install(pb::InstallRequest { context: ctx(&key, false), instance_id: id.into(), engine_version: "7".into(), ..Default::default() }).await?.into_inner();
    let returned_in = t0.elapsed();
    check("L1 异步：立即返回未完成的操作", a.state == State::Accepted as i32 || a.state == State::Running as i32, format!("{:.0} 毫秒后返回", returned_in.as_secs_f64() * 1000.0));

    let b = c.install(pb::InstallRequest { context: ctx(&key, false), instance_id: id.into(), engine_version: "7".into(), ..Default::default() }).await?.into_inner();
    check("L2 同一幂等键、同样参数，返回同一个操作", a.id == b.id, b.id.clone());

    let x = c.install(pb::InstallRequest { context: ctx(&key, false), instance_id: id.into(), engine_version: "8".into(), ..Default::default() }).await?.into_inner();
    check("L2 同一幂等键、不同参数，返回 CONFLICT", x.error.as_ref().map(|e| e.code) == Some(Code::Conflict as i32), x.error.map(|e| e.message).unwrap_or_default());

    let mut op = a.clone();
    while op.state != State::Succeeded as i32 && op.state != State::Failed as i32 && t0.elapsed() < Duration::from_secs(150) {
        tokio::time::sleep(Duration::from_millis(200)).await;
        op = c.get_operation(pb::GetOperationRequest { operation_id: a.id.clone() }).await?.into_inner();
    }
    check("GetOperation 查到安装完成", op.state == State::Succeeded as i32,
          format!("{:.1} 秒，地址 {}", t0.elapsed().as_secs_f64(), op.outputs.get("endpoint").cloned().unwrap_or_default()));

    let h = c.health(pb::HealthRequest { instance: inst(id) }).await?.into_inner();
    check("Health 实际连上 Redis 并收到响应", h.status == HStatus::Healthy as i32, h.detail);

    let u = c.upgrade(pb::UpgradeRequest { context: ctx(&format!("{run}-up"), false), instance: inst(id), target_engine_version: "8".into() }).await?.into_inner();
    check("L9 托管级不提供的方法明确返回 UNSUPPORTED", u.error.as_ref().map(|e| e.code) == Some(Code::Unsupported as i32), u.error.map(|e| e.message).unwrap_or_default());

    let s = c.describe_schema(pb::DescribeSchemaRequest { instance: inst(id) }).await;
    check("不返回操作的方法用 gRPC 的 UNIMPLEMENTED 表示不支持", matches!(&s, Err(e) if e.code() == tonic::Code::Unimplemented), String::new());

    let un = c.uninstall(pb::UninstallRequest { context: ctx(&format!("{run}-un"), false), instance: inst(id), keep_data: true }).await?.into_inner();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let h2 = c.health(pb::HealthRequest { instance: inst(id) }).await?.into_inner();
    check("Uninstall 后健康检查不再是 HEALTHY", un.state == State::Succeeded as i32 && h2.status != HStatus::Healthy as i32, h2.detail);

    println!("\n合计 {pass}/{total} 项通过");
    Ok(())
}
