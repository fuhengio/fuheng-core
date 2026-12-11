// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 由 Deployment 和 Pod 的实际状态推出 App 的阶段。纯函数，不访问集群。

use fuheng_api::Phase;
use k8s_openapi::api::{apps::v1::Deployment, core::v1::Pod};
use kube::ResourceExt;

/// 这些等待原因说明不会自行恢复，直接判为失败，并把原因告诉用户
const FATAL_WAITING: &[(&str, &str)] = &[
    ("ErrImagePull", "镜像拉取失败"),
    ("ImagePullBackOff", "镜像拉取失败"),
    ("InvalidImageName", "镜像名称无效"),
    ("CreateContainerConfigError", "容器配置错误"),
    ("CreateContainerError", "容器创建失败"),
    ("CrashLoopBackOff", "容器反复崩溃"),
];

pub struct Observed {
    pub phase: Phase,
    pub message: Option<String>,
    pub ready: i32,
}

/// 当前这一版的 Pod 模板标识（Pod 上的 `pod-template-hash` 标签）
pub const TEMPLATE_HASH: &str = "pod-template-hash";

/// `current`：Deployment 当前这一版对应的 ReplicaSet 的 `pod-template-hash`。
/// 只有这一版的 Pod 才用来判断失败：上一版（或更早）残留的坏 Pod 不算（H3 J5b、DeepSeek A1）。
/// 控制器还没看到最新的 spec，或找不到当前这一版时，不据 Pod 判失败，只看进度期限。
pub fn observe(desired: i32, deploy: &Deployment, pods: &[Pod], current: Option<&str>) -> Observed {
    let st = deploy.status.clone().unwrap_or_default();
    let ready = st.ready_replicas.unwrap_or(0);
    let updated = st.updated_replicas.unwrap_or(0);
    let available = st.available_replicas.unwrap_or(0);
    let total = st.replicas.unwrap_or(0);
    let generation_seen = match (deploy.metadata.generation, st.observed_generation) {
        (Some(g), Some(o)) => o >= g,
        _ => false,
    };

    if generation_seen && let Some(cur) = current {
        let mine: Vec<&Pod> = pods.iter().filter(|p| p.labels().get(TEMPLATE_HASH).map(String::as_str) == Some(cur)).collect();
        if let Some(reason) = fatal_pod_reason(&mine) {
            return Observed { phase: Phase::Failed, message: Some(reason), ready };
        }
    }
    let deadline = st.conditions.unwrap_or_default().into_iter().find(|c| {
        c.type_.as_deref() == Some("Progressing")
            && c.status.as_deref() == Some("False")
            && c.reason.as_deref() == Some("ProgressDeadlineExceeded")
    });
    if let Some(c) = deadline {
        let msg = format!("部署超过进度期限：{}", c.message.unwrap_or_default());
        return Observed { phase: Phase::Failed, message: Some(msg), ready };
    }
    if generation_seen && updated >= desired && ready >= desired && available >= desired && total == desired {
        return Observed { phase: Phase::Running, message: None, ready };
    }
    Observed { phase: Phase::Progressing, message: Some(format!("就绪 {ready}/{desired}")), ready }
}

