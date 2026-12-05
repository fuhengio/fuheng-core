// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! Route：把对外入口解析成入口网关能直接用的样子，写在 status 里。
//!
//! 定域名（描述里的 host，或平台分配的子域名）、找到目标应用的服务和端口、备好证书。
//! 入口网关只读 Route 的 status 和证书 Secret，不再自己做解析。

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use fuheng_api::{
    App, KERNEL_MANAGER, Phase, Route, RouteStatus,
    keystore::credential_secret,
    labels,
    route::{Backend, TlsStatus, default_host, host_valid},
};
use k8s_openapi::api::{
    apps::v1::Deployment,
    core::v1::{ConfigMap, Secret, Service},
};
use kube::{
    Resource, ResourceExt,
    api::{Api, ObjectMeta, Patch, PatchParams},
    runtime::controller::Action,
};

use crate::{
    acme, ca,
    common::{Ctx, Error, owner_of, write_status},
    plan::{parse_rfc3339, rfc3339, unix_now},
};

/// 部署参数：平台分配子域名用的基础域名
pub const CONFIG: &str = "fuheng-config";
pub const DEFAULT_BASE_DOMAIN: &str = "fuheng.local";
const TLS_HOST: &str = "fuheng.dev/tls-host";
const TLS_NOT_AFTER: &str = "fuheng.dev/tls-not-after";
const TLS_ISSUER: &str = "fuheng.dev/tls-issuer";
const PLATFORM_CA: &str = "platform-ca";
const ACME: &str = "acme";

/// 当前版本做不到的写法
pub fn check_supported(r: &Route) -> Result<(), String> {
    let mut missing = Vec::new();
    if r.spec.kind != "http" {
        missing.push("四层入口（type 为 tcp、udp）");
    }
    if r.spec.canary.is_some() {
        missing.push("灰度（canary）");
    }
    if r.spec.http.as_ref().is_some_and(|h| h.auth.is_some()) {
        missing.push("单点登录（http.auth）");
    }
    if missing.is_empty() { Ok(()) } else { Err(format!("当前版本尚不支持：{}", missing.join("、"))) }
}

pub fn tls_secret_name(route: &str) -> String {
    format!("fuheng-tls-{route}")
}

async fn base_domain(ctx: &Ctx) -> Result<String, Error> {
    let cm = Api::<ConfigMap>::namespaced(ctx.client.clone(), ca::CA_NAMESPACE).get_opt(CONFIG).await?;
    Ok(cm
        .and_then(|c| c.data)
        .and_then(|d| d.get("baseDomain").cloned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_BASE_DOMAIN.into()))
}

fn tls_secret(route: &Route, data: BTreeMap<String, String>, annotations: BTreeMap<String, String>) -> Secret {
    Secret {
        metadata: ObjectMeta {
            name: Some(tls_secret_name(&route.name_any())),
            namespace: route.namespace(),
            labels: Some(BTreeMap::from([
                (labels::MANAGED_BY.into(), KERNEL_MANAGER.into()),
                ("fuheng.dev/route".into(), route.name_any()),
            ])),
            annotations: Some(annotations),
            owner_references: route.controller_owner_ref(&()).map(|o| vec![o]),
            ..Default::default()
        },
        type_: Some("kubernetes.io/tls".into()),
        string_data: Some(data),
        ..Default::default()
    }
}

