use serde_json::Value;
use sha2::{Digest, Sha256};
use std::cmp::Ordering;

/// 与旧版账本共用请求指纹，升级后同一请求仍命中旧回执。
pub fn request_fingerprint(method: &str, params: &Value) -> String {
    let mut json = String::from("{\"method\":");
    write_string(&mut json, method);
    json.push_str(",\"params\":");
    write_value(&mut json, params);
    json.push('}');
    format!("{:x}", Sha256::digest(json.as_bytes()))
}

fn write_string(json: &mut String, value: &str) {
    json.push_str(&serde_json::to_string(value).expect("字符串可序列化"));
}

fn index_key(key: &str) -> Option<u32> {
    let bytes = key.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 10
        || (bytes[0] == b'0' && bytes.len() > 1)
        || !bytes.iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    key.parse().ok().filter(|index| *index < u32::MAX)
}

fn compare_keys(a: &str, b: &str) -> Ordering {
    // JSON.stringify 始终先列出整数索引；其余键沿用旧版的 UTF-16 排序。
    match (index_key(a), index_key(b)) {
        (Some(a), Some(b)) => a.cmp(&b),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => a.encode_utf16().cmp(b.encode_utf16()),
    }
}

fn write_value(json: &mut String, value: &Value) {
    match value {
        Value::Null => json.push_str("null"),
        Value::Bool(value) => json.push_str(if *value { "true" } else { "false" }),
        Value::String(value) => write_string(json, value),
        Value::Number(value) => {
            let value = value.as_f64().expect("serde_json 的数字可转为有限浮点数");
            if value == 0.0 {
                json.push('0');
            } else {
                json.push_str(ryu_js::Buffer::new().format_finite(value));
            }
        }
        Value::Array(items) => {
            json.push('[');
            for (index, item) in items.iter().enumerate() {
                if index != 0 {
                    json.push(',');
                }
                write_value(json, item);
            }
            json.push(']');
        }
        Value::Object(items) => {
            let mut items = items.iter().collect::<Vec<_>>();
            items.sort_unstable_by(|(a, _), (b, _)| compare_keys(a, b));
            json.push('{');
            for (index, (key, item)) in items.into_iter().enumerate() {
                if index != 0 {
                    json.push(',');
                }
                write_string(json, key);
                json.push(':');
                write_value(json, item);
            }
            json.push('}');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_legacy_ledger_fingerprints() {
        // 预期值来自 packages/protocol/contracts.mjs，输入仅使用合成数据。
        for (method, params, expected) in [
            (
                "turn.send",
                r#"{"threadId":"synthetic-thread","text":"中文 😺","choices":{"model":"example","effort":"medium"},"attachments":[]}"#,
                "7016cf0fcf6da94e045cee387cc721c210b2d4dcff5795d628366479247db49b",
            ),
            (
                "example",
                r#"{"b":[0.1,1e-7,-0,1e21,1000000000000000100],"a":{"2":"二","10":"十","01":"前缀","﨑":"BMP","𐀀":"非 BMP","4294967294":true,"4294967295":null}}"#,
                "e3738c057049c15e37da1b77127815e011d44d735cac2c1cd15c0f6702d686e0",
            ),
            (
                "example",
                r#"{"data":["方向\u2028","\"\\\n\u0000",null],"other":[{"value":true},{"value":null}]}"#,
                "f0223d3f58ba52db313da76f9802cb5610894a4fd83517463eb79d5770b8ab57",
            ),
        ] {
            let params = serde_json::from_str(params).unwrap();
            assert_eq!(request_fingerprint(method, &params), expected);
        }
    }
}
