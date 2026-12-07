// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 应急写入的审计与告警（契约 KN-16，M1 评审 G-04）。
//!
//! 符衡对象只能经计划变更，集群管理员（system:masters）保留直接写入的应急通道（deploy/admission.yaml）。
//! 准入策略 fuheng-emergency-write 在这类写入上打注解 fuheng.dev/emergency-write（值为"写入者 操作"），
//! 内核看到后记一条审计、在对象上发告警事件、写告警日志，再去掉注解。内核自己的写入不会被打注解。
//! 直接删除对象不经过这个注解（删除请求不能改写对象），这一缺口登记在已知限制里。

use std::collections::HashSet;

use fuheng_api::{
    audit::{self, EMERGENCY_ANNOTATION},
    kinds::KINDS,
    labels,
};
use futures::StreamExt;
use kube::{
    Client, Resource, ResourceExt,
    api::{Api, DynamicObject, Patch, PatchParams},
    runtime::{
        WatchStreamExt,
        events::{Event, EventType, Recorder, Reporter},
        watcher,
    },
};
use serde_json::json;
use tracing::warn;

/// 由注解值组成审计记录。注解值为"写入者 操作"
pub fn record_of(kind: &str, obj: &DynamicObject, value: &str) -> audit::Record {
    let (user, op) = value.split_once(' ').unwrap_or((value, ""));
    let l = obj.labels();
    let tenant = l.get(labels::TENANT).cloned();
    let scope = audit::Scope {
        scope: tenant.is_none().then(|| "platform".into()),
        tenant,
        project: l.get(labels::PROJECT).cloned(),
        env: l.get(labels::ENV).cloned(),
    };
    let actor = audit::Actor { kind: "human".into(), id: user.into(), on_behalf_of: None };
    let mut r = audit::Record::new(scope, actor, "emergency.write", "succeeded");
    r.object = Some(audit::ObjectRef { kind: kind.into(), name: obj.name_any(), project: l.get(labels::PROJECT).cloned() });
    r.reason = Some(format!("集群管理员绕过计划直接写入（应急通道，{op}），所在命名空间 {}", obj.namespace().unwrap_or_default()));
    r
}

/// 在后台监视八种对象，直到进程退出
pub fn watch(client: Client) {
    for k in KINDS {
        let client = client.clone();
        tokio::spawn(async move {
            let ar = crate::plan::ar(k);
            let api = Api::<DynamicObject>::all_with(client.clone(), &ar);
            let recorder = Recorder::new(client.clone(), Reporter { controller: "fuheng-kernel".into(), instance: None });
            // 同一次写入只记一次：在去掉注解之前又收到同一个对象时不重复记；去掉之后清除，下一次应急写入照常记
            let mut seen: HashSet<String> = HashSet::new();
            let mut stream = watcher(api, watcher::Config::default()).applied_objects().boxed();
            while let Some(next) = stream.next().await {
                let Ok(obj) = next else { continue };
                let Some(value) = obj.annotations().get(EMERGENCY_ANNOTATION).cloned() else { continue };
                let key = format!("{}/{}/{}/{value}", k.kind, obj.namespace().unwrap_or_default(), obj.name_any());
                if seen.insert(key.clone()) {
                    let r = record_of(k.kind, &obj, &value);
                    warn!(object = %format!("{} {}/{}", k.kind, obj.namespace().unwrap_or_default(), obj.name_any()), by = %r.actor.id, "应急写入：集群管理员绕过计划直接写入");
                    let ev = Event {
                        type_: EventType::Warning,
                        reason: "EmergencyWrite".into(),
                        note: Some(format!("{} 绕过计划直接写入了这个对象（应急通道），已记入审计", r.actor.id)),
                        action: "Audit".into(),
                        secondary: None,
                    };
                    if let Err(e) = recorder.publish(&ev, &obj.object_ref(&ar)).await {
                        warn!(error = %e, "写应急写入告警事件失败");
                    }
                    crate::audit::record(r).await;
                }
                let ns_api = match obj.namespace() {
                    Some(ns) => Api::<DynamicObject>::namespaced_with(client.clone(), &ns, &ar),
                    None => Api::<DynamicObject>::all_with(client.clone(), &ar),
                };
                let patch = json!({ "metadata": { "annotations": { EMERGENCY_ANNOTATION: null } } });
                match ns_api.patch(&obj.name_any(), &PatchParams::default(), &Patch::Merge(patch)).await {
                    Ok(_) => {
                        seen.remove(&key);
                    }
                    Err(e) => warn!(error = %e, "去掉应急写入注解失败"),
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emergency_record_names_writer_and_object() {
        let obj: DynamicObject = serde_json::from_value(json!({
            "apiVersion": "fuheng.dev/v0", "kind": "Data",
            "metadata": { "name": "db", "namespace": "f-acme-shop-dev",
                "labels": { labels::TENANT: "acme", labels::PROJECT: "shop", labels::ENV: "dev" } }
        }))
        .unwrap();
        let r = record_of("Data", &obj, "kubernetes-admin UPDATE");
        assert_eq!((r.actor.kind.as_str(), r.actor.id.as_str()), ("human", "kubernetes-admin"));
        assert_eq!(r.action.name, "emergency.write");
        assert_eq!(r.scope.tenant.as_deref(), Some("acme"));
        assert_eq!(r.object.as_ref().map(|o| o.name.as_str()), Some("db"));
        assert!(r.reason.unwrap().contains("UPDATE"));
    }
}