/// 备好证书。Ok((状态, 提示)) 或 Err(还不能就绪的原因)。
/// 提示用于"公共证书暂时申请不到、先用平台证书"这类可用但需要人留意的情形
async fn ensure_tls(
    ctx: &Ctx,
    route: &Route,
    host: &str,
    tenant: &str,
) -> Result<Result<(Option<TlsStatus>, Option<String>), String>, Error> {
    let mode = route.spec.tls_mode().to_string();
    let ns = route.namespace().unwrap_or_default();
    let name = tls_secret_name(&route.name_any());
    let secrets: Api<Secret> = Api::namespaced(ctx.client.clone(), &ns);
    let apply = PatchParams::apply(KERNEL_MANAGER).force();
    match mode.as_str() {
        "none" => Ok(Ok((None, None))),
        "custom" => {
            let Some(c) = route.spec.http.as_ref().and_then(|h| h.tls.as_ref()).and_then(|t| t.certificate.clone()) else {
                return Ok(Err("tls.mode 为 custom 时必须引用证书".into()));
            };
            let (cns, cname) = credential_secret(tenant, &c.credential);
            let Some(src) = Api::<Secret>::namespaced(ctx.client.clone(), &cns).get_opt(&cname).await? else {
                return Ok(Err(format!("等待证书凭证 {} 录入", c.credential)));
            };
            let d = src.data.unwrap_or_default();
            let get = |k: &str| d.get(k).map(|b| String::from_utf8_lossy(&b.0).to_string());
            let (Some(crt), Some(key)) = (get("tls.crt"), get("tls.key")) else {
                return Ok(Err(format!("证书凭证 {} 必须含 tls.crt 和 tls.key", c.credential)));
            };
            let s = tls_secret(route, BTreeMap::from([("tls.crt".into(), crt), ("tls.key".into(), key)]), BTreeMap::new());
            secrets.patch(&name, &apply, &Patch::Apply(&s)).await?;
            Ok(Ok((Some(TlsStatus { mode, secret: Some(name), issuer: Some("custom".into()), not_after: None }), None)))
        }
        _ => {
            let now = unix_now();
            // 公网域名且部署了 ACME 时向公共证书机构申请；否则由平台证书机构签发
            let acme_cfg = if acme::eligible(host) { acme::config(&ctx.client).await? } else { None };
            let want = if acme_cfg.is_some() { ACME } else { PLATFORM_CA };
            let status = |issuer: &str, not_after: Option<i64>| TlsStatus {
                mode: mode.clone(),
                secret: Some(name.clone()),
                issuer: Some(issuer.to_string()),
                not_after: not_after.map(rfc3339),
            };
            // 已有的、域名一致且还没过期的证书
            let mut current: Option<(String, i64)> = None;
            if let Some(cur) = secrets.get_opt(&name).await? {
                let a = cur.annotations();
                let not_after = a.get(TLS_NOT_AFTER).and_then(|t| parse_rfc3339(t));
                if a.get(TLS_HOST).map(String::as_str) == Some(host)
                    && let Some(t) = not_after.filter(|t| *t > now)
                {
                    current = Some((a.get(TLS_ISSUER).cloned().unwrap_or_else(|| PLATFORM_CA.into()), t));
                }
            }
            // 来源对、离到期还远：不用动
            if let Some((issuer, t)) = &current
                && issuer == want
                && t - now > ca::RENEW_BEFORE_DAYS * 86400
            {
                return Ok(Ok((Some(status(issuer, Some(*t))), None)));
            }
            let mut note = None;
            if let Some(cfg) = &acme_cfg {
                match acme::backing_off(host, now) {
                    Some(m) => note = Some(m),
                    None => match acme::issue_tracked(&ctx.client, cfg, host, now).await {
                        Ok((chain, key, not_after)) => {
                            let s = tls_secret(
                                route,
                                BTreeMap::from([("tls.crt".into(), chain), ("tls.key".into(), key)]),
                                BTreeMap::from([
                                    (TLS_HOST.into(), host.to_string()),
                                    (TLS_NOT_AFTER.into(), rfc3339(not_after)),
                                    (TLS_ISSUER.into(), ACME.into()),
                                ]),
                            );
                            secrets.patch(&name, &apply, &Patch::Apply(&s)).await?;
                            return Ok(Ok((Some(status(ACME, Some(not_after))), None)));
                        }
                        Err(m) => note = Some(m),
                    },
                }
                // 公共证书暂时拿不到：已有还没过期的证书（包括快到期的公共证书）就继续用，没有就先签一张平台证书，入口不至于不可用
                if let Some((issuer, t)) = &current {
                    let note = note.map(|m| {
                        if issuer == ACME {
                            format!("{m}；继续使用现有证书")
                        } else {
                            format!("{m}；暂用平台证书，浏览器会提示不受信任")
                        }
                    });
                    return Ok(Ok((Some(status(issuer, Some(*t))), note)));
                }
                note = note.map(|m| format!("{m}；暂用平台证书，浏览器会提示不受信任"));
            }
            let (ca_cert, ca_key) = match ca::ensure(&ctx.client, now).await? {
                Ok(v) => v,
                Err(e) => return Ok(Err(e.to_string())),
            };
            let (chain, key, not_after) = match ca::issue(&ca_cert, &ca_key, host, now) {
                Ok(v) => v,
                Err(e) => return Ok(Err(e.to_string())),
            };
            let s = tls_secret(
                route,
                BTreeMap::from([("tls.crt".into(), chain), ("tls.key".into(), key)]),
                BTreeMap::from([
                    (TLS_HOST.into(), host.to_string()),
                    (TLS_NOT_AFTER.into(), rfc3339(not_after)),
                    (TLS_ISSUER.into(), PLATFORM_CA.into()),
                ]),
            );
            secrets.patch(&name, &apply, &Patch::Apply(&s)).await?;
            Ok(Ok((Some(status(PLATFORM_CA, Some(not_after))), note)))
        }
    }
}

