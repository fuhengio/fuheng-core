// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 契约生命周期接口。生成的代码位于 [`v0`]，另附几个内核与提供者都会用到的小工具。

#[allow(clippy::all, clippy::pedantic)]
pub mod v0 {
    tonic::include_proto!("fuheng.contract.v0");
}

use v0::{Operation, error::Code, operation::State};

/// 当前时刻
pub fn now() -> Option<prost_types::Timestamp> {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    Some(prost_types::Timestamp { seconds: d.as_secs() as i64, nanos: d.subsec_nanos() as i32 })
}

/// 操作是否已结束
pub fn is_done(op: &Operation) -> bool {
    matches!(State::try_from(op.state), Ok(State::Succeeded | State::Failed | State::Partial | State::Cancelled))
}

/// 按契约 L9 返回"不支持"的操作
pub fn unsupported(id: String, method: &str) -> Operation {
    failed(id, Code::Unsupported, format!("托管级提供者不支持 {method}"), false)
}

/// 失败的操作。retry_safe 与 rollback_safe 都为 true：调用前没有改变任何状态
pub fn failed(id: String, code: Code, message: String, retryable: bool) -> Operation {
    Operation {
        id,
        state: State::Failed as i32,
        error: Some(v0::Error { code: code as i32, message, retryable, remediation: String::new() }),
        retry_safe: true,
        rollback_safe: true,
        started_at: now(),
        finished_at: now(),
        ..Default::default()
    }
}

/// 读出操作的错误说明
pub fn error_text(op: &Operation) -> String {
    match &op.error {
        Some(e) => {
            let code = Code::try_from(e.code).map(|c| c.as_str_name()).unwrap_or("UNKNOWN");
            format!("{code}：{}", e.message)
        }
        None => "未给出原因".into(),
    }
}

/// JSON 转成 protobuf 的 Struct。顶层不是对象时返回空 Struct
pub fn json_to_struct(v: &serde_json::Value) -> prost_types::Struct {
    match json_to_value(v).kind {
        Some(prost_types::value::Kind::StructValue(s)) => s,
        _ => prost_types::Struct::default(),
    }
}

fn json_to_value(v: &serde_json::Value) -> prost_types::Value {
    use prost_types::value::Kind;
    let kind = match v {
        serde_json::Value::Null => Kind::NullValue(0),
        serde_json::Value::Bool(b) => Kind::BoolValue(*b),
        serde_json::Value::Number(n) => Kind::NumberValue(n.as_f64().unwrap_or_default()),
        serde_json::Value::String(s) => Kind::StringValue(s.clone()),
        serde_json::Value::Array(a) => Kind::ListValue(prost_types::ListValue { values: a.iter().map(json_to_value).collect() }),
        serde_json::Value::Object(o) => {
            Kind::StructValue(prost_types::Struct { fields: o.iter().map(|(k, v)| (k.clone(), json_to_value(v))).collect() })
        }
    };
    prost_types::Value { kind: Some(kind) }
}

/// protobuf 的 Struct 转成 JSON
pub fn struct_to_json(s: &prost_types::Struct) -> serde_json::Value {
    serde_json::Value::Object(s.fields.iter().map(|(k, v)| (k.clone(), value_to_json(v))).collect())
}

fn value_to_json(v: &prost_types::Value) -> serde_json::Value {
    use prost_types::value::Kind;
    match &v.kind {
        None | Some(Kind::NullValue(_)) => serde_json::Value::Null,
        Some(Kind::BoolValue(b)) => (*b).into(),
        Some(Kind::NumberValue(n)) => {
            if n.fract() == 0.0 && n.abs() < 9e15 {
                (*n as i64).into()
            } else {
                serde_json::json!(n)
            }
        }
        Some(Kind::StringValue(s)) => s.clone().into(),
        Some(Kind::ListValue(l)) => serde_json::Value::Array(l.values.iter().map(value_to_json).collect()),
        Some(Kind::StructValue(s)) => struct_to_json(s),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_roundtrip() {
        let v = serde_json::json!({ "model": "relational", "replicas": { "min": 1, "max": 3 }, "tags": ["a", true, null], "r": 0.5 });
        assert_eq!(struct_to_json(&json_to_struct(&v)), v);
    }

    #[test]
    fn unsupported_is_failed() {
        let op = unsupported("op-1".into(), "Backup");
        assert!(is_done(&op));
        assert!(error_text(&op).starts_with("UNSUPPORTED"));
    }
}
