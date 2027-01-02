use super::*;

#[test]
fn stop_check_distinguishes_reads_from_writes() {
    for method in [
        "threads.list",
        "projects.list",
        "thread.history",
        "thread.watch",
        "thread.images",
        "thread.permissions.read",
        "ping",
    ] {
        assert!(matches!(work_kind(method), WorkKind::Query), "{method}");
    }
    for method in [
        "turn.send",
        "thread.create",
        "approval.reply",
        "thread.delete",
        "attachment.chunk",
        "thread.goal.update",
    ] {
        assert!(matches!(work_kind(method), WorkKind::Write), "{method}");
    }
}

/// 只供手工在线验收。使用已有登录和临时只读聊天，不读取历史，不批准工具请求。
#[cfg(any(windows, target_os = "macos"))]
#[tokio::test]
#[ignore = "需要本机官方 CLI、有效登录及在线模型，默认不消费额度"]
async fn online_ephemeral_reply() {
    let home = PathBuf::from(std::env::var_os("CODEX_HOME").expect("需要指定当前 Codex 目录"));
    let exe = PathBuf::from(std::env::var_os("CODEX_CLI_PATH").expect("需要指定官方 CLI 路径"));
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::start(&exe, &home).await.unwrap();
    let response=server.call("thread/start",json!({"cwd":dir.path(),"ephemeral":true,"sandbox":"read-only","approvalPolicy":"on-request"})).await.unwrap();
    let id = thread_id(&response["thread"]["id"]).unwrap().to_owned();
    let session = Conversation::new(&response).unwrap();
    assert!(response["thread"]["ephemeral"] == true && session.permissions["mode"] == "read-only");
    server.sessions.insert(id.clone(), session);
    let result=server.call("turn/start",json!({"threadId":id,"input":[{"type":"text","text":"仅回复 CodeRoam_OK，不访问文件、不执行命令、不使用工具。"}]})).await.unwrap();
    server
        .sessions
        .get_mut(&id)
        .unwrap()
        .upsert(&result["turn"], false)
        .unwrap();
    let mut delta = false;
    let mut retries = 0;
    timeout(Duration::from_secs(145), async {
        while server.sessions[&id].current().is_some() {
            let (source, frame) = server.receive().await;
            let f = frame.unwrap();
            assert!(f["id"].is_null(), "本次验收不接受工具操作");
            if f["params"]["threadId"] == id {
                delta |= f["method"] == "item/agentMessage/delta";
                if f["method"] == "error" && f["params"]["willRetry"] == true {
                    retries += 1;
                }
            }
            server.consume(source.as_deref(), &f).await.unwrap();
        }
    })
    .await
    .unwrap();
    let snap = server.sessions[&id].snapshot();
    server.close().await;
    println!("收到增量 {delta}，重连 {retries} 次");
    assert!(
        delta
            && snap["latestTurn"]["status"] == "completed"
            && snap["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["role"] == "assistant"
                    && m["text"]
                        .as_str()
                        .is_some_and(|s| s.contains("CodeRoam_OK")))
    );
}

fn fixture() -> Value {
    json!({"thread":{"id":Uuid::new_v4(),"cwd":"project","turns":[{"id":"t","status":"inProgress","items":[]}]},
        "sandbox":{"type":"readOnly","networkAccess":false},"approvalPolicy":"on-request","approvalsReviewer":"auto_review"})
}

#[test]
fn image_input_is_bounded_and_never_interprets_paths() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let mut buf = vec![0; 320 * 1024];
    buf[..4].copy_from_slice(&[255, 216, 255, 224]);
    let jpeg = |bytes: &[u8]| format!("data:image/jpeg;base64,{}", STANDARD.encode(bytes));
    let good = jpeg(&buf);
    let p = json!({"text":"","images":[good]});
    assert_eq!(images::input(&p, true).unwrap()[0]["type"], "image");
    assert!(images::input(&p, false).is_err());
    assert!(!images::supported(&json!({"inputModalities":["text"]})));
    assert!(images::supported(
        &json!({"inputModalities":["text","image"]})
    ));
    buf.push(0);
    for bad in [
        json!(null),
        json!("file.png"),
        json!(["https://example.com/a.png"]),
        json!([{"type":"localImage","path":"a.png"}]),
        json!([jpeg(&buf)]),
        json!(["data:image/png;base64,/9j/4A=="]),
        json!(["data:image/jpeg;base64,/9j/4B=="]),
        json!(vec!["data:image/jpeg;base64,/9j/4A=="; 4]),
    ] {
        assert!(images::input(&json!({"text":"测试","images":bad}), true).is_err());
    }
    assert!(images::input(&json!({"text":"  ","images":[]}), true).is_err());
}

