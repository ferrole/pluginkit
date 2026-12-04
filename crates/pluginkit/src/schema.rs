//! 扩展点 `opts` 的 schema：JSON Schema 的一个子集。
//!
//! 支持 `type`、`enum`、`required`、`properties`、`additionalProperties`、
//! `items`，外加不参与校验的 `description`。别的关键字不支持：登记种类时
//! [`check_supported`] 直接报错，不悄悄放过——否则宿主会以为校验过了。

use serde_json::Value;

const TYPES: [&str; 7] = [
    "object", "array", "string", "number", "integer", "boolean", "null",
];
const KEYWORDS: &str = "type、enum、required、properties、additionalProperties、items、description";

/// schema 里只有受支持的关键字。登记扩展点种类时调。
pub fn check_supported(schema: &Value) -> Result<(), String> {
    check(schema, "opts_schema")
}

fn check(schema: &Value, path: &str) -> Result<(), String> {
    let Some(object) = schema.as_object() else {
        return Err(format!("{path} 必须是 object"));
    };
    for (key, value) in object {
        let unsupported = |what: &str| format!("{path} 里的 {what} 不受支持（支持: {KEYWORDS}）");
        match key.as_str() {
            "description" => {}
            "type" => {
                if !value.as_str().is_some_and(|t| TYPES.contains(&t)) {
                    return Err(format!("{path}.type 只认 {TYPES:?}"));
                }
            }
            "enum" => {
                if value.as_array().is_none() {
                    return Err(format!("{path}.enum 必须是数组"));
                }
            }
            "required" => {
                let items = value
                    .as_array()
                    .filter(|items| items.iter().all(Value::is_string))
                    .ok_or_else(|| format!("{path}.required 必须是字符串数组"))?;
                if items.is_empty() {
                    return Err(format!("{path}.required 不能是空数组"));
                }
            }
            "properties" => {
                let properties = value
                    .as_object()
                    .ok_or_else(|| format!("{path}.properties 必须是 object"))?;
                for (name, sub) in properties {
                    check(sub, &format!("{path}.properties.{name}"))?;
                }
            }
            "items" => check(value, &format!("{path}.items"))?,
            "additionalProperties" => {
                if !value.is_boolean() {
                    check(value, &format!("{path}.additionalProperties"))?;
                }
            }
            other => return Err(unsupported(&format!("{other:?}"))),
        }
    }
    Ok(())
}

/// 按 schema 校验一个值，出错时说明是哪一项、差在哪。schema 里的关键字
/// 都受支持时才会走到这里，没写关键字的方面不校验。
pub fn validate(schema: &Value, value: &Value) -> Result<(), String> {
    validate_at(schema, value, "opts")
}

/// [`validate`]，但报错里的根名字用 `root`（不叫 `opts` 的值用它，如任务的
/// payload）。
pub fn validate_named(schema: &Value, value: &Value, root: &str) -> Result<(), String> {
    validate_at(schema, value, root)
}

fn validate_at(schema: &Value, value: &Value, path: &str) -> Result<(), String> {
    let Some(schema) = schema.as_object() else {
        return Ok(());
    };
    if let Some(ty) = get_str(schema, "type")
        && !is_type(value, ty)
    {
        return Err(format!("{path} 应为 {ty}，实际是 {}", type_of(value)));
    }
    if let Some(options) = schema.get("enum").and_then(Value::as_array)
        && !options.contains(value)
    {
        let options: Vec<String> = options.iter().map(Value::to_string).collect();
        return Err(format!(
            "{path} 的值 {value} 不在可选范围内 [{}]",
            options.join(", ")
        ));
    }
    if let (Some(items), Some(array)) = (schema.get("items"), value.as_array()) {
        for (i, item) in array.iter().enumerate() {
            validate_at(items, item, &format!("{path}[{i}]"))?;
        }
    }
    let Some(map) = value.as_object() else {
        return Ok(());
    };
    let properties = schema.get("properties").and_then(Value::as_object);
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for name in required.iter().filter_map(Value::as_str) {
            if !map.contains_key(name) {
                return Err(format!("{path} 缺少必填项 {name}"));
            }
        }
    }
    let closed = schema.get("additionalProperties") == Some(&Value::Bool(false));
    for (key, item) in map {
        match properties.and_then(|p| p.get(key)) {
            Some(sub) => validate_at(sub, item, &format!("{path}.{key}"))?,
            None if closed => {
                return Err(format!(
                    "{path}.{key} 不在 schema 里（additionalProperties = false）"
                ));
            }
            None => {}
        }
    }
    Ok(())
}

