// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 兼容 Redis 协议的缓存的全量备份与恢复（Valkey、Garnet 共用）。
//!
//! 备份：SCAN 遍历 0 号库，逐个键取 DUMP（引擎自己的序列化值）与 PTTL，写成本文件格式。
//! 恢复（契约 L13）：先在 1 号库里 RESTORE 全部键，全部成功后 SWAPDB 0 1 一次性替换，再清空换下来的旧数据；
//! 中途失败只清空 1 号库，0 号库原样不动。
//! 验证：恢复到一个空的临时库，核对键数后清空。
//!
//! 文件格式：开头 `FHKV1\n`；每个键一条记录：键长（u32 大端）、键、剩余毫秒（i64 大端，-1 为不过期）、值长（u32 大端）、值；
//! 结尾一条键长为 0xFFFFFFFF 的记录，后跟键的总数（u64 大端），用来发现被截断的文件。

use std::path::Path;

use fuheng_proto::v0::error::Code;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, BufWriter};

use crate::{
    resp::{Conn, Reply},
    store::OpError,
};

const MAGIC: &[u8] = b"FHKV1\n";
const END: u32 = u32::MAX;
/// 恢复时先写入的库；替换后它存放旧数据，随即清空
const SIDE_DB: &str = "1";

fn io_err(what: &str) -> impl Fn(std::io::Error) -> OpError + '_ {
    move |e| OpError::retryable(Code::Unavailable, format!("{what}：{e}"))
}

fn cmd_err(e: String) -> OpError {
    OpError::retryable(Code::Unavailable, e)
}

/// 全量备份 0 号库到 out。备份期间实例照常读写；遍历期间新写入的键可能在也可能不在备份里（SCAN 的语义）
pub async fn backup(c: &mut Conn, out: &Path) -> Result<u64, OpError> {
    c.ok(&["SELECT", "0"]).await.map_err(cmd_err)?;
    let f = tokio::fs::File::create(out).await.map_err(io_err("建备份文件失败"))?;
    let mut w = BufWriter::new(f);
    w.write_all(MAGIC).await.map_err(io_err("写备份失败"))?;
    let mut cursor = "0".to_string();
    let mut n: u64 = 0;
    loop {
        let r = c.ok(&["SCAN", &cursor, "COUNT", "500"]).await.map_err(cmd_err)?;
        let Reply::Array(Some(mut parts)) = r else { return Err(cmd_err("SCAN 的应答格式不对".into())) };
        let keys = match parts.pop() {
            Some(Reply::Array(Some(k))) => k,
            _ => Vec::new(),
        };
        cursor = parts.pop().map(|r| r.text()).unwrap_or_else(|| "0".into());
        for k in keys {
            let Reply::Bulk(Some(key)) = k else { continue };
            let pttl = match c.call_bin(&[b"PTTL", &key]).await.map_err(cmd_err)? {
                Reply::Int(t) => t,
                _ => -1,
            };
            if pttl == -2 {
                continue; // 遍历期间过期或被删
            }
            let value = match c.call_bin(&[b"DUMP", &key]).await.map_err(cmd_err)? {
                Reply::Bulk(Some(v)) => v,
                Reply::Bulk(None) => continue,
                Reply::Error(e) => return Err(cmd_err(format!("DUMP 失败：{e}"))),
                _ => return Err(cmd_err("DUMP 的应答格式不对".into())),
            };
            w.write_all(&(key.len() as u32).to_be_bytes()).await.map_err(io_err("写备份失败"))?;
            w.write_all(&key).await.map_err(io_err("写备份失败"))?;
            w.write_all(&pttl.max(-1).to_be_bytes()).await.map_err(io_err("写备份失败"))?;
            w.write_all(&(value.len() as u32).to_be_bytes()).await.map_err(io_err("写备份失败"))?;
            w.write_all(&value).await.map_err(io_err("写备份失败"))?;
            n += 1;
        }
        if cursor == "0" {
            break;
        }
    }
    w.write_all(&END.to_be_bytes()).await.map_err(io_err("写备份失败"))?;
    w.write_all(&n.to_be_bytes()).await.map_err(io_err("写备份失败"))?;
    w.flush().await.map_err(io_err("写备份失败"))?;
    w.get_mut().sync_all().await.map_err(io_err("写盘失败"))?;
    Ok(n)
}

