use coderoam_bridge::journal::{CommandError, Journal, JournalError, PriorResult, Reservation};
use serde_json::json;
use std::{env, path::PathBuf};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let directory = PathBuf::from(env::args_os().nth(1).expect("缺少隔离账本目录"));
    assert!(
        directory
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("coderoam-ledger-fixture-"))
    );
    let mut journal = Journal::open(&directory).await.expect("隔离账本打开失败");
    let input = json!({ "threadId": "synthetic-thread", "text": "合成正文" });
    let device = "synthetic-phone";
    let method = "turn.send";

    assert_eq!(
        journal.reserve(device, "old-done", method, &input).unwrap(),
        Reservation::Replay(PriorResult::Success(json!({"source": "old"}))),
    );
    assert_eq!(
        journal
            .reserve(device, "old-pending", method, &input)
            .unwrap_err(),
        JournalError::OutcomeUnknown,
    );
    assert_eq!(
        journal
            .reserve(device, "old-done", method, &json!({"text": "不同操作"}))
            .unwrap_err(),
        JournalError::RequestIdReused,
    );
    let Reservation::Proceed(permit) = journal.reserve(device, "new-done", method, &input).unwrap()
    else {
        panic!("预期首次申请成功")
    };
    journal
        .complete(permit, json!({ "source": "new" }))
        .unwrap();

    let Reservation::Proceed(permit) = journal
        .reserve(device, "new-unknown", method, &input)
        .unwrap()
    else {
        panic!("预期首次申请成功")
    };
    journal
        .checkpoint(&permit, json!({"threadId": "created-fixture"}))
        .unwrap();
    journal
        .fail(
            permit,
            CommandError {
                code: "IPC_TIMEOUT".into(),
                message: "合成超时".into(),
                outcome_unknown: true,
            },
        )
        .unwrap();
}
