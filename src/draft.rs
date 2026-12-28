use super::*;
use serde::Serialize;
use std::hash::{DefaultHasher, Hash, Hasher};

const TTL: i64 = 300_000;
const PREFIX: &str = "issue-drafts/";

#[derive(Serialize, Deserialize)]
struct Draft {
    owner: String,
    #[serde(default)]
    ready: bool,
    #[serde(default)]
    quoted_tail: bool,
    deadline: i64,
    comment: bool,
    args: String,
    urls: Vec<String>,
    destination: Option<String>,
    message_id: String,
}

fn opening(command: &types::CommandContext) -> Option<(bool, &str)> {
    let comment = command.name.eq_ignore_ascii_case("comment");
    if !comment && !command.name.eq_ignore_ascii_case("issue") {
        return None;
    }
    if command.arguments.contains(['\n', '\r']) {
        return None;
    }
    let args = command.arguments.trim_end().strip_suffix("<<EOF")?;
    if args.contains("<<EOF") || !args.ends_with(char::is_whitespace) {
        return None;
    }
    Some((comment, args.trim_end()))
}

fn identity(adapter: &str, sender: &str, target: &MessageTarget) -> (String, String) {
    let owner = json!([adapter, sender, source_parts(target)]).to_string();
    let mut h = DefaultHasher::new();
    owner.hash(&mut h);
    (format!("{PREFIX}{:016x}", h.finish()), owner)
}

fn delete(key: String, revision: u64) -> StateOp {
    StateOp::Delete(types::DeleteState {
        key,
        expected_revision: Some(revision),
    })
}

fn destination(output: &HandlerOutput) -> Option<String> {
    match &output.commands.first()?.payload {
        CommandPayload::HttpRequest(req) => Some(req.url.to_ascii_lowercase()),
        _ => None,
    }
}

fn handoff(
    id: &str,
    output: HandlerOutput,
    expected: Option<String>,
    urls: Vec<String>,
) -> Result<transfer_handler::Output, PluginError> {
    if destination(&output) != expected {
        return Ok(core_output(reply(id, "权限或仓库绑定已变化，未提交。")));
    }
    submit(id, output, urls)
}

fn cancel_timer(out: &mut transfer_handler::Output, key: &str, deadline: i64) {
    let task_id = format!("draft-{}-{deadline}", key.trim_start_matches(PREFIX));
    out.commands.push(transfer_handler::Command {
        command_id: "cancel-draft-timer".into(),
        idempotency_key: Some(format!("cancel-{task_id}")),
        deadline_ms: None,
        payload: transfer_handler::TransferPayload::Core(CommandPayload::ScheduleCancel(
            types::ScheduleCancelCommand { task_id },
        )),
    });
}

impl Draft {
    fn append(&mut self, text: &str, urls: Vec<String>, quote: Option<String>) -> bool {
        let mut chunk = text.to_owned();
        let quoted_tail = quote.is_some();
        if let Some(q) = quote {
            if !chunk.is_empty() {
                chunk.push_str("\n\n");
            }
            chunk.push_str(&quoted(&q));
        }
        if chunk.trim().is_empty() && !urls.is_empty() {
            chunk.push_str("[图片]");
        }
        let sep = if self.quoted_tail { "\n\n" } else { "\n" };
        if self.urls.len() + urls.len() > 4 || self.args.len() + chunk.len() + sep.len() > 59000 {
            return false;
        }
        if !chunk.is_empty() {
            self.quoted_tail = quoted_tail;
            self.args.push_str(sep);
            self.args.push_str(&chunk);
        }
        self.urls.extend(urls);
        true
    }
}

