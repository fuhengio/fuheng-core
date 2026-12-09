// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 最小的 RESP 客户端（兼容 Redis 协议的缓存类能力包共用）：只够管理账号、探活。参数一律以批量字符串发送，不拼接命令文本。

use std::time::Duration;

use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
};

#[derive(Debug, PartialEq)]
pub enum Reply {
    Simple(String),
    Error(String),
    Int(i64),
    Bulk(Option<Vec<u8>>),
    Array(Option<Vec<Reply>>),
}

impl Reply {
    pub fn text(&self) -> String {
        match self {
            Reply::Simple(s) | Reply::Error(s) => s.clone(),
            Reply::Int(i) => i.to_string(),
            Reply::Bulk(Some(b)) => String::from_utf8_lossy(b).to_string(),
            Reply::Bulk(None) | Reply::Array(None) => String::new(),
            Reply::Array(Some(items)) => items.iter().map(Reply::text).collect::<Vec<_>>().join(" "),
        }
    }
}

pub fn encode(args: &[&str]) -> Vec<u8> {
    encode_bin(&args.iter().map(|a| a.as_bytes()).collect::<Vec<_>>())
}

/// 参数可以是任意字节（如 DUMP 的序列化值、二进制键）
pub fn encode_bin(args: &[&[u8]]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", args.len()).into_bytes();
    for a in args {
        out.extend(format!("${}\r\n", a.len()).as_bytes());
        out.extend(*a);
        out.extend(b"\r\n");
    }
    out
}

pub struct Conn {
    io: BufReader<TcpStream>,
}

type Res<T> = Result<T, String>;

impl Conn {
    /// 连上并以给定账号认证
    pub async fn connect(host: &str, port: u16, user: &str, password: &str) -> Res<Conn> {
        let tcp = tokio::time::timeout(Duration::from_secs(3), TcpStream::connect((host, port)))
            .await
            .map_err(|_| format!("连接 {host}:{port} 超时"))?
            .map_err(|e| format!("连接 {host}:{port} 失败：{e}"))?;
        let mut c = Conn { io: BufReader::new(tcp) };
        match c.call(&["AUTH", user, password]).await? {
            Reply::Error(e) => Err(format!("账号 {user} 认证失败：{e}")),
            _ => Ok(c),
        }
    }

    pub async fn call(&mut self, args: &[&str]) -> Res<Reply> {
        let fut = async {
            self.io.get_mut().write_all(&encode(args)).await.map_err(|e| e.to_string())?;
            read(&mut self.io).await
        };
        tokio::time::timeout(Duration::from_secs(5), fut).await.map_err(|_| "等待应答超时".to_string())?
    }

    /// 参数为任意字节的调用（值可能较大，时限放宽到 30 秒）
    pub async fn call_bin(&mut self, args: &[&[u8]]) -> Res<Reply> {
        let fut = async {
            self.io.get_mut().write_all(&encode_bin(args)).await.map_err(|e| e.to_string())?;
            read(&mut self.io).await
        };
        tokio::time::timeout(Duration::from_secs(30), fut).await.map_err(|_| "等待应答超时".to_string())?
    }

    /// 调用并要求不是错误应答
    pub async fn ok(&mut self, args: &[&str]) -> Res<Reply> {
        match self.call(args).await? {
            Reply::Error(e) => Err(format!("{} 失败：{e}", args.first().copied().unwrap_or_default())),
            r => Ok(r),
        }
    }
}

async fn line(io: &mut BufReader<TcpStream>) -> Res<String> {
    let mut s = String::new();
    io.read_line(&mut s).await.map_err(|e| e.to_string())?;
    if s.is_empty() {
        return Err("连接被关闭".into());
    }
    Ok(s.trim_end_matches(['\r', '\n']).to_string())
}

fn read(io: &mut BufReader<TcpStream>) -> std::pin::Pin<Box<dyn std::future::Future<Output = Res<Reply>> + Send + '_>> {
    Box::pin(async move {
        let l = line(io).await?;
        let (t, rest) = l.split_at(1.min(l.len()));
        let n = || rest.parse::<i64>().map_err(|_| format!("无法解析的应答：{l}"));
        Ok(match t {
            "+" => Reply::Simple(rest.into()),
            "-" => Reply::Error(rest.into()),
            ":" => Reply::Int(n()?),
            "$" => {
                let len = n()?;
                if len < 0 {
                    Reply::Bulk(None)
                } else {
                    let mut buf = vec![0; len as usize + 2];
                    io.read_exact(&mut buf).await.map_err(|e| e.to_string())?;
                    buf.truncate(len as usize);
                    Reply::Bulk(Some(buf))
                }
            }
            "*" => {
                let len = n()?;
                if len < 0 {
                    Reply::Array(None)
                } else {
                    let mut items = Vec::with_capacity(len as usize);
                    for _ in 0..len {
                        items.push(read(io).await?);
                    }
                    Reply::Array(Some(items))
                }
            }
            _ => return Err(format!("无法解析的应答：{l}")),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_as_bulk_strings() {
        assert_eq!(encode(&["AUTH", "u", "p w"]), b"*3\r\n$4\r\nAUTH\r\n$1\r\nu\r\n$3\r\np w\r\n".to_vec());
    }

    #[test]
    fn reply_text() {
        let r = Reply::Array(Some(vec![Reply::Bulk(Some(b"flags".to_vec())), Reply::Array(Some(vec![Reply::Bulk(Some(b"on".to_vec()))]))]));
        assert_eq!(r.text(), "flags on");
    }
}
