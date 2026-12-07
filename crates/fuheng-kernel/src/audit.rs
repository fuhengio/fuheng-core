// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 审计记录的写入（M1 评审 G-04；存放方式见 fuheng_api::audit）。
//!
//! 写入失败时先缓冲在内存里，下一次写入或定时补记时按顺序补上，补记的记录标 buffered（契约 SF03：
//! 审计不丢，允许本地缓冲后补记）。缓冲只在内存里，内核在补记前退出会丢失缓冲，这一点登记在已知限制里。
//! 内核单副本运行（Recreate），同一时刻只有一个写入方，序号和哈希链由内核在内存里接续。

use std::{collections::HashMap, sync::OnceLock, time::Duration};

use fuheng_api::{
    audit::{self, GENESIS, KEEP_FILES, PER_FILE, Record, SEGMENT_LABEL},
    labels,
};
use k8s_openapi::{api::core::v1::ConfigMap, jiff::Timestamp};
use kube::{
    Client, ResourceExt,
    api::{Api, DeleteParams, ListParams, ObjectMeta, Patch, PatchParams, PostParams},
};
use serde_json::json;
use std::collections::BTreeMap;
use tokio::sync::Mutex;
use tracing::{error, info, warn};

/// 缓冲上限：超过时丢弃最早的并报错，避免审计存储长时间不可用时耗尽内存
const MAX_PENDING: usize = 10_000;

struct Segment {
    file: u64,
    count: usize,
    next_seq: u64,
    prev: String,
}

struct Writer {
    client: Client,
    segments: HashMap<String, Segment>,
    pending: Vec<Record>,
}

static WRITER: OnceLock<Mutex<Writer>> = OnceLock::new();

/// 启动时调用一次；同时起一个定时补记缓冲的任务
pub fn init(client: Client) {
    if WRITER.set(Mutex::new(Writer { client, segments: HashMap::new(), pending: Vec::new() })).is_ok() {
        tokio::spawn(async {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                flush().await;
            }
        });
    }
}

/// 记一条审计。时间取调用时刻；写不进去时缓冲，不影响调用方
pub async fn record(mut r: Record) {
    if r.time.is_empty() {
        r.time = Timestamp::now().to_string();
    }
    info!(
        audit = %r.action.name,
        actor = %r.actor.id,
        result = %r.result,
        object = %r.object.as_ref().map(|o| format!("{} {}", o.kind, o.name)).unwrap_or_default(),
        plan = %r.plan.as_ref().map(|p| p.id.as_str()).unwrap_or_default(),
        "审计"
    );
    let Some(w) = WRITER.get() else { return };
    let mut w = w.lock().await;
    w.pending.push(r);
    w.drain().await;
}

/// 补记缓冲里的记录
pub async fn flush() {
    if let Some(w) = WRITER.get() {
        w.lock().await.drain().await;
    }
}

impl Writer {
    async fn drain(&mut self) {
        let mut queue = std::mem::take(&mut self.pending).into_iter();
        while let Some(mut r) = queue.next() {
            if let Err(e) = self.append(&mut r).await {
                warn!(error = %e, "审计写入失败，先缓冲，稍后补记");
                self.pending.push(r);
                self.pending.extend(queue);
                for p in &mut self.pending {
                    p.buffered = true;
                }
                if self.pending.len() > MAX_PENDING {
                    let n = self.pending.len() - MAX_PENDING;
                    error!(dropped = n, "审计缓冲已满，丢弃最早的 {n} 条");
                    self.pending.drain(..n);
                }
                return;
            }
        }
    }

    async fn append(&mut self, r: &mut Record) -> Result<(), kube::Error> {
        let api: Api<ConfigMap> = Api::namespaced(self.client.clone(), audit::NAMESPACE);
        let seg = r.segment();
        if !self.segments.contains_key(&seg) {
            let s = load(&api, &seg).await?;
            self.segments.insert(seg.clone(), s);
        }
        let s = self.segments.get_mut(&seg).expect("刚刚载入");
        if s.file == 0 || s.count >= PER_FILE {
            let n = s.file + 1;
            let cm = ConfigMap {
                metadata: ObjectMeta {
                    name: Some(audit::file_name(&seg, n)),
                    labels: Some(BTreeMap::from([
                        (SEGMENT_LABEL.into(), seg.clone()),
                        (labels::MANAGED_BY.into(), fuheng_api::KERNEL_MANAGER.into()),
                    ])),
                    ..Default::default()
                },
                ..Default::default()
            };
            match api.create(&PostParams::default(), &cm).await {
                Ok(_) => {}
                Err(kube::Error::Api(e)) if e.code == 409 => {}
                Err(e) => return Err(e),
            }
            s.file = n;
            s.count = 0;
            // 滚动：只留最近 KEEP_FILES 个分卷
            if n > KEEP_FILES {
                for old in api.list(&ListParams::default().labels(&format!("{SEGMENT_LABEL}={seg}"))).await?.items {
                    if audit::file_no(&old.name_any()).is_some_and(|k| k + KEEP_FILES <= n) {
                        api.delete(&old.name_any(), &DeleteParams::default()).await.ok();
                    }
                }
            }
        }
        r.seal(s.next_seq, &s.prev);
        let value = serde_json::to_string(&r).unwrap_or_default();
        api.patch(
            &audit::file_name(&seg, s.file),
            &PatchParams::default(),
            &Patch::Merge(json!({ "data": { audit::entry_key(r.seq): value } })),
        )
        .await?;
        s.next_seq += 1;
        s.prev = r.hash.clone();
        s.count += 1;
        Ok(())
    }
}

/// 从已有分卷接续：最新一卷的条数，以及最后一条记录的序号和哈希
async fn load(api: &Api<ConfigMap>, seg: &str) -> Result<Segment, kube::Error> {
    let mut files: Vec<(u64, ConfigMap)> = api
        .list(&ListParams::default().labels(&format!("{SEGMENT_LABEL}={seg}")))
        .await?
        .items
        .into_iter()
        .filter_map(|c| audit::file_no(&c.name_any()).map(|n| (n, c)))
        .collect();
    files.sort_by_key(|(n, _)| std::cmp::Reverse(*n));
    let mut s = Segment { file: 0, count: 0, next_seq: 0, prev: GENESIS.into() };
    if let Some((n, c)) = files.first() {
        s.file = *n;
        s.count = c.data.as_ref().map_or(0, BTreeMap::len);
    }
    for (_, c) in &files {
        if let Some(last) = c.data.as_ref().map(audit::records_of).and_then(|v| v.into_iter().next_back()) {
            s.next_seq = last.seq + 1;
            s.prev = last.hash;
            break;
        }
    }
    Ok(s)
}