pub(super) fn dispatch(
    event: &EventEnvelope,
    msg: &types::MessageCreated,
) -> Result<Option<transfer_handler::Output>, PluginError> {
    let cmd = queries::command_context();
    let start = cmd.as_ref().and_then(opening);
    if start.is_none()
        && cmd.as_ref().is_some_and(|c| {
            let comment = c.name.eq_ignore_ascii_case("comment");
            if !comment && !c.name.eq_ignore_ascii_case("issue") {
                return false;
            }
            let (head, rest) = c.arguments.split_once('\n').unwrap_or((&c.arguments, ""));
            let body = if comment {
                comment_body(
                    &c.arguments,
                    head.split_whitespace().nth(1).unwrap_or_default(),
                    rest,
                )
            } else {
                rest
            };
            head.contains("<<EOF")
                || body
                    .split(['\r', '\n'])
                    .find(|line| !line.trim().is_empty())
                    .is_some_and(|line| line.trim() == "<<EOF")
        })
    {
        return Ok(Some(core_output(reply(
            &event.event_id,
            "请在单行命令末尾空一格加 <<EOF，收到确认后再发送正文。",
        ))));
    }
    let cancel = cmd
        .as_ref()
        .is_some_and(|c| c.name.eq_ignore_ascii_case("cancel"));
    if cancel && cmd.as_ref().is_some_and(|c| !c.arguments.trim().is_empty()) {
        return Ok(Some(core_output(reply(
            &event.event_id,
            format!(
                "用法：{}cancel。请勿附带参数，本次未取消。",
                queries::command_prefix()
            ),
        ))));
    }
    if cmd.is_some() && start.is_none() && !cancel {
        return Ok(None);
    }
    let id = &event.event_id;
    let respond = |s: &str| Ok(Some(core_output(reply(id, s))));
    let (key, owner) = identity(&event.adapter_id, &msg.sender.id, &msg.target);
    let now = queries::invocation_time_ms();
    let stored = queries::state_get(&key).map_err(host_error)?;
    let revision = stored.as_ref().map(|s| s.revision);
    let current = stored
        .map(|v| serde_json::from_slice::<Draft>(&v.value))
        .transpose()
        .map_err(|_| permanent("invalid draft"))?;
    if current.as_ref().is_some_and(|d| d.owner != owner) {
        return Err(permanent("draft ownership mismatch"));
    }
    let prefix = queries::command_prefix();
    let prepare = |args: &str, comment: bool, mid: &str, urls: &[String]| {
        handle_issue(
            id,
            &event.adapter_id,
            &msg.sender.id,
            msg.sender.display_name.as_deref(),
            &msg.target,
            mid,
            args,
            &prefix,
            comment,
            None,
            urls,
        )
    };
    let mut cleanup = Vec::new();
    let (mut draft, text) = if let Some((comment, args)) = start {
        if current.is_some_and(|d| now < d.deadline) {
            return respond("已有收集任务，请发送 EOF 提交或取消后重试。");
        }
        let probe = prepare(&format!("{args}\n…"), comment, &msg.message_id, &[])?;
        let destination = destination(&probe);
        if destination.is_none()
            && !probe
                .commands
                .first()
                .is_some_and(|c| c.command_id == "preview")
        {
            return Ok(Some(core_output(probe)));
        }
        (
            Draft {
                owner,
                ready: false,
                quoted_tail: false,
                deadline: now.saturating_add(TTL),
                comment,
                args: args.into(),
                urls: vec![],
                destination,
                message_id: msg.message_id.clone(),
            },
            "",
        )
    } else {
        let (Some(d), Some(rev)) = (current, revision) else {
            if cancel {
                return respond("当前没有正在收集的草稿。");
            }
            // EOF has no command prefix. Outside collection it is ordinary chat.
            return Ok(None);
        };
        if cancel || now >= d.deadline {
            let mut output = if cancel {
                reply(id, "已取消收集。")
            } else {
                ignored()
            };
            output.disposition = Disposition::Continue;
            let mut output = core_output(output);
            if now < d.deadline {
                cancel_timer(&mut output, &key, d.deadline);
            }
            output.state_ops.push(delete(key, rev));
            return Ok(Some(output));
        }
        if !d.ready {
            return Ok(Some(core_output(ignored())));
        }
        if msg.text.trim() == "EOF" {
            if msg.reply_to.is_some()
                || msg
                    .segments
                    .iter()
                    .any(|s| matches!(s, types::MessageSegment::Opaque(_)))
                || quote::mixed_terminator(event)
            {
                return respond("请单独发送 EOF，不要引用或附加文件。草稿已保留。");
            }
            let output = prepare(&d.args, d.comment, &d.message_id, &d.urls)?;
            if destination(&output).is_none()
                && !output.commands.iter().any(|c| c.command_id == "preview")
            {
                let mut out = core_output(output);
                if let transfer_handler::TransferPayload::Core(CommandPayload::MessageReply(r)) =
                    &mut out.commands[0].payload
                {
                    r.content
                        .push_str(&format!("草稿仍在收集，发送 {prefix}cancel 取消。"));
                }
                return Ok(Some(out));
            }
            let mut result = handoff(id, output, d.destination, d.urls)?;
            cancel_timer(&mut result, &key, d.deadline);
            result.state_ops.push(delete(key, rev));
            return Ok(Some(result));
        }
        (d, msg.text.as_str())
    };
    let Some((quote, urls)) = quote::parts(event) else {
        return respond("消息解析失败，本条未收录。");
    };
    if !urls.is_empty() && transfer::validate(&urls, 0).is_err() {
        return respond("图片地址无效或超过 4 张，本条未收录。");
    }
    if !draft.append(text, urls, quote) {
        return respond("本条未收录，最多 4 张图片、59000 字节。");
    }
    let (head, rest) = draft.args.split_once('\n').unwrap_or((&draft.args, ""));
    let body = if draft.comment {
        comment_body(
            &draft.args,
            head.split_whitespace().nth(1).unwrap_or_default(),
            rest,
        )
    } else {
        rest
    };
    let projected = issue_body_with_source(
        body,
        &event.adapter_id,
        &msg.sender.id,
        msg.sender.display_name.as_deref(),
        &msg.target,
        &draft.message_id,
    );
    if projected.len() > 60_000
        || (!draft.urls.is_empty() && transfer::validate(&draft.urls, projected.len()).is_err())
    {
        return respond("含来源和图片链接的正文过长，本条未收录。");
    }
    let value = serde_json::to_vec(&draft).map_err(|_| permanent("invalid draft"))?;
    if start.is_some() || draft.destination.is_none() {
        // Storage has at most 4096 entries. Count active previews independently of real drafts.
        #[derive(Deserialize)]
        struct Usage {
            deadline: i64,
            destination: Option<serde::de::IgnoredAny>,
        }
        let mut bytes = value.len() + key.len();
        let mut previews = 1;
        for e in queries::state_scan(PREFIX, 4096).map_err(host_error)? {
            if e.key == key {
                continue;
            }
            let usage: Usage =
                serde_json::from_slice(&e.value).map_err(|_| permanent("invalid draft"))?;
            if usage.deadline <= now {
                if cleanup.len() < 8 {
                    cleanup.push(delete(e.key, e.revision));
                }
            } else if usage.destination.is_none() {
                bytes += e.key.len() + e.value.len();
                previews += 1;
            }
        }
        if draft.destination.is_none() && (previews > 64 || bytes > 128 * 1024) {
            let mut out = core_output(reply(id, "TEST 草稿空间不足，本条未收录。请稍后再试。"));
            out.state_ops = cleanup;
            return Ok(Some(out));
        }
    }
    let mut output = ignored();
    output.state_ops.append(&mut cleanup);
    let token = key.trim_start_matches(PREFIX).to_owned();
    output.disposition = Disposition::Continue;
    output.state_ops.push(StateOp::Put(PutState {
        key,
        expected_revision: revision,
        value,
    }));
    let mut output = core_output(output);
    if start.is_some() {
        output
            .commands
            .insert(0, transfer::timer("draft", &token, draft.deadline));
    }
    Ok(Some(output))
}

