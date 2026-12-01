// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 契约里的时长写法（如 30s、2m、1h），见 common.schema.yaml 的 duration。

#[derive(thiserror::Error, Debug, PartialEq)]
#[error("无法识别的时长：{0}（应形如 500ms、30s、2m、1h、1d）")]
pub struct BadDuration(pub String);

/// 换算成秒，不足 1 秒的向上取整
pub fn duration_secs(s: &str) -> Result<i64, BadDuration> {
    let bad = || BadDuration(s.to_string());
    let split = s.find(|c: char| !c.is_ascii_digit()).ok_or_else(bad)?;
    let (num, unit) = s.split_at(split);
    let n: i64 = num.parse().map_err(|_| bad())?;
    Ok(match unit {
        "ms" => (n + 999) / 1000,
        "s" => n,
        "m" => n * 60,
        "h" => n * 3600,
        "d" => n * 86400,
        _ => return Err(bad()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses() {
        assert_eq!(duration_secs("30s"), Ok(30));
        assert_eq!(duration_secs("2m"), Ok(120));
        assert_eq!(duration_secs("1500ms"), Ok(2));
        assert_eq!(duration_secs("1d"), Ok(86400));
        assert!(duration_secs("10").is_err());
        assert!(duration_secs("s").is_err());
        assert!(duration_secs("3w").is_err());
    }
}
