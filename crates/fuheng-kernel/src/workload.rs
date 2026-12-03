// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 由 App 描述算出期望的 Deployment 和 Service。纯函数，不访问集群。

use std::collections::BTreeMap;

use fuheng_api::{
    App,
    app::{PortProtocol, SourceType},
    labels,
    units::duration_secs,
};
use k8s_openapi::{
    api::{
        apps::v1::{Deployment, DeploymentSpec},
        core::v1::{
            Capabilities, Container, ContainerPort, EnvVar, HTTPGetAction, Lifecycle, LifecycleHandler, PodSpec, SleepAction, PodTemplateSpec, Probe, ResourceRequirements,
            SeccompProfile, SecurityContext, Service, ServicePort, ServiceSpec, TCPSocketAction,
        },
    },
    apimachinery::pkg::{
        api::resource::Quantity,
        apis::meta::v1::{LabelSelector, ObjectMeta, OwnerReference},
        util::intstr::IntOrString,
    },
};
use kube::{Resource, ResourceExt};

use crate::deps::Injection;

/// 描述合法但当前内核还做不到的情况。会写进 status.message，原样给用户看
#[derive(Debug, PartialEq)]
pub struct Unsupported(pub String);

pub struct Desired {
    pub deployment: Deployment,
    pub service: Option<Service>,
    pub replicas: i32,
    pub endpoints: Vec<String>,
}

const STARTUP_PERIOD: i32 = 5;
/// 注入值的摘要，值变化时 Pod 模板随之变化，触发滚动更新
pub const ENV_HASH: &str = "fuheng.dev/env-hash";
const DEFAULT_PROGRESS_DEADLINE: i32 = 600;

/// 支持的子集：镜像来源、端口、健康检查、副本数、资源、环境变量、凭证引用、对 Data 和 App 的依赖、优雅退出
pub fn check_supported(app: &App) -> Result<(), Unsupported> {
    let s = &app.spec;
    let mut missing = Vec::new();
    match s.source.kind {
        SourceType::Image => {}
        SourceType::Repo => missing.push("从代码仓库构建（source.type=repo）"),
        SourceType::Artifact => missing.push("从制品运行（source.type=artifact）"),
    }
    if s.source.pull_secret.is_some() {
        missing.push("私有镜像凭证（source.pullSecret）");
    }
    if !s.init.is_empty() {
        missing.push("初始化任务（init）");
    }
    if !s.egress.is_empty() {
        missing.push("出站访问控制（egress）");
    }
    if s.scale_to_zero {
        missing.push("缩容到零（scaleToZero）");
    }
    if missing.is_empty() { Ok(()) } else { Err(Unsupported(format!("当前内核版本尚不支持：{}", missing.join("、")))) }
}

/// 期望副本数。迭代 1 不做自动扩缩，取区间下限，下限为 0 时取 1
pub fn desired_replicas(app: &App) -> i32 {
    app.spec.replicas.map(|r| r.min.max(1)).unwrap_or(1)
}

pub fn selector(app: &App) -> BTreeMap<String, String> {
    BTreeMap::from([(labels::APP.to_string(), app.name_any())])
}

fn workload_labels(app: &App) -> BTreeMap<String, String> {
    let mut l = selector(app);
    l.insert(labels::NAME.into(), app.name_any());
    l.insert(labels::MANAGED_BY.into(), fuheng_api::KERNEL_MANAGER.into());
    for k in [labels::TENANT, labels::PROJECT, labels::ENV] {
        if let Some(v) = app.labels().get(k) {
            l.insert(k.into(), v.clone());
        }
    }
    l
}

fn owner(app: &App) -> OwnerReference {
    app.controller_owner_ref(&()).expect("从集群读到的 App 必有 uid")
}

fn probe_handler(app: &App) -> Option<Probe> {
    let s = &app.spec;
    let health = s.health.clone().unwrap_or_default();
    let port_name = health.port.clone().or_else(|| s.ports.first().map(|p| p.name.clone()))?;
    let port = IntOrString::String(port_name);
    let probe = match (&health.path, health.tcp) {
        (Some(path), false) => {
            Probe { http_get: Some(HTTPGetAction { path: Some(path.clone()), port, ..Default::default() }), ..Default::default() }
        }
        _ => Probe { tcp_socket: Some(TCPSocketAction { port, ..Default::default() }), ..Default::default() },
    };
    Some(probe)
}

