//! `serde_json::Value` ↔ rhai `Dynamic` 手工互转。
//!
//! 不走 rhai 的 serde feature：转换面窄且完全可控（Null/Bool/Number/String/
//! Array/Object），错误行为可预期。脚本侧 object map = 宿主侧 JSON 对象。

use rhai::{Dynamic, Map};
use serde_json::Value;

pub fn json_to_dynamic(v: &Value) -> Dynamic {
    match v {
        Value::Null => Dynamic::UNIT,
        Value::Bool(b) => (*b).into(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.into()
            } else {
                n.as_f64().unwrap_or(0.0).into()
            }
        }
        Value::String(s) => s.as_str().into(),
        Value::Array(a) => Dynamic::from(a.iter().map(json_to_dynamic).collect::<Vec<_>>()),
        Value::Object(m) => {
            let mut map = Map::new();
            for (k, val) in m {
                map.insert(k.as_str().into(), json_to_dynamic(val));
            }
            map.into()
        }
    }
}

pub fn dynamic_to_json(d: &Dynamic) -> Value {
    // 先取只读引用做类型分派；Clone 代价对描述树量级可忽略。
    if d.is_unit() {
        Value::Null
    } else if let Ok(b) = d.as_bool() {
        Value::Bool(b)
    } else if let Ok(i) = d.as_int() {
        Value::Number(i.into())
    } else if let Some(u) = d.clone().try_cast::<u64>() {
        // rhai UInt（如 task_run 返回的 u64 任务 id）不能丢进字符串兜底
        Value::Number(u.into())
    } else if let Ok(f) = d.as_float() {
        serde_json::Number::from_f64(f)
            .map(Value::Number)
            .unwrap_or(Value::Null)
    } else if let Ok(s) = d.clone().into_string() {
        Value::String(s)
    } else if let Ok(arr) = d.clone().into_array() {
        Value::Array(arr.iter().map(dynamic_to_json).collect())
    } else if let Some(map) = d.clone().try_cast::<Map>() {
        let mut obj = serde_json::Map::new();
        for (k, v) in map {
            obj.insert(k.to_string(), dynamic_to_json(&v));
        }
        Value::Object(obj)
    } else {
        // 其余类型（char/BLOB/自定义）降级为字符串表示，保证回调数据不丢。
        Value::String(format!("{d}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn roundtrip_object() {
        let v = json!({
            "name": "面板",
            "count": 3,
            "ratio": 0.5,
            "on": true,
            "nil": null,
            "items": ["a", "b"],
            "nested": { "deep": 1 }
        });
        let d = json_to_dynamic(&v);
        assert_eq!(dynamic_to_json(&d), v);
    }

    #[test]
    fn unit_to_null() {
        assert_eq!(dynamic_to_json(&Dynamic::UNIT), Value::Null);
    }
}