#[test]
fn image_only_turn_survives_completion_without_leaking_inline_data() {
    let mut c = Conversation::new(&fixture()).unwrap();
    let src = "data:image/jpeg;base64,/9j/4A==";
    let item = json!({"type":"userMessage","id":"photo","content":[
        {"type":"localImage","path":"private.jpg"},{"type":"image","url":"https://example.com/image"},
        {"type":"image","url":src}]});
    c.notify("item/completed", &json!({"turnId":"t","item":item}))
        .unwrap();
    c.notify(
        "turn/completed",
        &json!({"turn":{"id":"t","status":"completed","items":[]}}),
    )
    .unwrap();
    let snapshot = c.snapshot();
    assert_eq!(snapshot["messages"][0]["imageCount"], 1);
    assert_eq!(snapshot["messages"][0]["text"], "");
    assert!(!snapshot.to_string().contains(src));
    assert!(!snapshot.to_string().contains("private.jpg"));
    let mut p = json!({"messageId":"photo","imageIndex":0,"chunkIndex":0});
    assert_eq!(images::preview(&c, &p).unwrap()["data"], src);
    p["chunkIndex"] = json!(1);
    assert_eq!(images::preview(&c, &p), Err(BAD));
}

#[test]
fn long_turn_keeps_prompt_images_and_both_reports_on_read_and_live_updates() {
    let src = "data:image/jpeg;base64,/9j/4A==";
    let mut items = vec![json!({"type":"userMessage","id":"prompt","content":[
        {"type":"text","text":"查看示例"},{"type":"image","url":src}]})];
    let reply = |id: &str| json!({"type":"agentMessage","id":id,"phase":"final_answer","text":id});
    items.push(json!({"id":"edit","type":"fileChange","status":"completed",
        "changes":[{"path":"example.txt","diff":"hello\n","kind":{"type":"add"}}]}));
    for n in 0..120 {
        if n == 60 {
            items.push(reply("first"));
        }
        items.push(json!({"id":format!("cmd{n}"),"type":"commandExecution","status":"completed"}));
    }
    items.push(reply("last"));
    let mut r = fixture();
    let mut live = Conversation::new(&r).unwrap();
    for item in &items {
        live.notify("item/completed", &json!({"turnId":"t","item":item}))
            .unwrap();
    }
    live.notify(
        "turn/completed",
        &json!({"turn":{"id":"t","status":"completed","items":[]}}),
    )
    .unwrap();
    r["thread"]["turns"][0] = json!({"id":"t","status":"completed","items":items});
    let history = Conversation::new(&r).unwrap();
    for c in [&live, &history] {
        let snap = c.snapshot();
        let rows = snap["messages"].as_array().unwrap();
        assert_eq!(rows.len(), 100);
        assert_eq!(rows[0]["text"], "查看示例");
        assert_eq!(rows[0]["imageCount"], 1);
        assert!(!snap.to_string().contains(src));
        assert_eq!(
            images::preview(c, &json!({"messageId":"prompt"})).unwrap()["images"][0],
            src
        );
        let ids: Vec<_> = rows
            .iter()
            .filter(|m| m["role"] != "tool")
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["prompt", "first", "last"]);
        assert_eq!(
            c.report(&json!({"reportId":"first"})).unwrap()["report"]["fileCount"],
            1
        );
        assert!(c.report(&json!({"reportId":"last"})).unwrap()["report"].is_null());
    }
}

