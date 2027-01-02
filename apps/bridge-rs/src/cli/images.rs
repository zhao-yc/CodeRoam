use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};

const MAX_IMAGES: usize = 3;
const MAX_BYTES: usize = 320 * 1024;
const INVALID: ReplyError = error(
    "BAD_IMAGES",
    "请选择有效的 JPEG 或 PNG 图片，每张不超过 320 KB",
);

/// 与手机协议保持相同的字节上限、规范编码和文件头校验。只转发内嵌数据，不读文件或抓取链接。
fn valid(source: &str) -> bool {
    let (png, data) = if let Some(data) = source.strip_prefix("data:image/png;base64,") {
        (true, data)
    } else if let Some(data) = source.strip_prefix("data:image/jpeg;base64,") {
        (false, data)
    } else {
        return false;
    };
    if data.len() > MAX_BYTES.div_ceil(3) * 4 {
        return false;
    }
    let Ok(bytes) = STANDARD.decode(data) else {
        return false;
    };
    bytes.len() <= MAX_BYTES
        && if png {
            bytes.len() >= 24 && bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        } else {
            bytes.len() >= 4 && bytes.starts_with(&[255, 216, 255])
        }
}

/// 先验证整条消息再提交，不能因一张图片无效而静默改成纯文字或少发图片。
pub(super) fn input(p: &Value, supports_images: bool) -> Result<Vec<Value>> {
    let images = match p.get("images") {
        None => &[][..],
        Some(Value::Array(a)) if a.len() <= MAX_IMAGES => a.as_slice(),
        _ => return Err(error("BAD_IMAGES", "每次最多发送 3 张图片")),
    };
    let text = p["text"].as_str().ok_or(BAD)?;
    if text.encode_utf16().count() > 32000
        || text.trim().is_empty()
            && images.is_empty()
            && !p["attachments"].as_array().is_some_and(|a| !a.is_empty())
    {
        return Err(BAD);
    }
    if !images.is_empty() && !supports_images {
        return Err(error("BAD_IMAGES", "当前 CLI 模型不支持图片，输入已保留"));
    }
    let mut input = Vec::new();
    if !text.trim().is_empty() {
        input.push(json!({"type":"text","text":text}));
    }
    for source in images {
        let url = source.as_str().filter(|s| valid(s)).ok_or(INVALID)?;
        input.push(json!({"type":"image","url":url}));
    }
    Ok(input)
}

pub(super) fn from_content(content: &[Value]) -> Vec<&str> {
    content
        .iter()
        .filter(|p| p["type"] == "image")
        .filter_map(|p| p["url"].as_str())
        .filter(|s| valid(s))
        .take(MAX_IMAGES)
        .collect()
}

/// 使用当前实例和可见消息重新定位助手原图，不能按手机输入的路径读取文件。
pub(super) fn message_preview(session: &Conversation, home: &Path, p: &Value) -> Result<Value> {
    let id = identifier(&p["messageId"]).ok_or(BAD)?;
    let (snapshot, files) = crate::live_session::project_with_files(&session.state, |item| {
        item["images"].as_array().map_or(0, Vec::len)
    });
    if let Some(paths) = files.get(id) {
        return crate::assistant_images::preview(paths, home, &snapshot, p);
    }
    preview(session, p)
}

/// 调用前已校验实例代次及手机订阅。按快照中的消息编号选取用户内嵌图片。
pub(super) fn preview(session: &Conversation, p: &Value) -> Result<Value> {
    let id = identifier(&p["messageId"]).ok_or(BAD)?;
    let unavailable = error("IMAGE_UNAVAILABLE", "当前聊天记录中未找到可预览的图片");
    let images = session.state["turns"]
        .as_array()
        .ok_or(BAD)?
        .iter()
        .rev()
        .flat_map(|t| t["items"].as_array().into_iter().flatten().rev())
        .find(|item| item["id"] == id && item["type"] == "userMessage")
        .and_then(|item| item["images"].as_array())
        .filter(|a| !a.is_empty())
        .ok_or(unavailable)?;
    if p.get("imageIndex").is_none() && p.get("chunkIndex").is_none() {
        return Ok(json!({"images":images}));
    }
    if p["chunkIndex"].as_u64() != Some(0) {
        return Err(BAD);
    }
    let index = p["imageIndex"]
        .as_u64()
        .filter(|n| *n < MAX_IMAGES as u64)
        .ok_or(BAD)?;
    let source = images.get(index as usize).ok_or(unavailable)?;
    Ok(json!({"imageCount":images.len(),"chunkCount":1,"data":source}))
}

/// CLI 可使用未列入目录的自定义模型。只在模型明确声明不接受图片时禁用，目录缺省时沿用协议能力。
pub(super) fn supported(row: &Value) -> bool {
    row["inputModalities"]
        .as_array()
        .is_none_or(|a| a.iter().any(|m| m == "image"))
}

/// 模型目录缺失时仍可读取当前设置并校验图片能力。
pub(super) fn settings(settings: &Value, supports: bool) -> Value {
    let model = &settings["model"];
    let models = if model.is_string() {
        json!([{"id":model,"label":model,"defaultEffort":settings["effort"].as_str().unwrap_or(""),
            "efforts":[],"speeds":[],"supportsImages":supports}])
    } else {
        json!([])
    };
    json!({"settings":settings,"models":models})
}
