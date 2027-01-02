use super::*;

pub(super) struct Question {
    pub raw: Value,
    pub group: Value,
    pub sent: bool,
}

impl Conversation {
    /// 仅接本 CLI 的原生问题。临时编号用于隔离不同实例、轮次和重连前的请求。
    pub fn question(&mut self, f: &Value) -> bool {
        if f["method"] != "item/tool/requestUserInput"
            || self.questions.len() >= 8
            || !(f["id"].is_i64() || identifier(&f["id"]).is_some())
            || self.questions.values().any(|q| q.raw == f["id"])
        {
            return false;
        }
        let p = &f["params"];
        if self.current().is_none() || self.current() != p["turnId"].as_str() {
            return false;
        }
        let Some(items) = p["questions"]
            .as_array()
            .filter(|a| (1..=16).contains(&a.len()))
        else {
            return false;
        };
        let mut seen = HashSet::new();
        let mut questions = vec![];
        for row in items {
            let Some(id) = identifier(&row["id"]).filter(|k| seen.insert(*k)) else {
                return false;
            };
            let Some(title) = row["question"]
                .as_str()
                .filter(|t| !t.is_empty() && t.len() <= 16000)
            else {
                return false;
            };
            // 不将保密问题经中转转发，拒绝无法无损表示的内容。
            if row["isSecret"] == true || row["multiSelect"] == true {
                return false;
            }
            let mut options = vec![];
            if !row["options"].is_null() {
                let Some(list) = row["options"].as_array().filter(|a| a.len() <= 32) else {
                    return false;
                };
                for opt in list {
                    let Some(label) = identifier(&opt["label"]) else {
                        return false;
                    };
                    options.push(json!({"label":label,"description":opt["description"].as_str().unwrap_or("")}));
                }
            }
            questions.push(json!({"id":id,"header":row["header"].as_str().unwrap_or(""),"title":title,
                "isOther":row["isOther"]==true||options.is_empty(),"isSecret":false,"options":options,"answer":""}));
        }
        let key = Uuid::new_v4().to_string();
        let group = json!({"id":key,"kind":"native","state":"pending","turnId":p["turnId"],"questions":questions});
        self.questions.insert(
            key,
            Question {
                raw: f["id"].clone(),
                group,
                sent: false,
            },
        );
        self.dirty = true;
        true
    }

    /// 按题号逐项核对，拒绝漏答、重复题号、越界选项和旧回合的答复。
    pub fn answer(&mut self, p: &Value) -> Result<Value> {
        let stale = error("STALE_QUESTION", "问题已处理或不属于当前回合");
        if self.current().is_none() || self.current() != p["turnId"].as_str() {
            return Err(stale);
        }
        let q = self
            .questions
            .get_mut(identifier(&p["questionGroupId"]).ok_or(BAD)?)
            .filter(|q| !q.sent && q.group["turnId"] == p["turnId"])
            .ok_or(stale)?;
        let rows = q.group["questions"].as_array().ok_or(BAD)?;
        let input = p["answers"]
            .as_array()
            .filter(|v| v.len() == rows.len())
            .ok_or(BAD)?;
        let mut answers = json!({});
        for row in rows {
            let id = identifier(&row["id"]).ok_or(BAD)?;
            let a = input.iter().find(|v| v["questionId"] == id).ok_or(BAD)?;
            let text = a["text"]
                .as_str()
                .filter(|v| !v.trim().is_empty() && v.encode_utf16().count() <= 4000)
                .ok_or(BAD)?;
            if row["isOther"] != true
                && !row["options"]
                    .as_array()
                    .is_some_and(|opts| opts.iter().any(|o| o["label"] == text))
            {
                return Err(BAD);
            }
            answers[id] = json!({"answers":[text]});
        }
        q.sent = true;
        Ok(json!({"id":q.raw,"result":{"answers":answers}}))
    }
}
