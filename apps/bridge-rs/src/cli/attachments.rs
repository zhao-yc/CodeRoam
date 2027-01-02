use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::io::Write;

const CHUNK: usize = 192 * 1024;
const MAX: usize = 20 * 1024 * 1024;
const INVALID: ReplyError = error("BAD_ATTACHMENTS", "请核对附件名称、大小和上传进度");
const UNAVAILABLE: ReplyError = error(
    "ATTACHMENT_UNAVAILABLE",
    "附件已过期或不属于本机当前聊天，请重新选择",
);
const EXT: &str = "pdf doc docx xls xlsx csv txt md json yaml yml xml log js mjs cjs ts tsx jsx uts uvue vue py java cs c cpp h hpp go rs sh ps1 sql html css scss less toml ini conf properties";

pub(super) struct Upload {
    device: String,
    name: String,
    size: usize,
    bytes: Vec<u8>,
    complete: bool,
}

fn valid_name(name: &str) -> bool {
    let Some((base, ext)) = name.rsplit_once('.') else {
        return false;
    };
    !base.is_empty()
        && name.encode_utf16().count() <= 180
        && !name
            .chars()
            .any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
        && EXT.split_whitespace().any(|v| v.eq_ignore_ascii_case(ext))
}

impl Conversation {
    /// 只在当前设备与会话的内存中暂存分片，按已收长度续传。中转不能指定本机文件路径。
    pub fn upload(&mut self, r: &RelayRequest) -> Result<Value> {
        let p = &r.params;
        let key = identifier(&p["uploadId"])
            .filter(|v| {
                (16..=80).contains(&v.len())
                    && v.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            })
            .ok_or(INVALID)?;
        if self
            .uploads
            .get(key)
            .is_some_and(|u| u.device != r.device_id)
        {
            return Err(UNAVAILABLE);
        }
        if r.method == "attachment.abort" {
            self.uploads.remove(key);
            return Ok(json!({"ok":true}));
        }
        if r.method == "attachment.begin" {
            let name = p["name"]
                .as_str()
                .filter(|v| valid_name(v))
                .ok_or(INVALID)?;
            let size = p["size"]
                .as_u64()
                .filter(|n| (1..=MAX as u64).contains(n))
                .ok_or(INVALID)? as usize;
            if let Some(old) = self.uploads.get(key) {
                if old.name != name || old.size != size {
                    return Err(INVALID);
                }
            } else {
                if self.uploads.len() >= 12
                    || self.uploads.values().map(|u| u.size).sum::<usize>() + size > 3 * MAX
                {
                    return Err(BUSY);
                }
                self.uploads.insert(
                    key.to_owned(),
                    Upload {
                        device: r.device_id.clone(),
                        name: name.to_owned(),
                        size,
                        bytes: vec![],
                        complete: false,
                    },
                );
            }
        }
        let u = self.uploads.get_mut(key).ok_or(UNAVAILABLE)?;
        if r.method == "attachment.chunk" {
            let index = p["index"]
                .as_u64()
                .filter(|i| *i < (MAX.div_ceil(CHUNK) as u64))
                .ok_or(INVALID)? as usize;
            let start = index * CHUNK;
            if start >= u.size || start > u.bytes.len() {
                return Err(INVALID);
            }
            let data = p["data"]
                .as_str()
                .filter(|v| v.len() <= CHUNK * 4 / 3)
                .ok_or(INVALID)?;
            let chunk = STANDARD.decode(data).map_err(|_| INVALID)?;
            if chunk.len() != (u.size - start).min(CHUNK) {
                return Err(INVALID);
            }
            if start == u.bytes.len() {
                u.bytes.extend_from_slice(&chunk);
            } else if u.bytes.get(start..start + chunk.len()) != Some(chunk.as_slice()) {
                return Err(INVALID);
            }
        }
        if r.method == "attachment.finish" {
            if u.bytes.len() != u.size {
                return Err(INVALID);
            }
            u.complete = true;
        }
        Ok(
            json!({"uploadId":key,"complete":u.complete,"received":u.bytes.len(),"nextChunk":u.bytes.len().div_ceil(CHUNK)}),
        )
    }

    pub fn selected(&self, device: &str, p: &Value) -> Result<Vec<Value>> {
        let Some(value) = p.get("attachments") else {
            return Ok(vec![]);
        };
        let list = value
            .as_array()
            .filter(|a| a.len() + p["images"].as_array().map_or(0, Vec::len) <= 3)
            .ok_or(INVALID)?;
        let mut seen = HashSet::new();
        let mut files = vec![];
        for v in list {
            let id = identifier(v).filter(|v| seen.insert(*v)).ok_or(INVALID)?;
            let u = self
                .uploads
                .get(id)
                .filter(|u| u.complete && u.device == device)
                .ok_or(UNAVAILABLE)?;
            files.push(json!({"id":id,"name":u.name,"size":u.size}));
        }
        Ok(files)
    }

    /// 确认发送时才生成独立的附件目录。禁止跟随链接或覆盖现有文件，保留文件便于恢复同一聊天。
    pub fn attach(&self, device: &str, p: &Value, params: &mut Value) -> Result<()> {
        let files = self.selected(device, p)?;
        if files.is_empty() {
            return Ok(());
        }
        let cwd = Path::new(self.state["cwd"].as_str().ok_or(INVALID)?);
        if !cwd.is_absolute() {
            return Err(INVALID);
        }
        let root = cwd
            .canonicalize()
            .map_err(|_| UNAVAILABLE)?
            .join(".codex-attachments");
        if let Err(e) = fs::create_dir(&root) {
            if e.kind() != io::ErrorKind::AlreadyExists {
                return Err(UNAVAILABLE);
            }
        }
        let meta = fs::symlink_metadata(&root).map_err(|_| UNAVAILABLE)?;
        if !meta.is_dir() || root.canonicalize().ok().as_ref() != Some(&root) {
            return Err(UNAVAILABLE);
        }
        let folder = root.join(Uuid::new_v4().to_string());
        fs::create_dir(&folder).map_err(|_| UNAVAILABLE)?;
        let mut lines = vec!["# 用户附带的文件".to_owned()];
        for (i, file) in files.iter().enumerate() {
            let u = &self.uploads[file["id"].as_str().ok_or(INVALID)?];
            let target = folder.join(format!("{}-{}", i + 1, u.name));
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            opts.open(&target)
                .and_then(|mut f| f.write_all(&u.bytes))
                .map_err(|_| UNAVAILABLE)?;
            lines.push(format!(
                "- {}",
                target
                    .strip_prefix(root.parent().ok_or(INVALID)?)
                    .map_err(|_| INVALID)?
                    .display()
            ));
        }
        let inputs = params["input"].as_array_mut().ok_or(BAD)?;
        if let Some(first) = inputs.first_mut().filter(|v| v["type"] == "text") {
            first["text"] = json!(format!(
                "{}\n\n{}",
                first["text"].as_str().ok_or(INVALID)?,
                lines.join("\n")
            ));
        } else {
            inputs.insert(0, json!({"type":"text","text":lines.join("\n")}));
        }
        Ok(())
    }
}