fn resources(app: &App) -> Option<ResourceRequirements> {
    let r = app.spec.resources.as_ref()?;
    let mut requests = BTreeMap::new();
    let mut limits = BTreeMap::new();
    if let Some(cpu) = &r.cpu {
        requests.insert("cpu".to_string(), Quantity(cpu.clone()));
        // 单个容器最多用 1 核（请求超过 1 核时以请求为准），一个容器压不满整台小机器（H5）；
        // 上限放宽到 1 核，正常负载碰不到，避免限流带来的延迟抖动
        let m = crate::quota::millicores(cpu).unwrap_or(0).max(crate::quota::DEFAULT_CPU_LIMIT_M);
        limits.insert("cpu".to_string(), Quantity(format!("{m}m")));
    }
    if let Some(mem) = &r.memory {
        requests.insert("memory".to_string(), Quantity(mem.clone()));
        limits.insert("memory".to_string(), Quantity(mem.clone()));
    }
    Some(ResourceRequirements {
        requests: (!requests.is_empty()).then_some(requests),
        limits: (!limits.is_empty()).then_some(limits),
        ..Default::default()
    })
}

/// 有端口的应用退出前先等几秒：Pod 删除后，Service 摘掉它要经过 endpoints 和 kube-proxy 两跳，
/// 期间新连接和网关复用的旧连接仍会打到它。先等再发 SIGTERM，滚动更新和回滚时入口不报 502。
/// gracefulShutdown 是应用自己收尾要的时间，这段等待由平台另加，不占用它
const PRE_STOP_SECS: i64 = 3;

fn pre_stop(ports: &[fuheng_api::app::Port]) -> Option<Lifecycle> {
    if ports.is_empty() {
        return None;
    }
    Some(Lifecycle {
        pre_stop: Some(LifecycleHandler { sleep: Some(SleepAction { seconds: PRE_STOP_SECS }), ..Default::default() }),
        ..Default::default()
    })
}