/// 把备份文件逐条写进当前选中的库（RESTORE … REPLACE）。返回键数；文件被截断或格式不对时报错（不可重试）
async fn load(c: &mut Conn, file: &Path) -> Result<u64, OpError> {
    let bad = |why: &str| OpError::new(Code::Internal, format!("备份内容无法解析：{why}"));
    let f = tokio::fs::File::open(file).await.map_err(io_err("打开备份失败"))?;
    let mut r = BufReader::new(f);
    let mut magic = [0u8; 6];
    r.read_exact(&mut magic).await.map_err(|_| bad("文件太短"))?;
    if magic != MAGIC {
        return Err(bad("不是缓存备份文件"));
    }
    let mut n: u64 = 0;
    loop {
        let klen = r.read_u32().await.map_err(|_| bad("文件被截断"))?;
        if klen == END {
            let total = r.read_u64().await.map_err(|_| bad("文件被截断"))?;
            if total != n {
                return Err(bad(&format!("记录数 {n} 与结尾记的 {total} 不符")));
            }
            return Ok(n);
        }
        let mut key = vec![0u8; klen as usize];
        r.read_exact(&mut key).await.map_err(|_| bad("文件被截断"))?;
        let pttl = r.read_i64().await.map_err(|_| bad("文件被截断"))?;
        let vlen = r.read_u32().await.map_err(|_| bad("文件被截断"))?;
        let mut value = vec![0u8; vlen as usize];
        r.read_exact(&mut value).await.map_err(|_| bad("文件被截断"))?;
        let ttl = pttl.max(0).to_string();
        match c.call_bin(&[b"RESTORE", &key, ttl.as_bytes(), &value, b"REPLACE"]).await.map_err(cmd_err)? {
            Reply::Error(e) => return Err(OpError::new(Code::Internal, format!("RESTORE 失败：{e}"))),
            _ => n += 1,
        }
    }
}

/// 覆盖恢复：先恢复到 1 号库，成功后 SWAPDB 0 1 替换，再清空换下来的旧数据。失败时 0 号库不变
pub async fn restore(c: &mut Conn, file: &Path) -> Result<u64, OpError> {
    c.ok(&["SELECT", SIDE_DB]).await.map_err(cmd_err)?;
    c.ok(&["FLUSHDB"]).await.map_err(cmd_err)?;
    let n = match load(c, file).await {
        Ok(n) => n,
        Err(e) => {
            let _ = c.ok(&["FLUSHDB"]).await;
            return Err(e);
        }
    };
    c.ok(&["SWAPDB", "0", SIDE_DB]).await.map_err(cmd_err)?;
    // 连接仍选着 1 号库，它现在存的是恢复前的数据
    c.ok(&["FLUSHDB"]).await.map_err(cmd_err)?;
    c.ok(&["SELECT", "0"]).await.map_err(cmd_err)?;
    Ok(n)
}

/// 验证：恢复到空的临时库 db（不能是 0），核对键数后清空
pub async fn verify(c: &mut Conn, file: &Path, db: u8) -> Result<String, OpError> {
    let db = db.max(2).to_string();
    c.ok(&["SELECT", &db]).await.map_err(cmd_err)?;
    let before = c.ok(&["DBSIZE"]).await.map_err(cmd_err)?;
    if before != Reply::Int(0) {
        return Err(OpError::retryable(Code::Conflict, format!("临时库 {db} 不是空的，可能另一次验证正在进行")));
    }
    let res = load(c, file).await;
    let size = c.ok(&["DBSIZE"]).await.map_err(cmd_err);
    let _ = c.ok(&["FLUSHDB"]).await;
    let _ = c.ok(&["SELECT", "0"]).await;
    let n = res?;
    match size? {
        Reply::Int(k) if k as u64 == n => Ok(format!("恢复到临时库 {db}：{n} 个键，与备份记录一致，已清空")),
        other => Err(OpError::new(Code::Internal, format!("恢复后键数 {} 与备份的 {n} 不符", other.text()))),
    }
}
