// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0
//
// S4 摸底：按契约生命周期接口实现的最小 Redis 适配器（托管级）。
// 实现 Describe、Install、Health、GetOperation、Uninstall；其余方法按契约 L9 返回"不支持"。
// 遵守的语义：L1 异步、L2 幂等（同键同参返回同一操作，同键异参返回 CONFLICT）、L5 试运行不改状态。

use std::{collections::HashMap, sync::Arc, time::Duration};

use k8s_openapi::api::{
    apps::v1::{Deployment, DeploymentSpec},
    core::v1::{Container, ContainerPort, PodSpec, PodTemplateSpec, Service, ServicePort, ServiceSpec},
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta};
use kube::{
    api::{Api, DeleteParams, Patch, PatchParams},
    Client,
};
use s4_provider::v0::{
    self as pb,
    error::Code,
    health_response::Status as HStatus,
    operation::State,
    provider_lifecycle_server::{ProviderLifecycle, ProviderLifecycleServer},
};
use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::TcpStream, sync::Mutex};
use tonic::{Request, Response, Status};

const IMAGE: &str = "docker.io/library/redis:7-alpine";
const MANAGER: &str = "fuheng-provider-redis";

#[derive(Default)]
struct State_ {
    keys: HashMap<String, (String, String)>, // 幂等键 → (参数指纹, 操作编号)
    ops: HashMap<String, pb::Operation>,
    where_is: HashMap<String, String>,       // 实例编号 → 命名空间
}

#[derive(Clone)]
struct Adapter {
    client: Client,
    st: Arc<Mutex<State_>>,
}

fn now() -> Option<prost_types::Timestamp> {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    Some(prost_types::Timestamp { seconds: d.as_secs() as i64, nanos: d.subsec_nanos() as i32 })
}

fn failed(code: Code, msg: &str) -> pb::Operation {
    pb::Operation {
        id: format!("op-{}", uuid::Uuid::new_v4()),
        state: State::Failed as i32,
        error: Some(pb::Error { code: code as i32, message: msg.into(), retryable: false, remediation: String::new() }),
        retry_safe: true,
        rollback_safe: true,
        finished_at: now(),
        ..Default::default()
    }
}

fn namespace(ctx: &pb::OperationContext) -> String {
    let mut ns = format!("f-{}-{}-{}", ctx.tenant, ctx.project, ctx.env);
    ns.truncate(63);
    ns
}

fn labels(id: &str) -> std::collections::BTreeMap<String, String> {
    [("app.kubernetes.io/name".to_string(), id.to_string()), ("app.kubernetes.io/managed-by".to_string(), MANAGER.to_string())].into()
}

impl Adapter {
    /// 幂等登记：返回 Ok(新操作编号) 或 Err(应直接返回的操作)
    async fn admit(&self, ctx: &pb::OperationContext, fingerprint: String) -> Result<String, pb::Operation> {
        if ctx.idempotency_key.is_empty() {
            return Err(failed(Code::InvalidArgument, "缺少幂等键"));
        }
        let mut st = self.st.lock().await;
        if let Some((fp, op_id)) = st.keys.get(&ctx.idempotency_key) {
            return Err(if *fp == fingerprint {
                st.ops[op_id].clone()
            } else {
                failed(Code::Conflict, "幂等键相同但参数不同")
            });
        }
        let op = pb::Operation { id: format!("op-{}", uuid::Uuid::new_v4()), state: State::Accepted as i32, started_at: now(), ..Default::default() };
        let id = op.id.clone();
        st.keys.insert(ctx.idempotency_key.clone(), (fingerprint, id.clone()));
        st.ops.insert(id.clone(), op);
        Ok(id)
    }

    async fn finish(&self, id: &str, state: State, outputs: HashMap<String, String>, err: Option<(Code, String)>) {
        let mut st = self.st.lock().await;
        if let Some(op) = st.ops.get_mut(id) {
            op.state = state as i32;
            op.progress_percent = 100;
            op.outputs = outputs;
            op.finished_at = now();
            op.retry_safe = true;
            op.rollback_safe = true;
            op.error = err.map(|(c, m)| pb::Error { code: c as i32, message: m, retryable: true, remediation: String::new() });
        }
    }