#[test]
fn progress_cannot_spend_the_prompt_or_final_reply_budget() {
    for length in [1, 2000] {
        let mut r = fixture();
        let items = r["thread"]["turns"][0]["items"].as_array_mut().unwrap();
        items.push(
            json!({"id":"ask","type":"userMessage","content":[{"type":"text","text":"开始"}]}),
        );
        items.push(
            json!({"id":"first","type":"agentMessage","phase":"final_answer","text":"首次回复"}),
        );
        for n in 0..115 {
            items.push(json!({"id":format!("step{n}"),"type":"agentMessage","phase":"commentary","text":"进".repeat(length)}));
        }
        items.push(json!({"id":"more","type":"userMessage","content":[{"type":"image","url":"data:image/jpeg;base64,/9j/4A=="}]}));
        let snap = Conversation::new(&r).unwrap().snapshot();
        let rows = snap["messages"].as_array().unwrap();
        assert_eq!(rows[0]["id"], "ask");
        assert_eq!(rows[1]["id"], "first");
        assert_eq!(rows[rows.len() - 2]["id"], "step114");
        assert_eq!(rows.last().unwrap()["imageCount"], 1);
        assert!(rows.len() <= 80);
        assert!(
            rows.iter()
                .map(|m| m["text"].as_str().unwrap().chars().count())
                .sum::<usize>()
                <= 120000
        );
    }
}

#[test]
fn missing_file_changes_still_block_incomplete_reports() {
    let mut r = fixture();
    let items = r["thread"]["turns"][0]["items"].as_array_mut().unwrap();
    for n in 0..101 {
        items.push(
            json!({"id":format!("file{n}"),"type":"fileChange","status":"completed","changes":[]}),
        );
    }
    items.push(json!({"id":"final","type":"agentMessage","phase":"final_answer","text":"结束"}));
    let c = Conversation::new(&r).unwrap();
    assert_eq!(
        c.report(&json!({"reportId":"final"})).unwrap_err().code,
        "REPORT_INCOMPLETE"
    );
}

#[test]
fn restricted_permissions_preserve_reviewer() {
    let mut r = fixture();
    let preset = Conversation::new(&r).unwrap().permissions;
    assert_eq!(preset["mode"], "read-only");
    r["approvalsReviewer"] = json!("user");
    assert_ne!(
        preset["revision"],
        Conversation::new(&r).unwrap().permissions["revision"]
    );
    for (key, value) in [
        ("sandbox", json!({"type":"dangerFullAccess"})),
        ("sandbox", json!({"type":"readOnly","networkAccess":true})),
        ("approvalPolicy", json!("never")),
        ("approvalsReviewer", json!("unknown")),
        ("activePermissionProfile", json!({"id":":workspace"})),
    ] {
        let mut r = fixture();
        r[key] = value;
        assert_eq!(Conversation::new(&r).unwrap().permissions["mode"], "custom");
    }
}

#[test]
fn terminal_notification_does_not_reopen_or_expose_output() {
    let mut c = Conversation::new(&fixture()).unwrap();
    c.notify(
        "item/agentMessage/delta",
        &json!({"turnId":"t","itemId":"i","delta":"部分回复"}),
    )
    .unwrap();
    c.notify("turn/completed",&json!({"turn":{"id":"t","status":"interrupted","items":[{"type":"commandExecution","id":"cmd","text":"私有输出"}]}})).unwrap();
    c.upsert(&json!({"id":"t","status":"inProgress","items":[]}), false)
        .unwrap();
    let v = c.snapshot();
    assert_eq!(v["messages"][0]["text"], "部分回复");
    assert_eq!(v["turns"][0]["status"], "interrupted");
    assert_eq!(v["activeTurnId"], "");
    assert!(!v.to_string().contains("私有输出"));
}

#[test]
fn approvals_are_bound_to_current_turn_and_original_request() {
    let mut c = Conversation::new(&fixture()).unwrap();
    let mut f = json!({"id":7,"method":"item/commandExecution/requestApproval","params":{"turnId":"stale","command":"echo ok","availableDecisions":["accept","cancel"]}});
    assert!(!c.approval(&f));
    f["params"]["turnId"] = json!("t");
    f["params"]["grantRoot"] = json!("project");
    assert!(!c.approval(&f));
    f["params"]["grantRoot"] = Value::Null;
    assert!(c.approval(&f));
    assert!(!c.approval(&f));
    let card = &c.snapshot()["approvals"][0];
    assert_ne!(card["id"], "7");
    assert!(card["detail"].as_str().unwrap().contains("echo ok"));
    c.notify("serverRequest/resolved", &json!({"requestId":"7"}))
        .unwrap();
    assert_eq!(c.approvals.len(), 1);
    c.notify("serverRequest/resolved", &json!({"requestId":7}))
        .unwrap();
    assert!(c.approvals.is_empty());
}

