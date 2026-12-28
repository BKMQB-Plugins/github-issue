//! In-memory host queries for the draft state machine.
use super::*;
use std::cell::{Cell, RefCell};
thread_local! {
    static NOW:Cell<i64>=const{Cell::new(10)};
    static TEXT:RefCell<String>=const{RefCell::new(String::new())};
    static STATE:RefCell<Option<StateEntry>>=const{RefCell::new(None)};
}
pub fn invocation_time_ms() -> i64 {
    NOW.get()
}
pub fn command_prefix() -> String {
    "/".into()
}
pub fn command_context() -> Option<types::CommandContext> {
    TEXT.with_borrow(|text| {
        let (name, args) = text
            .strip_prefix('/')?
            .split_once(' ')
            .unwrap_or((&text[1..], ""));
        Some(types::CommandContext {
            prefix: "/".into(),
            name: name.into(),
            arguments: args.into(),
        })
    })
}
pub fn state_get(key: &str) -> Result<Option<types::StateValue>, types::HostError> {
    Ok(STATE.with_borrow(|s| {
        s.as_ref()
            .filter(|v| v.key == key)
            .map(|v| types::StateValue {
                value: v.value.clone(),
                revision: v.revision,
            })
    }))
}
pub fn state_scan(_: &str, _: u32) -> Result<Vec<StateEntry>, types::HostError> {
    Ok(STATE.with_borrow(|s| s.clone().into_iter().collect()))
}
fn event(text: &str, raw: Option<&str>) -> EventEnvelope {
    EventEnvelope {
        protocol_version: "1.9.0".into(),
        event_id: text.into(),
        delivery_id: String::new(),
        invocation_id: String::new(),
        occurred_at_ms: None,
        received_at_ms: NOW.get(),
        adapter_id: "qq".into(),
        event_type: "message.created".into(),
        trace_id: None,
        payload: EventPayload::MessageCreated(types::MessageCreated {
            message_id: text.into(),
            target: MessageTarget::Private("p".into()),
            sender: types::Sender {
                id: "s".into(),
                display_name: None,
            },
            text: text.into(),
            segments: vec![],
            reply_to: None,
        }),
        extensions: raw
            .into_iter()
            .map(|s| types::ExtensionPayload {
                namespace: "qq.official.raw".into(),
                schema_version: "1.0".into(),
                content_type: "application/json".into(),
                data: s.as_bytes().to_vec(),
            })
            .collect(),
    }
}
fn send(text: &str, raw: Option<&str>) -> transfer_handler::Output {
    TEXT.replace(text.into());
    let e = event(text, raw);
    let EventPayload::MessageCreated(ref m) = e.payload else {
        unreachable!()
    };
    let out = dispatch(&e, m).unwrap().unwrap();
    apply(&out);
    if let Some(c) = out.commands.first() {
        if c.command_id.starts_with("draft-") {
            let mut result = ActionCompleted {
                source_event_id: text.into(),
                source_invocation_id: "i".into(),
                command_id: c.command_id.clone(),
                kind: "schedule.create".into(),
                status: ActionStatus::Denied,
                retryable: false,
                result_data: None,
                error_code: None,
                error_message: None,
            };
            let failed = receipt("f", &result).unwrap();
            assert!(matches!(failed.state_ops.as_slice(), [StateOp::Delete(_)]));
            result.status = ActionStatus::Succeeded;
            let ack = receipt("a", &result).unwrap();
            result.kind = "message.reply".into();
            result.command_id = ack.commands[0].command_id.clone();
            apply(&receipt("b", &result).unwrap());
        }
    }
    out
}
fn apply(out: &transfer_handler::Output) {
    for op in &out.state_ops {
        STATE.with_borrow_mut(|s| {
            let rev = s.as_ref().map(|v| v.revision);
            match op {
                StateOp::Put(p) => {
                    assert_eq!(p.expected_revision, rev);
                    *s = Some(StateEntry {
                        key: p.key.clone(),
                        value: p.value.clone(),
                        revision: rev.unwrap_or_default() + 1,
                    });
                }
                StateOp::Delete(d) => {
                    assert_eq!(d.expected_revision, rev);
                    assert_eq!(d.key, s.take().unwrap().key);
                }
            }
        });
    }
}
#[test]
fn preview_cancel_expire_and_mixed_terminators() {
    use transfer_handler::TransferPayload::Core;
    let open = "/comment TEST 1 <<EOF";
    let first = send(open, None);
    let Core(CommandPayload::ScheduleCreate(task)) = &first.commands[0].payload else {
        panic!()
    };
    send("body", None);
    for raw in [
        "bad",
        "{}",
        r#"{"d":null}"#,
        r#"{"d":{"message_type":103}}"#,
        r#"{"d":{"msg_elements":[{"message_type":103,"attachments":[{}]}]}}"#,
        r#"{"d":{"attachments":[{}]}}"#,
        r#"{"d":{"attachments":{}}}"#,
        r#"{"d":{"message_type":"103"}}"#,
        r#"{"d":{"message_type":103,"msg_elements":[{"attachments":{}}]}}"#,
        r#"{"d":{"attachments":[{"content_type":"image/png","url":"valid"},{"content_type":[]}]}}"#,
    ] {
        let mixed = send("EOF", Some(raw));
        assert!(mixed.state_ops.is_empty());
    }
    let out = send("EOF", Some(r#"{"d":{"message_type":0}}"#));
    assert!(
        matches!(&out.commands[0].payload,Core(CommandPayload::MessageReply(r)) if r.content.contains("body"))
    );
    assert!(
        matches!(&out.commands[1].payload,Core(CommandPayload::ScheduleCancel(c)) if c.task_id==task.task_id)
    );
    assert!(STATE.with_borrow(Option::is_none));
    NOW.set(100);
    send(open, None);
    let expired = cleanup(&types::ScheduleTriggered {
        task_id: task.task_id.clone(),
        scheduled_at_ms: task.run_at_ms,
        payload: task.payload.clone(),
    })
    .unwrap();
    assert!(expired.state_ops.is_empty());
    send("/cancel", None);
    assert!(STATE.with_borrow(Option::is_none));
    NOW.set(200);
    send(open, None);
    NOW.set(200 + TTL);
    assert!(send("EOF", None).commands.is_empty());
    assert!(STATE.with_borrow(Option::is_none));
}
#[test]
fn malformed_header_never_publishes_and_shell_body_is_ordinary_text() {
    assert!(
        send("/issue TEST title <<EOF\nnotes", None)
            .state_ops
            .is_empty()
    );
    for invalid in [
        "/issue TEST title\n<<EOF",
        "/comment TEST 2\n<<EOF",
        "/comment TEST 2 <<EOF first line",
        "/comment TEST 42 <<EOF <<EOF",
        "/comment TEST 42\n<<EOF\rnotes",
        "/cancel TEST",
        "/cancel",
    ] {
        let out = send(invalid, None);
        assert!(out.state_ops.is_empty());
        assert!(
            matches!(&out.commands[0].payload,transfer_handler::TransferPayload::Core(CommandPayload::MessageReply(r)) if !r.content.contains("测试通过"))
        );
    }
    for text in [
        "/issue TEST title\ncat <<EOF\n<<EOF\nhello\nEOF",
        "/comment TEST 42 Example:\n<<EOF\nhello\nEOF",
    ] {
        TEXT.replace(text.into());
        let e = event(text, None);
        let EventPayload::MessageCreated(ref m) = e.payload else {
            unreachable!()
        };
        assert!(dispatch(&e, m).unwrap().is_none());
        assert!(quote::parts(&event(text, Some("oops"))).is_none());
        assert!(quote::parts(&e).is_some());
    }
}

#[test]
fn long_preview_is_bounded() {
    let preview = issue_test_reply(
        "test",
        &"图".repeat(5000),
        "s",
        &MessageTarget::Private("p".into()),
    );
    assert!(preview.ends_with("已截断）") && preview.chars().count() < 1400);
}

#[test]
fn rebinding_before_eof_blocks_both_transfer_and_post() {
    use transfer_handler::TransferPayload::Core;
    let prepare = |repo: &str| {
        let mut out = ignored();
        out.commands
            .push(submission_command("e", repo, "title", "body", None).unwrap());
        out
    };
    let original = destination(&prepare("Owner/A"));
    let blocked = handoff(
        "e",
        prepare("owner/b"),
        original.clone(),
        vec!["https://multimedia.nt.qq.com.cn/download?id=1".into()],
    )
    .unwrap();
    assert!(blocked.state_ops.is_empty());
    assert_eq!(blocked.commands.len(), 1);
    assert!(matches!(
        &blocked.commands[0].payload,
        Core(CommandPayload::MessageReply(_))
    ));
    let accepted = handoff("e", prepare("owner/a"), original, vec![]).unwrap();
    assert!(
        matches!(&accepted.commands[0].payload,Core(CommandPayload::HttpRequest(req)) if req.url=="https://api.github.com/repos/owner/a/issues")
    );
}
