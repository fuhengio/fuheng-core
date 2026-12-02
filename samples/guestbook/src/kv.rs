// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 计数只需要 AUTH 和 INCR，自己写几行 RESP，不引入客户端库。

use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
};

pub struct Target {
    pub host: String,
    pub port: u16,
    pub user: Option<String>,
    pub password: Option<String>,
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(v) = b.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// 解析 redis://[用户[:口令]@]主机[:端口][/库]
pub fn parse(url: &str) -> Option<Target> {
    let rest = url.strip_prefix("redis://")?;
    let rest = rest.split('/').next().unwrap_or_default();
    let (auth, hostport) = match rest.rsplit_once('@') {
        Some((a, h)) => (Some(a), h),
        None => (None, rest),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse().ok()?),
        None => (hostport.to_string(), 6379),
    };
    let (user, password) = match auth {
        Some(a) => match a.split_once(':') {
            Some((u, p)) => ((!u.is_empty()).then(|| decode(u)), Some(decode(p))),
            None => (None, Some(decode(a))),
        },
        None => (None, None),
    };
    Some(Target { host, port, user, password })
}

fn encode(args: &[&str]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", args.len()).into_bytes();
    for a in args {
        out.extend(format!("${}\r\n{a}\r\n", a.len()).as_bytes());
    }
    out
}

async fn reply(io: &mut BufReader<TcpStream>) -> Result<String, String> {
    let mut line = String::new();
    io.read_line(&mut line).await.map_err(|e| e.to_string())?;
    let line = line.trim_end();
    match line.chars().next() {
        Some('-') => Err(line[1..].to_string()),
        Some(_) => Ok(line[1..].to_string()),
        None => Err("连接被关闭".into()),
    }
}

/// 给 key 加一，返回新值
pub async fn incr(url: &str, key: &str) -> Result<i64, String> {
    let t = parse(url).ok_or("缓存地址格式不对")?;
    let tcp = TcpStream::connect((t.host.as_str(), t.port)).await.map_err(|e| e.to_string())?;
    let mut io = BufReader::new(tcp);
    if let Some(p) = &t.password {
        let cmd = match &t.user {
            Some(u) => encode(&["AUTH", u, p]),
            None => encode(&["AUTH", p]),
        };
        io.get_mut().write_all(&cmd).await.map_err(|e| e.to_string())?;
        reply(&mut io).await.map_err(|e| format!("认证失败：{e}"))?;
    }
    io.get_mut().write_all(&encode(&["INCR", key])).await.map_err(|e| e.to_string())?;
    reply(&mut io).await?.parse().map_err(|_| "计数应答不是数字".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_urls() {
        let t = parse("redis://u_1:p%40ss@cache.internal:6379/0").unwrap();
        assert_eq!((t.host.as_str(), t.port), ("cache.internal", 6379));
        assert_eq!((t.user.as_deref(), t.password.as_deref()), (Some("u_1"), Some("p@ss")));
        let t = parse("redis://h").unwrap();
        assert_eq!((t.host.as_str(), t.port, t.password), ("h", 6379, None));
        assert!(parse("http://h").is_none());
    }
}
