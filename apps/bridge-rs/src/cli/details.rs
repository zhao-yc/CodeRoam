use super::*;
use crate::file_report::{DiffBatch, MAX_INPUT_BYTES, summarize_diffs};
use sha2::{Digest, Sha256};

const INCOMPLETE: ReplyError = error(
    "REPORT_INCOMPLETE",
    "本次文件变更记录不完整，无法生成准确汇总",
);
const LARGE: ReplyError = error("REPORT_TOO_LARGE", "文件变更超出单次查看上限");

/// 工具记录只保留展示所需的结构化字段。命令输出、环境、内部参数均不进入手机快照。
pub(super) fn item(raw: &Value) -> Option<Value> {
    let id = identifier(&raw["id"])?;
    let status = identifier(&raw["status"])?;
    let mut row = json!({"id":id,"type":raw["type"],"status":status});
    match raw["type"].as_str()? {
        "commandExecution" => {
            row["exitCode"] = json!(raw["exitCode"].as_i64());
            row["durationMs"] = json!(raw["durationMs"].as_u64());
        }
        "fileChange" => {
            let changes = raw["changes"].as_array()?;
            let size = raw["changes"].to_string().len();
            row["count"] = json!(changes.len());
            if status == "completed" && changes.len() <= 500 && size <= MAX_INPUT_BYTES {
                row["reportBytes"] = json!(size);
                row["changes"]=json!(changes.iter().map(|c|json!({"path":c["path"],"diff":c["diff"],
                    "kind":{"type":c["kind"]["type"],"move_path":c["kind"].get("move_path").unwrap_or(&c["kind"]["movePath"])}})).collect::<Vec<_>>());
            }
        }
        _ => return None,
    }
    Some(row)
}

fn tool_message(item: &Value, turn: &Value) -> Option<Value> {
    let title = match item["type"].as_str()? {
        "fileChange" => format!("变更 {} 个文件", item["count"]),
        "commandExecution" => "执行命令".to_owned(),
        _ => return None,
    };
    Some(
        json!({"id":item["id"],"role":"tool","kind":item["type"],"turnId":turn["turnId"],"status":item["status"],
        "text":"","summary":title,"detailRevision":item["status"]}),
    )
}