fn get_str<'a>(map: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Value::as_str)
}

fn is_type(value: &Value, ty: &str) -> bool {
    match ty {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => {
            value.is_i64() || value.is_u64() || value.as_f64().is_some_and(|f| f.fract() == 0.0)
        }
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => true,
    }
}

fn type_of(value: &Value) -> &'static str {
    if value.is_object() {
        "object"
    } else if value.is_array() {
        "array"
    } else if value.is_string() {
        "string"
    } else if value.is_number() {
        "number"
    } else if value.is_boolean() {
        "boolean"
    } else {
        "null"
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn schema() -> Value {
        json!({
            "type": "object",
            "description": "不参与校验",
            "required": ["pattern"],
            "properties": {
                "pattern": { "type": "string" },
                "priority": { "type": "integer", "enum": [0, 1, 2] },
                "tags": { "type": "array", "items": { "type": "string" } },
                "match": {
                    "type": "object",
                    "required": ["host"],
                    "properties": { "host": { "type": "string" }, "port": { "type": "integer" } }
                }
            },
            "additionalProperties": false
        })
    }

    #[test]
    fn accepts_values_that_match() {
        assert_eq!(validate(&schema(), &json!({ "pattern": "/a" })), Ok(()));
        assert_eq!(
            validate(
                &schema(),
                &json!({ "pattern": "x", "priority": 2, "tags": [], "match": { "host": "h", "port": 80 } })
            ),
            Ok(())
        );
    }

    #[test]
    fn rejects_and_names_the_offending_item() {
        let cases = [
            (json!({}), "opts 缺少必填项 pattern"),
            (
                json!({ "pattern": 1 }),
                "opts.pattern 应为 string，实际是 number",
            ),
            (
                json!({ "pattern": "x", "priority": 3 }),
                "opts.priority 的值 3 不在可选范围内 [0, 1, 2]",
            ),
            (
                json!({ "pattern": "x", "priority": 1.5 }),
                "opts.priority 应为 integer，实际是 number",
            ),
            (
                json!({ "pattern": "x", "tags": ["a", 1] }),
                "opts.tags[1] 应为 string，实际是 number",
            ),
            (
                json!({ "pattern": "x", "match": { "port": "80" } }),
                "opts.match 缺少必填项 host",
            ),
            (
                json!({ "pattern": "x", "match": { "host": 7, "port": 80 } }),
                "opts.match.host 应为 string，实际是 number",
            ),
            (
                json!({ "pattern": "x", "other": 1 }),
                "opts.other 不在 schema 里（additionalProperties = false）",
            ),
        ];
        for (value, expected) in cases {
            assert_eq!(validate(&schema(), &value), Err(expected.to_string()));
        }
    }

    #[test]
    fn unsupported_keywords_are_reported_where_they_are() {
        assert_eq!(check_supported(&schema()), Ok(()));
        assert_eq!(
            check_supported(&json!({ "type": "object", "minLength": 3 })),
            Err("opts_schema 里的 \"minLength\" 不受支持（支持: type、enum、required、properties、additionalProperties、items、description）".into())
        );
        assert_eq!(
            check_supported(&json!({ "type": "object", "properties": { "a": { "pattern": "^x" } } })),
            Err("opts_schema.properties.a 里的 \"pattern\" 不受支持（支持: type、enum、required、properties、additionalProperties、items、description）".into())
        );
        assert!(check_supported(&json!("object")).is_err());
        assert!(check_supported(&json!({ "type": "whatever" })).is_err());
        assert!(check_supported(&json!({ "type": "object", "required": [] })).is_err());
    }
}
