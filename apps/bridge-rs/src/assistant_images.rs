use crate::relay::ReplyError;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    io::{Read, Seek, SeekFrom},
    path::{Component, Path, PathBuf},
    sync::LazyLock,
};

pub(crate) type Files = HashMap<String, Vec<PathBuf>>;
const CHUNK: usize = 1024 * 1024;
const LIMIT: u64 = 12 * 1024 * 1024;
const BAD: ReplyError = ReplyError {
    code: "BAD_PARAMS",
    message: "图片或分片编号无效",
};
const UNAVAILABLE: ReplyError = ReplyError {
    code: "IMAGE_UNAVAILABLE",
    message: "电脑上的原图不存在或无法预览",
};
const LARGE: ReplyError = ReplyError {
    code: "IMAGE_TOO_LARGE",
    message: "这张图片超过预览大小限制",
};

static MARKUP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?s)`{3,}.*?(?:`{3,}|\z)|~{3,}.*?(?:~{3,}|\z)|`+[^`\n]*`+|\\!|",
        r"!\[([^\]\n]*)\]\([ \t]*(?:<([^>\n]+)>|((?:[^()\n]|\([^()\n]*\))+))[ \t]*\)"
    ))
    .expect("本地图片匹配规则固定")
});

/// 快照只替换本地图片目标，保留表格管道、说明文字和换行。代码、外链和普通链接不取图。
pub(crate) fn extract(text: String) -> (String, Vec<PathBuf>) {
    if !text.contains("![") {
        return (text, Vec::new());
    }
    let mut files = Vec::new();
    let output = MARKUP.replace_all(&text, |m: &regex::Captures<'_>| {
        let Some(target) = m.get(2).or_else(|| m.get(3)) else {
            return m[0].to_owned();
        };
        let name = target.as_str().trim();
        let path = Path::new(name);
        if !path.is_absolute()
            || ["//", "\\\\", "/\\", "\\/"]
                .iter()
                .any(|p| name.starts_with(*p))
        {
            return m[0].to_owned();
        }
        let alt = &m[1];
        if files.len() >= 3 || mime(path).is_none() {
            return format!("[{alt} · 暂不支持预览]");
        }
        let index = files.len();
        files.push(path.to_owned());
        format!("![{alt}](coderoam-image:{index})")
    });
    (output.into_owned(), files)
}

fn mime(file: &Path) -> Option<&'static str> {
    match file.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => Some("png"),
        "jpg" | "jpeg" => Some("jpeg"),
        _ => None,
    }
}

/// 仅允许当前项目或本次聊天的可视化产物。规范化后重新核对目录，防止借链接跨目录读取。
fn permitted(path: &Path, home: &Path, cwd: &Path, thread: &str) -> bool {
    let Ok(real) = fs::canonicalize(path) else {
        return false;
    };
    for dir in ["visualizations", "generated_images"] {
        let root = home.join(dir);
        if let Ok(base) = fs::canonicalize(&root)
            && let Ok(relative) = real.strip_prefix(base)
        {
            return relative
                .parent()
                .is_some_and(|dir| dir.components().any(|c| c.as_os_str() == thread));
        }
        if path.starts_with(&root) {
            return false;
        }
    }
    cwd.is_absolute()
        && cwd.parent().is_some()
        && !path.components().any(|c| matches!(c, Component::ParentDir))
        && fs::canonicalize(cwd).is_ok_and(|dir| real.starts_with(dir))
}

/// 只读取当前分片对应的字节。首片包含 data URL 前缀，其余片按四字符对齐，拼接后仍为原图。
fn read(path: &Path, chunk: Option<usize>) -> Result<(usize, String), ReplyError> {
    let mime = mime(path).ok_or(UNAVAILABLE)?;
    if !fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
        return Err(UNAVAILABLE);
    }
    let mut file = fs::File::open(path).map_err(|_| UNAVAILABLE)?;
    let meta = file.metadata().map_err(|_| UNAVAILABLE)?;
    if !meta.is_file() {
        return Err(UNAVAILABLE);
    }
    if meta.len() > if chunk.is_some() { LIMIT } else { 320 * 1024 } {
        return Err(LARGE);
    }
    let len = meta.len() as usize;
    let mut header = [0u8; 24];
    let size = if mime == "png" { 24 } else { 4 };
    file.read_exact(&mut header[..size])
        .map_err(|_| UNAVAILABLE)?;
    if !(if mime == "png" {
        header.starts_with(b"\x89PNG\r\n\x1a\n")
    } else {
        header.starts_with(b"\xff\xd8\xff")
    }) {
        return Err(UNAVAILABLE);
    }
    let prefix = format!("data:image/{mime};base64,");
    let count = (prefix.len() + len.div_ceil(3) * 4).div_ceil(CHUNK);
    let index = chunk.unwrap_or(0);
    if index >= count {
        return Err(BAD);
    }
    let offset = |i: usize| (i * CHUNK).saturating_sub(prefix.len()) / 4 * 3;
    let start = offset(index);
    let end = if index + 1 == count {
        len
    } else {
        offset(index + 1)
    };
    let mut bytes = vec![0; end - start];
    file.seek(SeekFrom::Start(start as u64))
        .map_err(|_| UNAVAILABLE)?;
    file.read_exact(&mut bytes).map_err(|_| UNAVAILABLE)?;
    let mut data = if index == 0 { prefix } else { String::new() };
    STANDARD.encode_string(bytes, &mut data);
    Ok((count, data))
}

/// 文件集合来自同一实例已订阅会话的可见消息，手机无权指定路径或网址。
pub(crate) fn preview(
    files: &[PathBuf],
    home: &Path,
    state: &Value,
    p: &Value,
) -> Result<Value, ReplyError> {
    if !p.as_object().is_some_and(|o| {
        o.keys().all(|k| {
            matches!(
                k.as_str(),
                "threadId" | "messageId" | "imageIndex" | "chunkIndex"
            )
        })
    }) {
        return Err(BAD);
    }
    let thread = state["threadId"].as_str().ok_or(BAD)?;
    let cwd = Path::new(state["cwd"].as_str().unwrap_or(""));
    let load = |path: &Path, chunk| {
        if !permitted(path, home, cwd, thread) {
            return Err(UNAVAILABLE);
        }
        read(path, chunk)
    };
    if p.get("imageIndex").is_none() && p.get("chunkIndex").is_none() {
        let images = files
            .iter()
            .map(|f| load(f, None).map(|(_, data)| data))
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(json!({"images":images}));
    }
    let index = p["imageIndex"].as_u64().filter(|i| *i < 3).ok_or(BAD)?;
    let chunk = p["chunkIndex"].as_u64().filter(|i| *i <= 16).ok_or(BAD)?;
    let (count, data) = load(
        files.get(index as usize).ok_or(UNAVAILABLE)?,
        Some(chunk as usize),
    )?;
    Ok(json!({"imageCount":files.len(),"chunkCount":count,"data":data}))
}

#[cfg(all(test, any(windows, target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn assistant_table_keeps_positions_and_reads_only_the_current_thread() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("visualizations/2026/01/01/demo");
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join("sample (1).png");
        let mut data = vec![0; CHUNK + 57];
        data[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        fs::write(&file, &data).unwrap();
        let target = file.to_string_lossy().replace('\\', "/");
        let text = format!("| 甲 | 乙 |\n|---|---|\n|![图]({target})|![图](<{target}>)|");
        let state = json!({"id":"demo","turns":[{"items":[{"type":"agentMessage","id":"reply","text":text}]}]});
        let (mut snapshot, files) = crate::live_session::project_with_files(&state, |_| 0);
        assert_eq!(snapshot["messages"][0]["imageCount"], 2);
        assert_eq!(
            snapshot["messages"][0]["text"],
            "| 甲 | 乙 |\n|---|---|\n|![图](coderoam-image:0)|![图](coderoam-image:1)|"
        );
        let load = |state: &Value, p: Value| preview(&files["reply"], home.path(), state, &p);
        let chunk = |i| json!({"imageIndex":1,"chunkIndex":i});
        let first = load(&snapshot, chunk(0)).unwrap();
        assert_eq!(first["chunkCount"], 2);
        let second = load(&snapshot, chunk(1)).unwrap();
        assert_eq!(
            format!(
                "{}{}",
                first["data"].as_str().unwrap(),
                second["data"].as_str().unwrap()
            ),
            format!("data:image/png;base64,{}", STANDARD.encode(data))
        );
        assert_eq!(load(&snapshot, chunk(2)), Err(BAD));
        assert_eq!(load(&snapshot, json!({"path":"sample.png"})), Err(BAD));
        assert_eq!(load(&snapshot, json!({})), Err(LARGE));
        snapshot["threadId"] = json!("other");
        assert_eq!(load(&snapshot, chunk(0)), Err(UNAVAILABLE));
        for source in [
            format!("`![例]({target})`"),
            format!("~~~md\n![例]({target})\n~~~"),
            format!("\\![例]({target})"),
            "![图](https://example.com/a.png)".into(),
        ] {
            assert_eq!(extract(source.clone()), (source, vec![]));
        }
    }
}