pub async fn reconcile(route: Arc<Route>, ctx: Arc<Ctx>) -> Result<Action, Error> {
    let ns = route.namespace().unwrap_or_default();
    let base = RouteStatus { observed_generation: route.metadata.generation, ..Default::default() };
    let write = |st: RouteStatus| {
        let route = route.clone();
        let ctx = ctx.clone();
        async move { write_status(&ctx.client, route.as_ref(), route.status.as_ref(), &st).await }
    };
    if let Err(m) = check_supported(&route) {
        write(RouteStatus { phase: Phase::Unsupported, message: Some(m), ..base }).await?;
        return Ok(Action::await_change());
    }
    let Some(owner) = owner_of(route.as_ref()) else {
        write(RouteStatus { phase: Phase::Failed, message: Some("缺少租户标签".into()), ..base }).await?;
        return Ok(Action::await_change());
    };
    let host = match route.spec.http.as_ref().and_then(|h| h.host.clone()) {
        Some(h) => h.to_ascii_lowercase(),
        None => default_host(
            &route.name_any(),
            owner.project.as_deref().unwrap_or_default(),
            owner.env.as_deref().unwrap_or_default(),
            &owner.tenant,
            &base_domain(&ctx).await?,
        ),
    };
    if !host_valid(&host) {
        let msg = format!("域名 {host} 不合法（每段最长 63 个字符，只能含字母、数字和连字符）；名称较长时请在 http.host 里指定域名");
        write(RouteStatus { phase: Phase::Failed, message: Some(msg), host: Some(host), ..base }).await?;
        return Ok(Action::await_change());
    }
    let base = RouteStatus { host: Some(host.clone()), ..base };

    // 目标应用与端口
    let target = &route.spec.target;
    let Some(app) = Api::<App>::namespaced(ctx.client.clone(), &ns).get_opt(&target.app).await? else {
        write(RouteStatus { phase: Phase::Progressing, message: Some(format!("等待 App {} 创建", target.app)), ..base }).await?;
        return Ok(Action::requeue(Duration::from_secs(5)));
    };
    let Some(port) = app.spec.ports.iter().find(|p| p.name == target.port) else {
        let names: Vec<&str> = app.spec.ports.iter().map(|p| p.name.as_str()).collect();
        let msg = format!(
            "App {} 没有名为 {} 的端口（已声明：{}）",
            target.app,
            target.port,
            if names.is_empty() { "无".into() } else { names.join("、") }
        );
        write(RouteStatus { phase: Phase::Failed, message: Some(msg), ..base }).await?;
        return Ok(Action::requeue(Duration::from_secs(30)));
    };
    let service = format!("{}.{ns}.svc", target.app);
    // 端口号改了（含回滚改回去）：Service 还没开出新端口、或刚开出来转发规则可能还没生效时，入口先留在旧端口，
    // 否则这段时间打到入口的请求会落到不存在的端口上卡住。旧端口在入口切走之前由 App 那边保留
    let prev = route.status.as_ref().and_then(|s| s.backend.as_ref()).filter(|b| b.service == service).map(|b| b.port);
    let mut port_no = port.port as i64;
    let mut held = false;
    if let Some(prev) = prev.filter(|p| *p != port_no)
        && let Some(svc) = Api::<Service>::namespaced(ctx.client.clone(), &ns).get_opt(&target.app).await?
        && hold_old_port(&svc, prev, port_no, k8s_openapi::jiff::Timestamp::now().as_second())
    {
        port_no = prev;
        held = true;
    }
    let backend = Backend { service, port: port_no };
    let base = RouteStatus { backend: Some(backend), ..base };

    let (tls, tls_note) = match ensure_tls(&ctx, &route, &host, &owner.tenant).await? {
        Ok(t) => t,
        Err(wait) => {
            write(RouteStatus { phase: Phase::Progressing, message: Some(wait), ..base }).await?;
            return Ok(Action::requeue(Duration::from_secs(10)));
        }
    };
    let scheme = if tls.is_some() { "https" } else { "http" };
    let path = route.spec.http.as_ref().and_then(|h| h.paths.first().cloned()).unwrap_or_else(|| "/".into());
    // 应用在滚动更新或新版本起不来时（App 为 Progressing、Failed），旧版本的 Pod 仍在接流量：
    // 只要 Deployment 还有就绪副本，入口就保持可用，不能让入口跟着应用的状态一起下线
    let app_ready = app.status.as_ref().is_some_and(|s| s.phase == Phase::Running) || serving(&ctx, &ns, &target.app).await?;
    let st = RouteStatus {
        phase: if app_ready { Phase::Running } else { Phase::Progressing },
        message: if app_ready { tls_note.clone() } else { Some(format!("入口已配置，等待 App {} 就绪", target.app)) },
        url: Some(format!("{scheme}://{host}{path}")),
        tls,
        ..base
    };
    let running = st.phase == Phase::Running;
    write(st).await?;
    if held {
        return Ok(Action::requeue(Duration::from_secs(1)));
    }
    // 证书续期与应用状态都要定期回看
    // 公共证书暂时没申请到时，过了退避期再试
    Ok(Action::requeue(Duration::from_secs(if !running {
        5
    } else if tls_note.is_some() {
        300
    } else {
        3600
    })))
}