    async fn deploy(&self, ns: &str, id: &str) -> Result<(), kube::Error> {
        let pp = PatchParams::apply(MANAGER).force();
        let l = labels(id);
        let d = Deployment {
            metadata: ObjectMeta { name: Some(id.into()), namespace: Some(ns.into()), labels: Some(l.clone()), ..Default::default() },
            spec: DeploymentSpec {
                replicas: Some(1),
                selector: LabelSelector { match_labels: Some(l.clone()), ..Default::default() },
                template: PodTemplateSpec {
                    metadata: Some(ObjectMeta { labels: Some(l.clone()), ..Default::default() }),
                    spec: Some(PodSpec {
                        containers: vec![Container {
                            name: "redis".into(),
                            image: Some(IMAGE.into()),
                            ports: Some(vec![ContainerPort { container_port: 6379, ..Default::default() }]),
                            ..Default::default()
                        }],
                        ..Default::default()
                    }),
                },
                ..Default::default()
            },
            ..Default::default()
        };
        Api::<Deployment>::namespaced(self.client.clone(), ns).patch(id, &pp, &Patch::Apply(&d)).await?;
        let s = Service {
            metadata: ObjectMeta { name: Some(id.into()), namespace: Some(ns.into()), labels: Some(l.clone()), ..Default::default() },
            spec: Some(ServiceSpec {
                selector: Some(l),
                ports: Some(vec![ServicePort { name: Some("redis".into()), port: 6379, ..Default::default() }]),
                ..Default::default()
            }),
            ..Default::default()
        };
        Api::<Service>::namespaced(self.client.clone(), ns).patch(id, &pp, &Patch::Apply(&s)).await?;
        Ok(())
    }

    async fn ready(&self, ns: &str, id: &str) -> bool {
        Api::<Deployment>::namespaced(self.client.clone(), ns)
            .get_opt(id)
            .await
            .ok()
            .flatten()
            .and_then(|d| d.status)
            .and_then(|s| s.ready_replicas)
            .unwrap_or(0)
            >= 1
    }

    async fn ping(&self, ns: &str, id: &str) -> Result<String, String> {
        let svc = Api::<Service>::namespaced(self.client.clone(), ns).get(id).await.map_err(|e| e.to_string())?;
        let ip = svc.spec.and_then(|s| s.cluster_ip).ok_or("服务没有地址")?;
        let mut conn = tokio::time::timeout(Duration::from_secs(2), TcpStream::connect((ip.as_str(), 6379)))
            .await
            .map_err(|_| "连接超时".to_string())?
            .map_err(|e| e.to_string())?;
        conn.write_all(b"PING\r\n").await.map_err(|e| e.to_string())?;
        let mut buf = [0u8; 16];
        let n = tokio::time::timeout(Duration::from_secs(2), conn.read(&mut buf)).await.map_err(|_| "读取超时".to_string())?.map_err(|e| e.to_string())?;
        Ok(String::from_utf8_lossy(&buf[..n]).trim().to_string())
    }
}

#[tonic::async_trait]
impl ProviderLifecycle for Adapter {
    async fn describe(&self, _r: Request<pb::DescribeRequest>) -> Result<Response<pb::DescribeResponse>, Status> {
        Ok(Response::new(pb::DescribeResponse {
            provider: "redis-hosted".into(),
            capability: "data.kv".into(),
            contract_version: "v0".into(),
            conformance_level: "hosted".into(),
            engine_versions: vec!["7".into()],
            actions: vec![pb::ActionDescriptor { name: "restart".into(), action_class: "recover.restart".into(), description: "重启实例".into(), params_schema: None }],
            supported_methods: ["Describe", "Install", "Health", "GetOperation", "Uninstall"].iter().map(|s| s.to_string()).collect(),
        }))
    }