impl Conversation {
    /// 按官方条目顺序合并工具摘要。广播中不包含差异正文，查看单个文件时再按报告编号返回。
    pub fn timeline(&self, v: &mut Value) {
        let mut rows: HashMap<String, Value> = v["messages"]
            .take()
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| Some((identifier(&m["id"])?.to_owned(), m.clone())))
            .collect();
        let mut output = vec![];
        let mut tools = 0;
        for turn in self.state["turns"].as_array().into_iter().flatten().rev() {
            for item in turn["items"].as_array().into_iter().flatten().rev() {
                let Some(id) = identifier(&item["id"]) else {
                    continue;
                };
                if let Some(m) = rows.remove(id) {
                    output.push(m);
                } else if tools < 200 {
                    if let Some(m) = tool_message(item, turn) {
                        tools += 1;
                        output.push(m);
                    }
                }
            }
        }
        output.reverse();
        v["messages"] = Value::Array(output);
        v["supportsFileReports"] = json!(true);
    }

    pub fn detail(&self, p: &Value) -> Result<Value> {
        let id = identifier(&p["executionMessageId"]).ok_or(BAD)?;
        for turn in self.state["turns"].as_array().ok_or(BAD)? {
            for item in turn["items"]
                .as_array()
                .ok_or(BAD)?
                .iter()
                .filter(|v| v["id"] == id)
            {
                let mut m = tool_message(item, turn).ok_or(MISSING)?;
                let status = match item["status"].as_str() {
                    Some("completed") => "已完成",
                    Some("inProgress") => "执行中",
                    Some("declined") => "已拒绝",
                    _ => "未完成",
                };
                let mut lines = vec![format!(
                    "{} · {status}",
                    m["summary"].as_str().unwrap_or("")
                )];
                if let Some(code) = item["exitCode"].as_i64() {
                    lines.push(format!("退出码 {code}"));
                }
                if let Some(ms) = item["durationMs"].as_u64() {
                    lines.push(format!("用时 {ms} 毫秒"));
                }
                for row in item["changes"].as_array().into_iter().flatten().take(100) {
                    if let Some(path) = row["path"].as_str() {
                        lines.push(path.chars().take(260).collect());
                    }
                }
                m["text"] = json!(lines.join("\n"));
                return Ok(json!({"threadId":self.state["id"],"message":m}));
            }
        }
        Err(MISSING)
    }

    /// 只汇总当前轮上一个最终回答之后成功完成的修改。不能按手机传来的路径读取文件。
    pub fn report(&self, p: &Value) -> Result<Value> {
        let id = identifier(&p["reportId"]).ok_or(BAD)?;
        for turn in self.state["turns"].as_array().ok_or(BAD)? {
            let items = turn["items"].as_array().ok_or(BAD)?;
            let final_reply =
                |v: &Value| v["type"] == "agentMessage" && v["phase"] == "final_answer";
            let Some(end) = items.iter().position(|v| v["id"] == id && final_reply(v)) else {
                continue;
            };
            let start = items[..end]
                .iter()
                .rposition(final_reply)
                .map_or(0, |n| n + 1);
            if start == 0 && turn["truncated"] == true {
                return Err(INCOMPLETE);
            }
            let mut bytes = 0;
            let mut batches = Vec::new();
            for row in items[start..end]
                .iter()
                .filter(|i| i["type"] == "fileChange" && i["status"] == "completed")
            {
                let changes = row.get("changes").ok_or(INCOMPLETE)?;
                bytes += changes.to_string().len();
                if bytes > MAX_INPUT_BYTES {
                    return Err(LARGE);
                }
                let batch = DiffBatch {
                    cwd: self.state["cwd"].as_str().map(str::to_owned),
                    changes: serde_json::from_value(changes.clone()).map_err(|_| INCOMPLETE)?,
                };
                if !batch.changes.is_empty() {
                    batches.push(batch);
                }
            }
            if batches.is_empty() {
                return Ok(json!({"report":null}));
            }
            let revision = format!(
                "{:x}",
                Sha256::digest(serde_json::to_vec(&batches).map_err(|_| BAD)?)
            );
            let report = summarize_diffs(&batches).map_err(|_| INCOMPLETE)?;
            if report.files.len() > 500 {
                return Err(LARGE);
            }
            let mut files = vec![];
            for file in report.files {
                let key = format!("{:x}", Sha256::digest(file.path.as_bytes()))[..24].to_owned();
                let mut entry = json!({"id":key,"path":file.path,"kind":file.kind,"additions":file.additions,"deletions":file.deletions,"binary":file.binary});
                if p["fileId"] == key {
                    entry["diffs"] = json!(file.diffs);
                    if entry.to_string().len() > 1_600_000 {
                        return Err(LARGE);
                    }
                    return Ok(json!({"reportId":id,"revision":revision,"file":entry}));
                }
                files.push(entry);
            }
            if p.get("fileId").is_some() {
                return Err(error("FILE_NOT_FOUND", "这份报告中没有这个文件"));
            }
            return Ok(
                json!({"report":{"reportId":id,"revision":revision,"additions":report.additions,"deletions":report.deletions,"files":files,"fileCount":files.len()}}),
            );
        }
        Err(error("REPORT_NOT_FOUND", "未找到对应的文件报告"))
    }

    pub fn notifications(&self) -> Value {
        let latest = self.state["turns"].as_array().and_then(|a| a.last());
        let mut pending = vec![];
        for (id, a) in &self.approvals {
            pending.push(json!({"kind":"approval","id":id,"turnId":a.turn}));
        }
        for (id, q) in &self.questions {
            pending.push(json!({"kind":"question","id":id,"turnId":q.group["turnId"]}));
        }
        pending.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        json!({"latestTurnId":latest.and_then(|t|t["turnId"].as_str()).unwrap_or(""),
            "latestTurnStatus":latest.and_then(|t|t["status"].as_str()).unwrap_or(""),"pending":pending})
    }
}