pub fn build(app: &App, inj: &Injection) -> Result<Desired, Unsupported> {
    check_supported(app)?;
    let s = &app.spec;
    let name = app.name_any();
    let ns = app.namespace().unwrap_or_default();
    let lbl = workload_labels(app);
    let replicas = desired_replicas(app);
    let image = s.source.image.clone().ok_or_else(|| Unsupported("镜像来源缺少 image".into()))?;

    let startup_secs = match s.health.as_ref().and_then(|h| h.startup_timeout.as_deref()) {
        Some(t) => Some(duration_secs(t).map_err(|e| Unsupported(e.to_string()))?),
        None => None,
    };
    let grace = match &s.graceful_shutdown {
        Some(t) => Some(duration_secs(t).map_err(|e| Unsupported(e.to_string()))?),
        None => None,
    };

    // 注入的变量在前，应用自己的 env 可以用 $(变量名) 引用它们
    let mut env: Vec<EnvVar> = inj.env.clone();
    env.extend(
        s.env
            .iter()
            .filter_map(|e| e.value.as_ref().map(|v| EnvVar { name: e.name.clone(), value: Some(v.clone()), ..Default::default() })),
    );
    if let Some(first) = s.ports.first()
        && !s.env.iter().any(|e| e.name == "PORT")
    {
        env.push(EnvVar { name: "PORT".into(), value: Some(first.port.to_string()), ..Default::default() });
    }

    let ports: Vec<ContainerPort> = s
        .ports
        .iter()
        .map(|p| ContainerPort {
            name: Some(p.name.clone()),
            container_port: p.port,
            protocol: Some(if p.protocol == PortProtocol::Udp { "UDP" } else { "TCP" }.into()),
            ..Default::default()
        })
        .collect();

    let base_probe = probe_handler(app);
    let readiness = base_probe.clone().map(|p| Probe { period_seconds: Some(5), failure_threshold: Some(3), ..p });
    let liveness = base_probe.clone().map(|p| Probe { period_seconds: Some(10), failure_threshold: Some(3), ..p });
    let startup = match (&base_probe, startup_secs) {
        (Some(p), Some(secs)) => Some(Probe {
            period_seconds: Some(STARTUP_PERIOD),
            failure_threshold: Some(((secs as i32) + STARTUP_PERIOD - 1) / STARTUP_PERIOD),
            ..p.clone()
        }),
        _ => None,
    };
    let progress_deadline = startup_secs.map(|s| (s as i32 * 2).max(DEFAULT_PROGRESS_DEADLINE)).unwrap_or(DEFAULT_PROGRESS_DEADLINE);

    let container = Container {
        name: "app".into(),
        image: Some(image),
        command: (!s.source.command.is_empty()).then(|| s.source.command.clone()),
        ports: (!ports.is_empty()).then_some(ports),
        env: (!env.is_empty()).then_some(env),
        resources: resources(app),
        readiness_probe: readiness,
        liveness_probe: liveness,
        startup_probe: startup,
        lifecycle: pre_stop(&s.ports),
        security_context: Some(SecurityContext {
            allow_privilege_escalation: Some(false),
            capabilities: Some(Capabilities { drop: Some(vec!["NET_RAW".into()]), ..Default::default() }),
            seccomp_profile: Some(SeccompProfile { type_: "RuntimeDefault".into(), ..Default::default() }),
            ..Default::default()
        }),
        ..Default::default()
    };

    let meta = |kind_labels: BTreeMap<String, String>| ObjectMeta {
        name: Some(name.clone()),
        namespace: Some(ns.clone()),
        labels: Some(kind_labels),
        owner_references: Some(vec![owner(app)]),
        ..Default::default()
    };

    let deployment = Deployment {
        metadata: meta(lbl.clone()),
        spec: DeploymentSpec {
            replicas: Some(replicas),
            progress_deadline_seconds: Some(progress_deadline),
            selector: LabelSelector { match_labels: Some(selector(app)), ..Default::default() },
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    labels: Some(lbl.clone()),
                    annotations: (!inj.hash.is_empty()).then(|| BTreeMap::from([(ENV_HASH.to_string(), inj.hash.clone())])),
                    ..Default::default()
                }),
                spec: Some(PodSpec {
                    containers: vec![container],
                    automount_service_account_token: Some(false),
                    enable_service_links: Some(false),
                    termination_grace_period_seconds: grace.map(|g| if s.ports.is_empty() { g } else { g + PRE_STOP_SECS }),
                    ..Default::default()
                }),
            },
            ..Default::default()
        },
        ..Default::default()
    };

    let (service, endpoints) = if s.ports.is_empty() {
        (None, Vec::new())
    } else {
        let svc = Service {
            metadata: meta(lbl),
            spec: Some(ServiceSpec {
                selector: Some(selector(app)),
                ports: Some(
                    s.ports
                        .iter()
                        .map(|p| ServicePort {
                            name: Some(p.name.clone()),
                            port: p.port,
                            target_port: Some(IntOrString::String(p.name.clone())),
                            protocol: Some(if p.protocol == PortProtocol::Udp { "UDP" } else { "TCP" }.into()),
                            app_protocol: (p.protocol == PortProtocol::Http).then(|| "http".into()),
                            ..Default::default()
                        })
                        .collect(),
                ),
                ..Default::default()
            }),
            ..Default::default()
        };
        let eps = s.ports.iter().map(|p| format!("{name}.{ns}.svc:{}", p.port)).collect();
        (Some(svc), eps)
    };

    Ok(Desired { deployment, service, replicas, endpoints })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(spec_yaml: &str) -> App {
        let spec = serde_yaml::from_str(spec_yaml).unwrap();
        let mut a = App::new("web", spec);
        a.metadata.namespace = Some("f-acme-demo-prod".into());
        a.metadata.uid = Some("uid-1".into());
        a.metadata.labels = Some(BTreeMap::from([(labels::TENANT.into(), "acme".into())]));
        a
    }

    #[test]
    fn image_app_builds_workload() {
        let a = app(r#"
source: { type: image, image: "nginx:1.27-alpine" }
ports: [ { name: http, port: 80 } ]
health: { path: /, startupTimeout: 60s }
replicas: { min: 2, max: 3 }
resources: { cpu: 100m, memory: 64Mi }
env: [ { name: GREETING, value: hello } ]
gracefulShutdown: 20s
"#);
        let d = build(&a, &Injection::default()).unwrap();
        assert_eq!(d.replicas, 2);
        let spec = &d.deployment.spec;
        assert_eq!(spec.selector.match_labels.as_ref().unwrap().len(), 1, "选择器只能用不可变的归属标签");
        let pod = spec.template.spec.as_ref().unwrap();
        assert_eq!(pod.termination_grace_period_seconds, Some(20 + PRE_STOP_SECS), "收尾时间另加摘流等待");
        let pre = pod.containers[0].lifecycle.as_ref().and_then(|l| l.pre_stop.as_ref()).and_then(|h| h.sleep.as_ref());
        assert_eq!(pre.map(|s| s.seconds), Some(PRE_STOP_SECS), "有端口的应用退出前先等摘流");
        assert_eq!(pod.automount_service_account_token, Some(false));
        let c = &pod.containers[0];
        let env = c.env.as_ref().unwrap();
        assert!(env.iter().any(|e| e.name == "PORT" && e.value.as_deref() == Some("80")));
        assert_eq!(c.startup_probe.as_ref().unwrap().failure_threshold, Some(12));
        assert_eq!(c.readiness_probe.as_ref().unwrap().http_get.as_ref().unwrap().path.as_deref(), Some("/"));
        let res = c.resources.as_ref().unwrap();
        assert_eq!(res.limits.as_ref().unwrap()["cpu"].0, "1000m", "CPU 上限至少 1 核");
        assert_eq!(res.limits.as_ref().unwrap()["memory"].0, "64Mi");
        let tl = pod_labels(&d);
        assert_eq!(tl.get(labels::TENANT).map(String::as_str), Some("acme"));
        assert_eq!(d.endpoints, vec!["web.f-acme-demo-prod.svc:80"]);
        assert_eq!(d.service.unwrap().spec.unwrap().ports.unwrap()[0].app_protocol.as_deref(), Some("http"));
    }

    fn pod_labels(d: &Desired) -> BTreeMap<String, String> {
        d.deployment.spec.template.metadata.as_ref().unwrap().labels.clone().unwrap()
    }

    #[test]
    fn no_ports_no_service_no_probe() {
        let d = build_plain(&app("source: { type: image, image: busybox }\n")).unwrap();
        assert!(d.service.is_none());
        assert!(d.deployment.spec.template.spec.unwrap().containers[0].readiness_probe.is_none());
    }

    #[test]
    fn tcp_health_uses_socket() {
        let d = build_plain(&app(
            "source: { type: image, image: redis }\nports: [ { name: redis, port: 6379, protocol: tcp } ]\nhealth: { tcp: true }\n",
        ))
        .unwrap();
        let c = &d.deployment.spec.template.spec.unwrap().containers[0];
        assert!(c.readiness_probe.as_ref().unwrap().tcp_socket.is_some());
        assert!(c.startup_probe.is_none());
    }

    #[test]
    fn unsupported_features_are_reported_together() {
        let a = app(r#"
source: { type: repo, repo: "git://x/y.git" }
scaleToZero: true
init: [ { name: migrate, command: [x] } ]
"#);
        let Unsupported(msg) = build(&a, &Injection::default()).err().unwrap();
        assert!(msg.contains("source.type=repo") && msg.contains("scaleToZero") && msg.contains("init"), "{msg}");
    }

    fn build_plain(a: &App) -> Result<Desired, Unsupported> {
        build(a, &Injection::default())
    }

    #[test]
    fn injected_env_comes_first_and_hash_rolls_pods() {
        let a = app("source: { type: image, image: x }
env: [ { name: JDBC, value: \"jdbc:postgresql://$(FUHENG_DB_HOST)\" } ]
");
        let inj = Injection {
            env: vec![EnvVar { name: "FUHENG_DB_HOST".into(), value: Some("h".into()), ..Default::default() }],
            values: Default::default(),
            hash: "abc".into(),
        };
        let d = build(&a, &inj).unwrap();
        let tpl = d.deployment.spec.template;
        let env = tpl.spec.unwrap().containers[0].env.clone().unwrap();
        assert_eq!(env[0].name, "FUHENG_DB_HOST");
        assert_eq!(env[1].name, "JDBC");
        assert_eq!(tpl.metadata.unwrap().annotations.unwrap()[ENV_HASH], "abc");
    }

    #[test]
    fn replicas_floor_is_one() {
        assert_eq!(desired_replicas(&app("source: { type: image, image: x }\nreplicas: { min: 0, max: 2 }\n")), 1);
        assert_eq!(desired_replicas(&app("source: { type: image, image: x }\n")), 1);
    }
}