fn fatal_pod_reason(pods: &[&Pod]) -> Option<String> {
    for pod in pods {
        if pod.metadata.deletion_timestamp.is_some() {
            continue;
        }
        let statuses = pod.status.as_ref().and_then(|s| s.container_statuses.clone()).unwrap_or_default();
        for cs in statuses {
            let Some(w) = cs.state.and_then(|s| s.waiting) else { continue };
            let reason = w.reason.unwrap_or_default();
            if let Some((_, zh)) = FATAL_WAITING.iter().find(|(r, _)| *r == reason) {
                let detail = w.message.map(|m| truncate(&m, 200)).unwrap_or_default();
                let restarts =
                    if reason == "CrashLoopBackOff" { format!("（已重启 {} 次）", cs.restart_count) } else { String::new() };
                return Some(format!("{zh}{restarts}：{reason} {detail}").trim_end().to_string());
            }
        }
    }
    None
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_string() } else { s.chars().take(max).collect::<String>() + "…" }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn deploy(gen_: i64, status: serde_json::Value) -> Deployment {
        serde_json::from_value(json!({
            "metadata": { "name": "web", "generation": gen_ },
            "spec": { "selector": {}, "template": {} },
            "status": status
        }))
        .unwrap()
    }

    fn pod(waiting_reason: &str) -> Pod {
        pod_of("new", waiting_reason)
    }

    fn pod_of(hash: &str, waiting_reason: &str) -> Pod {
        serde_json::from_value(json!({
            "metadata": { "name": format!("web-{hash}-1"), "labels": { "pod-template-hash": hash } },
            "status": { "containerStatuses": [ {
                "name": "app", "image": "x", "imageID": "", "ready": false, "restartCount": 4,
                "state": { "waiting": { "reason": waiting_reason, "message": "back-off" } }
            } ] }
        }))
        .unwrap()
    }

    #[test]
    fn running_when_all_ready() {
        let d =
            deploy(2, json!({ "observedGeneration": 2, "replicas": 2, "updatedReplicas": 2, "readyReplicas": 2, "availableReplicas": 2 }));
        let o = observe(2, &d, &[], Some("new"));
        assert_eq!(o.phase, Phase::Running);
        assert_eq!(o.message, None);
    }

    #[test]
    fn progressing_while_rolling_or_stale() {
        let d =
            deploy(3, json!({ "observedGeneration": 2, "replicas": 2, "updatedReplicas": 2, "readyReplicas": 2, "availableReplicas": 2 }));
        assert_eq!(observe(2, &d, &[], Some("new")).phase, Phase::Progressing, "控制器尚未看到最新的 spec");
        let d =
            deploy(2, json!({ "observedGeneration": 2, "replicas": 3, "updatedReplicas": 2, "readyReplicas": 2, "availableReplicas": 2 }));
        assert_eq!(observe(2, &d, &[], Some("new")).phase, Phase::Progressing, "旧副本还没退出");
        let d = deploy(1, json!({ "observedGeneration": 1, "replicas": 2, "updatedReplicas": 2, "readyReplicas": 1 }));
        assert_eq!(observe(2, &d, &[], Some("new")).message.as_deref(), Some("就绪 1/2"));
    }

    #[test]
    fn image_pull_and_crashloop_fail() {
        let d = deploy(1, json!({ "observedGeneration": 1 }));
        let o = observe(1, &d, &[pod("ImagePullBackOff")], Some("new"));
        assert_eq!(o.phase, Phase::Failed);
        assert!(o.message.unwrap().starts_with("镜像拉取失败"));
        let o = observe(1, &d, &[pod("CrashLoopBackOff")], Some("new"));
        assert!(o.message.unwrap().contains("已重启 4 次"));
        assert_eq!(observe(1, &d, &[pod("ContainerCreating")], Some("new")).phase, Phase::Progressing);
    }

    #[test]
    fn deadline_exceeded_fails() {
        let d = deploy(
            1,
            json!({ "observedGeneration": 1, "conditions": [
            { "type": "Progressing", "status": "False", "reason": "ProgressDeadlineExceeded", "message": "web has timed out" } ] }),
        );
        let o = observe(1, &d, &[], Some("new"));
        assert_eq!(o.phase, Phase::Failed);
        assert!(o.message.unwrap().contains("timed out"));
    }

    #[test]
    fn stale_pods_of_old_template_do_not_fail() {
        // 回滚到上一版时，新版本（坏镜像）的 Pod 还没被删掉：不能把它算成回滚失败
        let d =
            deploy(3, json!({ "observedGeneration": 3, "replicas": 3, "updatedReplicas": 2, "readyReplicas": 2, "availableReplicas": 2 }));
        let o = observe(2, &d, &[pod_of("bad", "ErrImagePull")], Some("good"));
        assert_eq!(o.phase, Phase::Progressing);
        // 当前这一版自己的 Pod 拉不到镜像，照样判失败
        let o = observe(2, &d, &[pod_of("bad", "ErrImagePull"), pod_of("good", "ImagePullBackOff")], Some("good"));
        assert_eq!(o.phase, Phase::Failed);
    }

    #[test]
    fn no_pod_verdict_before_controller_catches_up() {
        // 刚改完 Deployment、控制器还没看到新 spec：残留的坏 Pod 属于哪一版说不清，不据此判失败
        let d = deploy(4, json!({ "observedGeneration": 3 }));
        assert_eq!(observe(1, &d, &[pod_of("x", "ErrImagePull")], Some("x")).phase, Phase::Progressing);
        let d = deploy(4, json!({ "observedGeneration": 4 }));
        assert_eq!(observe(1, &d, &[pod_of("x", "ErrImagePull")], None).phase, Phase::Progressing);
    }
}