pub(super) fn receipt(
    id: &str,
    receipt: &ActionCompleted,
) -> Result<transfer_handler::Output, PluginError> {
    let ignored = || Ok(core_output(super::ignored()));
    let Some((token, expires)) = receipt
        .command_id
        .strip_prefix("draft-")
        .and_then(|s| s.split_once('-'))
    else {
        return ignored();
    };
    let key = format!("{PREFIX}{token}");
    let Some(entry) = queries::state_get(&key).map_err(host_error)? else {
        return ignored();
    };
    let mut draft: Draft =
        serde_json::from_slice(&entry.value).map_err(|_| permanent("invalid draft"))?;
    let ack = receipt.kind == "message.reply";
    if draft.ready
        || draft.deadline.to_string() != expires.trim_end_matches("-ack")
        || ack != expires.ends_with("-ack")
    {
        return ignored();
    }
    if draft.deadline <= queries::invocation_time_ms() {
        let mut out = core_output(super::ignored());
        out.disposition = Disposition::Continue;
        out.state_ops.push(delete(key, entry.revision));
        return Ok(out);
    }
    if receipt.status != ActionStatus::Succeeded {
        let mut out = core_output(reply(id, "未能完成收集确认，已取消收集。"));
        if ack {
            cancel_timer(&mut out, &key, draft.deadline);
        }
        out.state_ops.push(delete(key, entry.revision));
        return Ok(out);
    }
    if !ack {
        let prefix = queries::command_prefix();
        let mut out = core_output(reply(
            id,
            format!(
                "已开始收集，5 分钟内发送 EOF 提交，{prefix}cancel 取消。期间你在本会话的普通消息将作为正文。"
            ),
        ));
        out.commands[0].command_id = format!("{}-ack", receipt.command_id);
        return Ok(out);
    }
    draft.ready = true;
    let mut out = core_output(super::ignored());
    out.disposition = Disposition::Continue;
    out.state_ops.push(StateOp::Put(PutState {
        key,
        expected_revision: Some(entry.revision),
        value: serde_json::to_vec(&draft).map_err(|_| permanent("invalid draft"))?,
    }));
    Ok(out)
}

