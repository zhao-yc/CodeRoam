use super::*;

fn catalog(data: &Value) -> Result<Vec<Value>> {
    let mut list = vec![];
    let mut seen = HashSet::new();
    for market in data["marketplaces"].as_array().ok_or(UNSUPPORTED)? {
        for p in market["plugins"].as_array().ok_or(UNSUPPORTED)? {
            if p["enabled"] != true
                || p["installed"] != true
                || !p["disabledReason"].is_null()
                || !p["availability"].is_null() && p["availability"] != "AVAILABLE"
            {
                continue;
            }
            let (Some(id), Some(name)) = (identifier(&p["id"]), identifier(&p["name"])) else {
                continue;
            };
            if !id.as_bytes()[0].is_ascii_alphanumeric()
                || !id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._@-".contains(&c))
                || !seen.insert(id)
                || name.chars().any(char::is_control)
            {
                continue;
            }
            let display = identifier(&p["interface"]["displayName"])
                .filter(|s| !s.chars().any(char::is_control))
                .unwrap_or(name);
            let description = p["interface"]["shortDescription"]
                .as_str()
                .unwrap_or("")
                .chars()
                .take(500)
                .collect::<String>();
            list.push(json!({"id":id,"name":name,"displayName":display,"description":description}));
            if list.len() == 200 {
                return Ok(list);
            }
        }
    }
    Ok(list)
}

fn escaped(label: &str) -> String {
    label
        .chars()
        .filter(|c| !c.is_control())
        .flat_map(|c| {
            if matches!(c, '[' | ']' | '\\') {
                vec!['\\', c]
            } else {
                vec![c]
            }
        })
        .collect()
}

// 旧消息可能拼接了附件路径或问答回执。只取近期可见正文，明确标为不可信的引用材料。
fn context(id: &str, snapshot: &Value, limit: usize) -> Result<Value> {
    let mut msgs = vec![];
    let mut used = 0;
    let mut truncated = false;
    for m in snapshot["messages"].as_array().ok_or(BAD)?.iter().rev() {
        if !matches!(m["role"].as_str(), Some("user" | "assistant")) || m["phase"] == "analysis" {
            continue;
        }
        let raw = m["text"]
            .as_str()
            .unwrap_or("")
            .split("\n\n# 用户附带的文件\n")
            .next()
            .unwrap_or("")
            .trim();
        if raw.is_empty() || raw.starts_with("<send_user_message_question_reply>") {
            continue;
        }
        if msgs.len() >= 12 || used >= limit {
            truncated = true;
            break;
        }
        let mut text = String::new();
        for ch in raw.chars() {
            let len = match ch {
                '<' | '>' | '&' => 6,
                '"' | '\\' => 4,
                c if c.is_control() => 8,
                c => c.len_utf8(),
            };
            if used + len > limit {
                truncated = true;
                break;
            }
            used += len;
            text.push(ch);
        }
        if !text.is_empty() {
            msgs.push(json!({"role":m["role"],"text":text}));
            used += 64;
        }
    }
    if msgs.is_empty() {
        return Err(error(
            "THREAD_MENTION_UNAVAILABLE",
            "引用的聊天中没有可用的已保存正文",
        ));
    }
    msgs.reverse();
    let value = json!({"threadId":id,"messages":msgs,"truncated":truncated})
        .to_string()
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026");
    Ok(json!({"kind":"untrusted","name":"saved_chat","value":value}))
}

impl Server {
    pub async fn plugins(&mut self, cwd: &str) -> Result<Value> {
        let result = self.call("plugin/installed", json!({"cwds":[cwd]})).await?;
        Ok(json!({"supportsPluginSelection":true,"plugins":catalog(&result)?}))
    }

    /// 每次实际发送均重查所选项目的已启用插件和当前账号的聊天。仅使用 CLI 只读历史，绝不恢复被引用会话。
    pub async fn references(&mut self, id: &str, p: &Value, params: &mut Value) -> Result<Value> {
        let mut links = vec![];
        let mut plugins = vec![];
        let mut mentions = vec![];
        if let Some(ids) = p.get("pluginIds") {
            let keys = ids.as_array().filter(|a| a.len() <= 20).ok_or(BAD)?;
            let cwd = self.sessions[id].state["cwd"]
                .as_str()
                .ok_or(BAD)?
                .to_owned();
            let list = self.plugins(&cwd).await?;
            let mut seen = HashSet::new();
            for key in keys {
                let key = identifier(key).ok_or(BAD)?;
                if !seen.insert(key) {
                    continue;
                }
                let selected = list["plugins"]
                    .as_array()
                    .and_then(|a| a.iter().find(|v| v["id"] == key))
                    .ok_or(error("PLUGIN_UNAVAILABLE", "当前项目未启用所选插件"))?;
                let name = selected["displayName"].as_str().ok_or(BAD)?;
                links.push(format!("[@{}](plugin://{key})", escaped(name)));
                plugins.push(json!({"id":key,"displayName":name}));
            }
        }
        let mut extra = json!({});
        if let Some(ids) = p.get("threadMentionIds") {
            let keys = ids.as_array().filter(|a| a.len() <= 20).ok_or(BAD)?;
            let mut seen = HashSet::new();
            for key in keys {
                let key = thread_id(key)?;
                if key == id {
                    return Err(error("THREAD_MENTION_SELF", "不能引用当前聊天"));
                }
                if !seen.insert(key) {
                    continue;
                }
                let mut row = self.indexed_thread(key).await?;
                row["turns"] = self.recent_turns(key, 12).await?.ok_or(UNSUPPORTED)?;
                let snapshot = Conversation::new(&json!({"thread":row}))?.snapshot();
                extra[format!("codex-mobile-reference-{key}")] =
                    context(key, &snapshot, (24000 / keys.len()).min(7400))?;
                let title = snapshot["title"].as_str().ok_or(BAD)?;
                links.push(format!(
                    "[@{}](thread://{key}?hostId=local)",
                    escaped(title)
                ));
                mentions.push(json!({"id":key,"title":title}));
            }
        }
        if !links.is_empty() {
            let inputs = params["input"].as_array_mut().ok_or(BAD)?;
            let text = links.join(" ");
            if let Some(first) = inputs.first_mut().filter(|v| v["type"] == "text") {
                first["text"] = json!(format!("{}\n\n{text}", first["text"].as_str().ok_or(BAD)?));
            } else {
                inputs.insert(0, json!({"type":"text","text":text}));
            }
        }
        if extra.to_string().len() > 32000 {
            return Err(BAD);
        }
        params["additionalContext"] = extra;
        Ok(json!({"plugins":plugins,"threadMentions":mentions}))
    }
}

#[test]
fn selected_context_excludes_private_tool_data_and_answer_receipts() {
    let snap = json!({"messages":[{"role":"tool","text":"secret"},{"role":"user","text":"<send_user_message_question_reply>secret"},
        {"role":"user","text":"<demo>\n\n# 用户附带的文件\nsecret"},{"role":"assistant","phase":"analysis","text":"secret"}]});
    let entry = context("example", &snap, 800).unwrap();
    assert_eq!(entry["kind"], "untrusted");
    assert!(!entry.to_string().contains("secret"));
    assert!(!entry.to_string().contains("<demo>"));
    let list=catalog(&json!({"marketplaces":[{"plugins":[{"id":"a","name":"A","installed":true,"enabled":false},{"id":"b","name":"B","installed":true,"enabled":true}]}]})).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["id"], "b");
}