    async fn install(&self, r: Request<pb::InstallRequest>) -> Result<Response<pb::Operation>, Status> {
        let req = r.into_inner();
        let ctx = req.context.unwrap_or_default();
        let ns = namespace(&ctx);
        if ctx.dry_run {
            let mut op = pb::Operation { id: format!("op-{}", uuid::Uuid::new_v4()), state: State::Succeeded as i32, finished_at: now(), ..Default::default() };
            op.outputs.insert("将创建".into(), format!("Deployment/{0}、Service/{0}（命名空间 {1}，镜像 {2}）", req.instance_id, ns, IMAGE));
            return Ok(Response::new(op));
        }
        let fp = format!("install|{}|{}|{}", req.instance_id, req.engine_version, ns);
        let id = match self.admit(&ctx, fp).await {
            Ok(id) => id,
            Err(op) => return Ok(Response::new(op)),
        };
        self.st.lock().await.where_is.insert(req.instance_id.clone(), ns.clone());
        let me = self.clone();
        let (inst, op_id) = (req.instance_id.clone(), id.clone());
        tokio::spawn(async move {
            if let Some(op) = me.st.lock().await.ops.get_mut(&op_id) { op.state = State::Running as i32; }
            if let Err(e) = me.deploy(&ns, &inst).await {
                me.finish(&op_id, State::Failed, HashMap::new(), Some((Code::Internal, e.to_string()))).await;
                return;
            }
            for _ in 0..600 {
                if me.ready(&ns, &inst).await {
                    let out = HashMap::from([("endpoint".to_string(), format!("{inst}.{ns}.svc:6379"))]);
                    me.finish(&op_id, State::Succeeded, out, None).await;
                    return;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            me.finish(&op_id, State::Failed, HashMap::new(), Some((Code::DeadlineExceeded, "实例在 120 秒内未就绪".into()))).await;
        });
        let op = self.st.lock().await.ops[&id].clone();
        Ok(Response::new(op))
    }

    async fn health(&self, r: Request<pb::HealthRequest>) -> Result<Response<pb::HealthResponse>, Status> {
        let id = r.into_inner().instance.map(|i| i.instance_id).unwrap_or_default();
        let ns = self.st.lock().await.where_is.get(&id).cloned();
        let Some(ns) = ns else {
            return Ok(Response::new(pb::HealthResponse { status: HStatus::Unknown as i32, detail: "适配器不认识这个实例".into(), replicas: vec![] }));
        };
        let resp = if !self.ready(&ns, &id).await {
            pb::HealthResponse { status: HStatus::Unhealthy as i32, detail: "没有就绪的副本".into(), replicas: vec![] }
        } else {
            match self.ping(&ns, &id).await {
                Ok(s) if s == "+PONG" => pb::HealthResponse { status: HStatus::Healthy as i32, detail: "PING 返回 +PONG".into(), replicas: vec![] },
                Ok(s) => pb::HealthResponse { status: HStatus::Degraded as i32, detail: format!("PING 返回 {s}"), replicas: vec![] },
                Err(e) => pb::HealthResponse { status: HStatus::Degraded as i32, detail: format!("副本就绪但连接失败：{e}"), replicas: vec![] },
            }
        };
        Ok(Response::new(resp))
    }

    async fn get_operation(&self, r: Request<pb::GetOperationRequest>) -> Result<Response<pb::Operation>, Status> {
        let id = r.into_inner().operation_id;
        match self.st.lock().await.ops.get(&id) {
            Some(op) => Ok(Response::new(op.clone())),
            None => Err(Status::not_found("没有这个操作")),
        }
    }

    async fn uninstall(&self, r: Request<pb::UninstallRequest>) -> Result<Response<pb::Operation>, Status> {
        let req = r.into_inner();
        let ctx = req.context.unwrap_or_default();
        let inst = req.instance.map(|i| i.instance_id).unwrap_or_default();
        let ns = namespace(&ctx);
        let id = match self.admit(&ctx, format!("uninstall|{inst}|{}", req.keep_data)).await {
            Ok(id) => id,
            Err(op) => return Ok(Response::new(op)),
        };
        let dp = DeleteParams::default();
        let a = Api::<Deployment>::namespaced(self.client.clone(), &ns).delete(&inst, &dp).await;
        let b = Api::<Service>::namespaced(self.client.clone(), &ns).delete(&inst, &dp).await;
        match (a, b) {
            (Ok(_), Ok(_)) => self.finish(&id, State::Succeeded, HashMap::from([("数据卷".to_string(), "本实例未使用持久卷".to_string())]), None).await,
            (a, b) => self.finish(&id, State::Failed, HashMap::new(), Some((Code::Internal, format!("{:?} {:?}", a.err(), b.err())))).await,
        }
        let op = self.st.lock().await.ops[&id].clone();
        Ok(Response::new(op))
    }

    // 以下方法托管级不提供，按契约 L9 明确返回 UNSUPPORTED
    async fn configure(&self, _r: Request<pb::ConfigureRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(failed(Code::Unsupported, "托管级提供者不提供此方法")))
    }

    async fn start(&self, _r: Request<pb::InstanceRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(failed(Code::Unsupported, "托管级提供者不提供此方法")))
    }