pub(super) fn cleanup(
    task: &types::ScheduleTriggered,
) -> Result<transfer_handler::Output, PluginError> {
    let mut output = core_output(ignored());
    if let Some(token) = task.task_id.split('-').nth(1) {
        let key = format!("{PREFIX}{token}");
        if let Some(entry) = queries::state_get(&key).map_err(host_error)? {
            if serde_json::from_slice::<Draft>(&entry.value)
                .is_ok_and(|d| d.deadline <= task.scheduled_at_ms)
            {
                output.disposition = Disposition::Continue;
                output.state_ops.push(delete(key, entry.revision));
            }
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn eof_is_an_explicit_trailing_token() {
        for (name, text, want) in [
            ("comment", "TEST 42 <<EOF", Some((true, "TEST 42"))),
            ("issue", "TEST 标题 <<EOF ", Some((false, "TEST 标题"))),
            ("issue", "TEST a<<EOF", None),
            ("issue", "TEST a <<EOF\n  ", None),
            ("issue", "TEST a\rb <<EOF", None),
            ("issue", "TEST a\nbody <<EOF", None),
            ("other", "TEST 42 <<EOF", None),
        ] {
            let cmd = types::CommandContext {
                prefix: "/".into(),
                name: name.into(),
                arguments: text.into(),
            };
            assert_eq!(opening(&cmd), want);
        }
    }
    #[test]
    fn drafts_are_scoped_and_keep_multiline_forwarded_text() {
        let target = MessageTarget::Group("g".into());
        let owner = identity("a", "s", &target);
        assert_ne!(owner, identity("b", "s", &target));
        assert_ne!(owner, identity("a", "t", &target));
        assert_ne!(
            owner,
            identity("a", "s", &MessageTarget::Private("g".into()))
        );
        let mut d = Draft {
            owner: owner.1,
            ready: true,
            quoted_tail: false,
            deadline: 0,
            comment: true,
            args: "TEST 3".into(),
            urls: vec![],
            destination: None,
            message_id: "m".into(),
        };
        assert!(d.append("聊天记录\n    代码", vec![], None));
        assert!(d.append("", vec!["image".into()], None));
        assert!(d.append("", vec![], Some("a\nb".into())));
        assert!(d.append("回复", vec![], None));
        assert!(!d.append("overflow", vec!["url".into(); 4], None));
        assert!(!d.append(&"a".repeat(59000), vec![], None));
        assert_eq!(
            d.args,
            "TEST 3\n聊天记录\n    代码\n[图片]\n> a\n> b\n\n回复"
        );
        assert_eq!(d.urls, ["image"]);
        for line in ["> first", "> second", "  ", "next"] {
            assert!(d.append(line, vec![], None));
        }
        assert!(d.args.ends_with("> first\n> second\n  \nnext"));
        d.quoted_tail = true;
        d.args = format!("> {}", "x".repeat(58995));
        assert!(!d.append("ab", vec![], None));
        assert!(d.append("a", vec![], None));
        assert_eq!(d.args.len(), 59000);
    }
}

#[cfg(test)]
#[path = "draft_tests.rs"]
mod queries;
