// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 已释放、保留了数据的实例登记（契约 K9、KN-15）。
//!
//! 登记记在 Data 所在命名空间的注解上，键为 released.fuheng.dev/<实例编号>，每个实例一条，互不覆盖。
//! 早先的版本按 Data 名称登记（键为 released.fuheng.dev/<Data 名>，值里没有 data 字段），
//! 同名的 Data 第二次释放会覆盖第一次的登记（M1 评审 G-02）；这类旧登记照常读取，按键里的名称归属。

use std::collections::BTreeMap;

use k8s_openapi::jiff::Timestamp;
use serde::{Deserialize, Serialize};

/// 登记注解键的前缀
pub const PREFIX: &str = "released.fuheng.dev/";

/// 实例的登记键
pub fn key(instance: &str) -> String {
    format!("{PREFIX}{instance}")
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Debug, Clone, Default)]
pub struct Released {
    /// 释放时 Data 的名称；旧登记没有这个字段，读出时用键里的名称补上
    #[serde(default)]
    pub data: String,
    pub instance: String,
    pub provider: String,
    pub model: String,
    pub protocol: String,
    #[serde(default)]
    pub kind: String,
    /// 释放时间（RFC 3339）；旧登记没有
    #[serde(default, rename = "releasedAt", skip_serializing_if = "String::is_empty")]
    pub released_at: String,
}

impl Released {
    /// 能否接回给这个描述：名称、模型、协议、实例类型都相同
    pub fn fits(&self, data: &str, model: &str, protocol: &str, kind: &str) -> bool {
        self.data == data && self.model == model && self.protocol == protocol && self.kind == kind
    }

    fn time(&self) -> Option<Timestamp> {
        self.released_at.parse().ok()
    }
}

/// 现在的时间，写进登记
pub fn now() -> String {
    Timestamp::now().to_string()
}

/// 命名空间注解里的全部登记：（注解键, 登记），按 Data 名称、释放时间排序。读不出的条目略过
pub fn entries(annotations: &BTreeMap<String, String>) -> Vec<(String, Released)> {
    let mut out: Vec<(String, Released)> = annotations
        .iter()
        .filter_map(|(k, v)| {
            let suffix = k.strip_prefix(PREFIX)?;
            let mut r: Released = serde_json::from_str(v).ok()?;
            if r.data.is_empty() {
                r.data = suffix.to_string();
            }
            Some((k.clone(), r))
        })
        .collect();
    out.sort_by(|a, b| (&a.1.data, a.1.time(), &a.1.instance).cmp(&(&b.1.data, b.1.time(), &b.1.instance)));
    out
}

/// 同名 Data 重建时接回哪一个：名称、模型、协议、实例类型都相同的登记里最近释放的那个
pub fn pick<'a>(all: &'a [(String, Released)], data: &str, model: &str, protocol: &str, kind: &str) -> Option<&'a (String, Released)> {
    // entries 已按释放时间升序（没有时间的旧登记排在最前），取最后一个
    all.iter().rfind(|(_, r)| r.fits(data, model, protocol, kind))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(data: &str, inst: &str, at: &str) -> Released {
        Released {
            data: data.into(),
            instance: inst.into(),
            provider: "pg-hosted".into(),
            model: "relational".into(),
            protocol: "postgresql".into(),
            kind: String::new(),
            released_at: at.into(),
        }
    }

    #[test]
    fn second_release_of_same_name_keeps_first() {
        let mut ann = BTreeMap::new();
        for x in [r("db", "d-1", "2026-12-07T01:00:00Z"), r("db", "d-2", "2026-12-07T02:00:00.5Z")] {
            ann.insert(key(&x.instance), serde_json::to_string(&x).unwrap());
        }
        // 旧格式：按名称登记，值里没有 data 和释放时间
        ann.insert(
            format!("{PREFIX}db"),
            r#"{"instance":"d-0","provider":"pg-hosted","model":"relational","protocol":"postgresql"}"#.into(),
        );
        ann.insert(format!("{PREFIX}bad"), "不是 JSON".into());
        ann.insert("other/x".into(), "{}".into());
        let all = entries(&ann);
        let insts: Vec<&str> = all.iter().map(|(_, r)| r.instance.as_str()).collect();
        assert_eq!(insts, ["d-0", "d-1", "d-2"], "三次释放都留有登记");
        assert!(all.iter().all(|(_, r)| r.data == "db"));
        // 接回最近释放的一个
        let (k, got) = pick(&all, "db", "relational", "postgresql", "").unwrap();
        assert_eq!((k.as_str(), got.instance.as_str()), ("released.fuheng.dev/d-2", "d-2"));
        // 模型、协议、实例类型或名称不同都不接回
        assert!(pick(&all, "db", "relational", "mysql", "").is_none());
        assert!(pick(&all, "db", "relational", "postgresql", "large").is_none());
        assert!(pick(&all, "db2", "relational", "postgresql", "").is_none());
    }

    #[test]
    fn instance_key_is_valid_annotation_name() {
        let k = key("d-0f6c1f6e-2b7a-4f7e-9a51-3d1c2b0a9e88");
        let name = k.strip_prefix(PREFIX).unwrap();
        assert!(name.len() <= 63 && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)));
    }
}