    async fn stop(&self, _r: Request<pb::StopRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(failed(Code::Unsupported, "托管级提供者不提供此方法")))
    }

    async fn backup(&self, _r: Request<pb::BackupRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(failed(Code::Unsupported, "托管级提供者不提供此方法")))
    }

    async fn restore(&self, _r: Request<pb::RestoreRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(failed(Code::Unsupported, "托管级提供者不提供此方法")))
    }

    async fn verify_backup(&self, _r: Request<pb::VerifyBackupRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(failed(Code::Unsupported, "托管级提供者不提供此方法")))
    }

    async fn upgrade(&self, _r: Request<pb::UpgradeRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(failed(Code::Unsupported, "托管级提供者不提供此方法")))
    }

    async fn rollback(&self, _r: Request<pb::RollbackRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(failed(Code::Unsupported, "托管级提供者不提供此方法")))
    }

    async fn scale(&self, _r: Request<pb::ScaleRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(failed(Code::Unsupported, "托管级提供者不提供此方法")))
    }

    async fn execute_action(&self, _r: Request<pb::ExecuteActionRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(failed(Code::Unsupported, "托管级提供者不提供此方法")))
    }

    async fn cancel_operation(&self, _r: Request<pb::CancelOperationRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(failed(Code::Unsupported, "托管级提供者不提供此方法")))
    }

    async fn create_branch(&self, _r: Request<pb::CreateBranchRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(failed(Code::Unsupported, "托管级提供者不提供此方法")))
    }

    async fn delete_branch(&self, _r: Request<pb::DeleteBranchRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(failed(Code::Unsupported, "托管级提供者不提供此方法")))
    }

    async fn apply_tombstones(&self, _r: Request<pb::ApplyTombstonesRequest>) -> Result<Response<pb::Operation>, Status> {
        Ok(Response::new(failed(Code::Unsupported, "托管级提供者不提供此方法")))
    }


    async fn describe_schema(&self, _r: Request<pb::DescribeSchemaRequest>) -> Result<Response<pb::DescribeSchemaResponse>, Status> {
        Err(Status::unimplemented("托管级提供者不提供此方法"))
    }

    type SubscribeChangesStream = tokio_stream::Empty<Result<pb::ChangeEvent, Status>>;
    async fn subscribe_changes(&self, _r: Request<pb::SubscribeChangesRequest>) -> Result<Response<Self::SubscribeChangesStream>, Status> {
        Err(Status::unimplemented("托管级提供者不提供此方法"))
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let client = Client::try_default().await?;
    let addr = "127.0.0.1:50051".parse()?;
    eprintln!("Redis 适配器监听 {addr}");
    tonic::transport::Server::builder()
        .add_service(ProviderLifecycleServer::new(Adapter { client, st: Arc::default() }))
        .serve(addr)
        .await?;
    Ok(())
}