/// 描述里指定的域名能不能用：不能落在平台分给其他租户的子域名下，也不能和别的入口重复
pub async fn host_conflict(ctx: &Ctx, tenant: &str, ns: &str, name: &str, host: &str) -> Result<Option<String>, Error> {
    let host = host.to_ascii_lowercase();
    let base = base_domain(ctx).await?;
    if host == base || (host.ends_with(&format!(".{base}")) && !host.ends_with(&format!(".{tenant}.{base}"))) {
        return Ok(Some(format!("域名 {host} 在平台子域名 {base} 下，但不属于本租户（本租户可用 *.{tenant}.{base}）")));
    }
    for r in Api::<Route>::all(ctx.client.clone()).list(&Default::default()).await?.items {
        let same = r.namespace().as_deref() == Some(ns) && r.name_any() == name;
        let used = r.status.as_ref().and_then(|s| s.host.clone()).or_else(|| r.spec.http.as_ref().and_then(|h| h.host.clone()));
        if !same && used.is_some_and(|u| u.eq_ignore_ascii_case(&host)) {
            return Ok(Some(format!("域名 {host} 已被另一个入口使用")));
        }
    }
    Ok(None)
}

/// Service 刚开出的端口给转发规则留出生效的时间（秒）
const PORT_SETTLE_SECONDS: i64 = 2;

/// 入口是否还要留在旧端口：Service 仍有旧端口，而新端口还没有，或 Service 刚改过（不到 PORT_SETTLE_SECONDS 秒）
fn hold_old_port(svc: &Service, old: i64, new: i64, now: i64) -> bool {
    let ports = svc.spec.as_ref().and_then(|s| s.ports.as_ref());
    let has = |p: i64| ports.is_some_and(|ps| ps.iter().any(|x| x.port as i64 == p));
    if !has(old) {
        return false;
    }
    if !has(new) {
        return true;
    }
    let changed = svc.metadata.managed_fields.iter().flatten().filter_map(|m| m.time.as_ref()).map(|t| t.0.as_second()).max();
    changed.is_some_and(|t| now - t < PORT_SETTLE_SECONDS)
}

/// 应用的 Deployment 是否还有就绪副本
async fn serving(ctx: &Ctx, ns: &str, app: &str) -> Result<bool, Error> {
    let d = Api::<Deployment>::namespaced(ctx.client.clone(), ns).get_opt(app).await?;
    Ok(d.and_then(|d| d.status).and_then(|s| s.ready_replicas).unwrap_or(0) > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(y: &str) -> Route {
        Route::new("web", serde_yaml::from_str(y).unwrap())
    }

    #[test]
    fn port_switch_waits_for_service() {
        let svc = |ports: &[i64], at: &str| -> Service {
            serde_json::from_value(serde_json::json!({
                "metadata": { "name": "web", "managedFields": [{ "manager": "x", "operation": "Apply", "time": at }] },
                "spec": { "ports": ports.iter().map(|p| serde_json::json!({ "port": p })).collect::<Vec<_>>() }
            }))
            .unwrap()
        };
        let t = k8s_openapi::jiff::Timestamp::from_second(1_000_000).unwrap();
        let at = t.to_string();
        let now = t.as_second();
        // 新端口还没开出来：留在旧端口
        assert!(hold_old_port(&svc(&[8081], &at), 8081, 80, now + 60));
        // 新旧都在、刚改过：再等一会
        assert!(hold_old_port(&svc(&[80, 8081], &at), 8081, 80, now + 1));
        // 新旧都在、已过等待时间：切过去
        assert!(!hold_old_port(&svc(&[80, 8081], &at), 8081, 80, now + 2));
        // 旧端口已经没了：留着也没用，直接切
        assert!(!hold_old_port(&svc(&[80], &at), 8081, 80, now));
    }

    #[test]
    fn unsupported_listed() {
        let r = route("type: tcp\ntarget: { app: db, port: pg }\nport: 5432\n");
        assert!(check_supported(&r).unwrap_err().contains("四层"));
        let r =
            route("type: http\ntarget: { app: web, port: http }\nhttp: { auth: { required: true } }\ncanary: { app: web2, weight: 10 }\n");
        let m = check_supported(&r).unwrap_err();
        assert!(m.contains("canary") && m.contains("auth"), "{m}");
        assert!(check_supported(&route("type: http\ntarget: { app: web, port: http }\n")).is_ok());
    }
}