#[test]
fn duplicate_home_rejected_only_when_enabled() {
    let home = std::env::current_dir().unwrap();
    let mut cfg:PairedConfig=serde_json::from_value(json!({"relayUrl":"ws://127.0.0.1","hostId":"test","token":"fixture","cliHomes":[home],"multiInstance":false})).unwrap();
    assert_eq!(config::homes(&cfg, &home).unwrap().len(), 1);
    cfg.multi_instance = Some(true);
    assert!(config::homes(&cfg, &home).is_err());
}

#[test]
fn file_reports_split_final_answers_and_only_return_requested_diff() {
    let mut r = fixture();
    let edit = |id: &str, path: &str| json!({"id":id,"type":"fileChange","status":"completed","changes":[{"path":path,"diff":"added-line\n","kind":{"type":"add"}}]});
    let reply =
        |id: &str| json!({"id":id,"type":"agentMessage","phase":"final_answer","text":"完成"});
    r["thread"]["turns"][0]["items"] = json!([
        edit("a", "a.txt"),
        reply("first"),
        edit("b", "b.txt"),
        reply("second")
    ]);
    let c = Conversation::new(&r).unwrap();
    let snap = c.snapshot();
    assert_eq!(snap["messages"][0]["role"], "tool");
    assert!(!snap.to_string().contains("added-line"));
    let report = c.report(&json!({"reportId":"second"})).unwrap();
    assert_eq!(report["report"]["fileCount"], 1);
    assert_eq!(report["report"]["additions"], 1);
    let f = &report["report"]["files"][0];
    assert!(f["path"].as_str().unwrap().ends_with("b.txt"));
    assert!(f.get("diffs").is_none());
    assert!(
        c.report(&json!({"reportId":"second","fileId":"a.txt"}))
            .is_err()
    );
    let file = c
        .report(&json!({"reportId":"second","fileId":f["id"]}))
        .unwrap();
    assert!(file["file"]["diffs"].to_string().contains("added-line"));
}

#[test]
fn questions_require_one_answer_per_id_and_the_original_turn() {
    let mut c = Conversation::new(&fixture()).unwrap();
    let mut request = json!({"method":"item/tool/requestUserInput","id":1,"params":{"turnId":"t","questions":[
        {"id":"q1","question":"第一题","options":[{"label":"甲"}]},{"id":"q2","question":"第二题","options":null}]}});
    assert!(c.question(&request));
    assert!(!c.question(&request));
    let id = c.snapshot()["questionGroups"][0]["id"].clone();
    let mut p = json!({"turnId":"t","questionGroupId":id,"answers":[{"questionId":"q1","text":"乙"},{"questionId":"q2","text":"自由内容"}]});
    assert!(c.answer(&p).is_err());
    p["answers"][0]["text"] = json!("甲");
    assert_eq!(
        c.answer(&p).unwrap()["result"]["answers"]["q1"]["answers"][0],
        "甲"
    );
    assert!(c.answer(&p).is_err());
    request["id"] = json!(2);
    request["params"]["questions"][0]["isSecret"] = json!(true);
    assert!(!c.question(&request));
}

#[test]
fn idle_writer_detaches_without_losing_subscribers_or_claiming_an_external_lock() {
    let mut s = Conversation::new(&fixture()).unwrap();
    s.devices.insert("phone".into());
    s.touched -= Duration::from_secs(10);
    assert!(!s.ready_to_release());
    s.state["turns"][0]["status"] = json!("completed");
    s.goal = Some(json!({"status":"active"}));
    assert!(!s.ready_to_release());
    s.goal = None;
    s.needs_guard = true;
    assert!(!s.ready_to_release());
    s.needs_guard = false;
    assert!(s.ready_to_release());
    s.detach();
    assert!(!s.read_only() && !s.ready_to_release());
    assert!(s.devices.contains("phone"));
    assert_ne!(s.snapshot()["readOnly"], true);
    s.lost_writer();
    let paused = s.snapshot();
    assert_eq!(paused["readOnly"], true);
    assert_eq!(paused["syncPaused"], true);
}
