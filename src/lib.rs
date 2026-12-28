wit_bindgen::generate!({
    path: "wit",
    world: "transfer-managed-plugin",
});

mod aliases;
mod draft;
mod management;
mod quote;
mod transfer;

use aliases::{ALIAS_PREFIX, normalize_alias, parse_github_repository, parse_repository_path};
use bkm::plugin::{queries, types};
use exports::bkm::plugin::{lifecycle::Guest as LifecycleGuest, transfer_handler};
use serde::Deserialize;
use serde_json::json;
use types::{
    ActionCompleted, ActionStatus, Command, CommandPayload, ConfigEntry, Disposition,
    EventEnvelope, EventPayload, HandlerOutput, HealthStatus, HttpHeader, HttpRequestCommand,
    InitContext, MessageReplyCommand, MessageTarget, MigrationOutput, PluginError, PluginErrorCode,
    PutState, StateEntry, StateOp,
};

const CREATE_ISSUE_COMMAND_ID: &str = "create-issue";

const COMMENT_ID: &str = "create-comment";

pub struct GithubIssuePlugin;

impl LifecycleGuest for GithubIssuePlugin {
    fn validate_config(config: Vec<ConfigEntry>) -> Result<(), PluginError> {
        if config
            .iter()
            .any(|entry| entry.key != "allow_all_submitters")
        {
            return Err(invalid_config(
                "only `allow_all_submitters` is supported; configure administrators in the Bot",
            ));
        }
        let _ = config_value::<bool>(&config, "allow_all_submitters")?;
        Ok(())
    }

    fn init(_context: InitContext) -> Result<(), PluginError> {
        Ok(())
    }

    fn health() -> Result<HealthStatus, PluginError> {
        Ok(HealthStatus::Healthy)
    }

    fn migrate_state(
        _from_version: u32,
        _to_version: u32,
        _state: Vec<StateEntry>,
    ) -> Result<MigrationOutput, PluginError> {
        Ok(MigrationOutput {
            state_ops: Vec::new(),
        })
    }

    fn shutdown() -> Result<(), PluginError> {
        Ok(())
    }
}

fn core_output(output: HandlerOutput) -> transfer_handler::Output {
    transfer_handler::Output {
        disposition: output.disposition,
        state_ops: output.state_ops,
        diagnostics: output.diagnostics,
        commands: output
            .commands
            .into_iter()
            .map(|c| transfer_handler::Command {
                command_id: c.command_id,
                idempotency_key: c.idempotency_key,
                deadline_ms: c.deadline_ms,
                payload: transfer_handler::TransferPayload::Core(c.payload),
            })
            .collect(),
    }
}

impl transfer_handler::Guest for GithubIssuePlugin {
    fn on_event(event: EventEnvelope) -> Result<transfer_handler::Output, PluginError> {
        if let EventPayload::ActionCompleted(ref completion) = event.payload {
            if completion.command_id.starts_with("draft-")
                && matches!(
                    completion.kind.as_str(),
                    "schedule.create" | "message.reply"
                )
            {
                return draft::receipt(&event.event_id, completion);
            }
            if let Some(next) = transfer::complete(&event.event_id, completion)? {
                return Ok(next);
            }
        }
        if let EventPayload::ScheduleTriggered(ref task) = event.payload {
            if task.task_id.starts_with("draft-") {
                return draft::cleanup(task);
            }
            return transfer::cleanup(task);
        }
        if let EventPayload::MessageCreated(ref msg) = event.payload {
            if let Some(output) = draft::dispatch(&event, msg)? {
                return Ok(output);
            }
        }
        let mut urls = vec![];
        let output = handle_event(&event, &mut urls)?;
        submit(&event.event_id, output, urls)
    }
}

fn submit(
    id: &str,
    mut output: HandlerOutput,
    urls: Vec<String>,
) -> Result<transfer_handler::Output, PluginError> {
    if !urls.is_empty()
        && matches!(
            output.commands.as_slice(),
            [Command {
                payload: CommandPayload::HttpRequest(_),
                ..
            }]
        )
    {
        return transfer::start(id, output.commands.remove(0), urls);
    }
    Ok(core_output(output))
}

fn handle_event(
    event: &EventEnvelope,
    urls: &mut Vec<String>,
) -> Result<HandlerOutput, PluginError> {
    match event.payload {
        EventPayload::MessageCreated(ref message) => {
            let Some(command) = queries::command_context() else {
                return Ok(ignored());
            };
            let prefix = queries::command_prefix();
            if command.name.eq_ignore_ascii_case("whoami") {
                return Ok(handle_whoami(
                    &event.event_id,
                    &event.adapter_id,
                    &message.sender.id,
                    message.sender.display_name.as_deref(),
                    &message.target,
                ));
            }
            if command.name.eq_ignore_ascii_case("aliasRepo") {
                return handle_alias(&event.event_id, &command.arguments, &prefix);
            }
            let comment = command.name.eq_ignore_ascii_case("comment");
            if comment || command.name.eq_ignore_ascii_case("issue") {
                let Some((quote, images)) = quote::parts(event) else {
                    return Ok(reply(&event.event_id, "消息解析失败，未提交。"));
                };
                *urls = images;
                return handle_issue(
                    &event.event_id,
                    &event.adapter_id,
                    &message.sender.id,
                    message.sender.display_name.as_deref(),
                    &message.target,
                    &message.message_id,
                    &command.arguments,
                    &prefix,
                    comment,
                    quote.as_deref(),
                    urls,
                );
            }
            Ok(ignored())
        }
        EventPayload::ActionCompleted(ref completion) => {
            handle_action_completion(&event.event_id, completion)
        }
        _ => Ok(ignored()),
    }
}

fn handle_whoami(
    event_id: &str,
    adapter_id: &str,
    sender_id: &str,
    display_name: Option<&str>,
    target: &MessageTarget,
) -> HandlerOutput {
    let (source_kind, source_id) = source_parts(target);
    let display_name = display_name
        .filter(|name| !name.trim().is_empty())
        .map_or_else(|| "（无昵称）".to_owned(), safe_metadata_value);
    reply(
        event_id,
        format!(
            "当前插件身份\n昵称：{display_name}\nSender ID：{sender_id}\n来源：{source_kind}\n来源 ID：{source_id}\nAdapter：{adapter_id}"
        ),
    )
}

fn handle_alias(
    event_id: &str,
    arguments: &str,
    prefix: &str,
) -> Result<HandlerOutput, PluginError> {
    handle_alias_with_queries(
        event_id,
        arguments,
        prefix,
        queries::caller_authority(),
        queries::state_get,
    )
}

fn handle_alias_with_queries(
    event_id: &str,
    arguments: &str,
    prefix: &str,
    authority: types::CallerAuthority,
    mut get: impl FnMut(&str) -> Result<Option<types::StateValue>, types::HostError>,
) -> Result<HandlerOutput, PluginError> {
    if !is_administrator(&authority) {
        return Ok(reply(
            event_id,
            "只有 Bot 的 owner 或管理员可以维护仓库别名。",
        ));
    }
    let first_line = arguments.lines().next().unwrap_or(arguments);
    let mut parts = first_line.split_whitespace();
    let Some(alias) = parts.next().and_then(normalize_alias) else {
        return Ok(reply(
            event_id,
            format!("用法：{prefix}aliasRepo <别名> https://github.com/<owner>/<repo>"),
        ));
    };
    let Some(repository) = parts.next().and_then(parse_github_repository) else {
        return Ok(reply(
            event_id,
            "仓库地址必须是 https://github.com/<owner>/<repo>。",
        ));
    };
    if parts.next().is_some() {
        return Ok(reply(event_id, "仓库地址后不能包含其他参数。"));
    }
    let key = format!("{ALIAS_PREFIX}{alias}");
    let current = get(&key).map_err(host_error)?;
    let expected_revision = current.map(|value| value.revision);
    Ok(HandlerOutput {
        disposition: Disposition::Continue,
        state_ops: vec![StateOp::Put(PutState {
            key,
            value: repository.as_bytes().to_vec(),
            expected_revision,
        })],
        commands: vec![reply_command(
            "alias-saved",
            event_id,
            format!("仓库别名 {alias} 已绑定到 https://github.com/{repository}"),
        )],
        diagnostics: Vec::new(),
    })
}

fn comment_body<'a>(arguments: &'a str, raw: &str, rest: &'a str) -> &'a str {
    let tail = arguments
        .trim_start()
        .split_once(char::is_whitespace)
        .and_then(|(_, tail)| tail.trim_start().strip_prefix(raw))
        .unwrap_or_default();
    if tail
        .split('\n')
        .next()
        .unwrap_or_default()
        .trim()
        .is_empty()
    {
        rest
    } else {
        tail.trim_start()
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_issue(
    event_id: &str,
    adapter_id: &str,
    sender_id: &str,
    display_name: Option<&str>,
    target: &MessageTarget,
    message_id: &str,
    arguments: &str,
    prefix: &str,
    comment: bool,
    quote: Option<&str>,
    urls: &[String],
) -> Result<HandlerOutput, PluginError> {
    let usage = || {
        reply(
            event_id,
            if comment {
                format!("用法：{prefix}comment <仓库别名> <Issue 编号> <评论内容>")
            } else {
                format!("用法：{prefix}issue <仓库别名> <标题>，后续行作为正文。")
            },
        )
    };
    let (first_line, rest) = arguments.split_once('\n').unwrap_or((arguments, ""));
    let mut parts = first_line.split_whitespace();
    let Some(alias) = parts.next().and_then(normalize_alias) else {
        return Ok(usage());
    };
    let (title, number, text) = if comment {
        let Some(raw) = parts.next() else {
            return Ok(usage());
        };
        let text = comment_body(arguments, raw, rest);
        let digits = raw.strip_prefix('#').unwrap_or(raw);
        let Some(number) = digits
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0 && !digits.starts_with('+'))
        else {
            return Ok(usage());
        };
        (format!("评论 #{number}"), Some(number), text)
    } else {
        let title = parts.collect::<Vec<_>>().join(" ");
        if title.is_empty() || title.chars().count() > 256 {
            return Ok(reply(event_id, "Issue 标题不能为空且不能超过 256 个字符。"));
        }
        (title, None, rest)
    };
    let mut user_body = text.to_owned();
    if let Some(quote) = quote {
        if !user_body.is_empty() {
            user_body.push_str("\n\n");
        }
        user_body.push_str(&quoted(quote));
    }
    if comment && urls.is_empty() && user_body.trim().is_empty() {
        return Ok(usage());
    }
    let body = issue_body_with_source(
        &user_body,
        adapter_id,
        sender_id,
        display_name,
        target,
        message_id,
    );
    if body.len() > 60_000 {
        return Ok(reply(event_id, "Issue 正文不能超过 60000 字节。"));
    }
    if !urls.is_empty() {
        if let Err(reason) = transfer::validate(urls, body.len()) {
            return Ok(reply(event_id, reason));
        }
    }
    if alias == "TEST" {
        for _ in urls {
            user_body.push_str("\n[图片预览，未上传]");
        }
        let mut preview = reply(
            event_id,
            issue_test_reply(&title, &user_body, sender_id, target),
        );
        preview.commands[0].command_id = "preview".into();
        return Ok(preview);
    }
    if !can_submit()? {
        return Ok(reply(event_id, "你没有通过此插件提交 Issue 或评论的权限。"));
    }
    let key = format!("{ALIAS_PREFIX}{alias}");
    let Some(repository) = queries::state_get(&key).map_err(host_error)? else {
        return Ok(reply(
            event_id,
            format!("仓库别名 {alias} 不存在，请先使用 {prefix}aliasRepo 绑定。"),
        ));
    };
    let repository = String::from_utf8(repository.value)
        .map_err(|_| permanent("stored repository alias is not valid UTF-8"))?;
    let repository = parse_repository_path(&repository)
        .ok_or_else(|| permanent("stored repository alias is invalid"))?;
    Ok(HandlerOutput {
        disposition: Disposition::Continue,
        state_ops: Vec::new(),
        commands: vec![submission_command(
            event_id,
            &repository,
            &title,
            &body,
            number,
        )?],
        diagnostics: Vec::new(),
    })
}

fn submission_command(
    event_id: &str,
    repository: &str,
    title: &str,
    body: &str,
    number: Option<u64>,
) -> Result<Command, PluginError> {
    let (id, suffix, payload) = match number {
        Some(n) => (COMMENT_ID, format!("/{n}/comments"), json!({"body":body})),
        None => (
            CREATE_ISSUE_COMMAND_ID,
            String::new(),
            json!({"title":title,"body":body}),
        ),
    };
    let request_body =
        serde_json::to_vec(&payload).map_err(|error| permanent(&error.to_string()))?;
    Ok(Command {
        command_id: id.to_owned(),
        idempotency_key: Some(format!("{event_id}/github-issue")),
        deadline_ms: Some(15_000),
        payload: CommandPayload::HttpRequest(HttpRequestCommand {
            method: "POST".to_owned(),
            url: format!("https://api.github.com/repos/{repository}/issues{suffix}"),
            headers: vec![
                HttpHeader {
                    name: "Accept".to_owned(),
                    value: "application/vnd.github+json".to_owned(),
                },
                HttpHeader {
                    name: "Content-Type".to_owned(),
                    value: "application/json".to_owned(),
                },
                HttpHeader {
                    name: "X-GitHub-Api-Version".to_owned(),
                    value: "2022-11-28".to_owned(),
                },
                HttpHeader {
                    name: "User-Agent".to_owned(),
                    value: concat!("bkmqb-plugin-github-issue/", env!("CARGO_PKG_VERSION"))
                        .to_owned(),
                },
            ],
            body: Some(request_body),
            timeout_ms: 15_000,
            max_response_bytes: 256 * 1024,
        }),
    })
}

fn handle_action_completion(
    event_id: &str,
    completion: &ActionCompleted,
) -> Result<HandlerOutput, PluginError> {
    let (id, warning) = match completion.command_id.split_once("-images-") {
        Some((id, count)) => (
            id,
            transfer::retained(
                count
                    .parse()
                    .map_err(|_| permanent("invalid image count"))?,
            ),
        ),
        None => (completion.command_id.as_str(), String::new()),
    };
    let operation = match id {
        COMMENT_ID => "评论追加",
        CREATE_ISSUE_COMMAND_ID => "Issue 创建",
        _ => return Ok(ignored()),
    };
    if completion.kind != "http.request" {
        return Ok(ignored());
    }
    if completion.status != ActionStatus::Succeeded {
        let detail = completion
            .error_message
            .as_deref()
            .map(safe_excerpt)
            .unwrap_or_else(|| "请求未成功完成".to_owned());
        return Ok(reply(
            event_id,
            format!("GitHub {operation}失败：{detail}{warning}"),
        ));
    }
    let Some(result) = &completion.result_data else {
        return Ok(reply(
            event_id,
            format!("GitHub {operation}失败：Host 未返回响应。{warning}"),
        ));
    };
    let response: HttpResponse = serde_json::from_slice(&result.data)
        .map_err(|error| permanent(&format!("invalid HTTP completion: {error}")))?;
    if response.status == 201 {
        if id == COMMENT_ID {
            #[derive(Deserialize)]
            struct Comment {
                html_url: String,
            }
            let created: Comment = serde_json::from_slice(&response.body)
                .map_err(|error| permanent(&format!("invalid GitHub comment: {error}")))?;
            return Ok(reply(
                event_id,
                format!("✅ GitHub 评论追加成功\n{}", created.html_url),
            ));
        }
        let created: GithubIssueResponse = serde_json::from_slice(&response.body)
            .map_err(|error| permanent(&format!("invalid GitHub response: {error}")))?;
        return Ok(reply(
            event_id,
            format!(
                "✅ GitHub Issue 创建成功\n#{} {}\n{}",
                created.number, created.title, created.html_url
            ),
        ));
    }
    let message = serde_json::from_slice::<GithubErrorResponse>(&response.body)
        .ok()
        .map(|error| error.message)
        .unwrap_or_else(|| String::from_utf8_lossy(&response.body).into_owned());
    Ok(reply(
        event_id,
        format!(
            "❌ GitHub {operation}失败\nHTTP {}：{}{warning}",
            response.status,
            safe_excerpt(&message)
        ),
    ))
}

fn is_administrator(authority: &types::CallerAuthority) -> bool {
    authority.platform == "qq.official"
        && matches!(
            authority.role,
            types::CallerRole::Admin | types::CallerRole::Owner
        )
}

fn can_submit() -> Result<bool, PluginError> {
    Ok(
        config_query::<bool>("allow_all_submitters")?.unwrap_or(false)
            || is_administrator(&queries::caller_authority()),
    )
}

fn config_query<T: for<'de> Deserialize<'de>>(key: &str) -> Result<Option<T>, PluginError> {
    let value = queries::config_get(key).map_err(host_error)?;
    value
        .map(|value| {
            serde_json::from_slice(&value.data)
                .map_err(|error| permanent(&format!("invalid config `{key}`: {error}")))
        })
        .transpose()
}

fn config_value<T: for<'de> Deserialize<'de>>(
    config: &[ConfigEntry],
    key: &str,
) -> Result<Option<T>, PluginError> {
    config
        .iter()
        .find(|entry| entry.key == key)
        .map(|entry| {
            serde_json::from_slice(&entry.value.data)
                .map_err(|error| invalid_config(&format!("invalid `{key}`: {error}")))
        })
        .transpose()
}

fn quoted(text: &str) -> String {
    format!(
        "> {}",
        text.replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\n', "\n> ")
    )
}

fn issue_body_with_source(
    user_body: &str,
    adapter_id: &str,
    sender_id: &str,
    display_name: Option<&str>,
    target: &MessageTarget,
    message_id: &str,
) -> String {
    let (source_kind, source_id) = source_parts(target);
    let display_name = display_name
        .filter(|name| !name.trim().is_empty())
        .map_or_else(|| "unknown".to_owned(), safe_metadata_value);
    let metadata = format!(
        "---\nSubmitted via BroKnowMyQQBot\n\n- Sender: {display_name} (`{}`)\n- Source: {source_kind} (`{}`)\n- Adapter: `{}`\n- Message ID: `{}`",
        safe_metadata_value(sender_id),
        safe_metadata_value(source_id),
        safe_metadata_value(adapter_id),
        safe_metadata_value(message_id),
    );
    if user_body.is_empty() {
        metadata
    } else {
        format!("{user_body}\n\n{metadata}")
    }
}

fn issue_test_reply(title: &str, body: &str, sender_id: &str, target: &MessageTarget) -> String {
    let (_, source_id) = source_parts(target);
    let mut preview = format!(
        "✅ 测试通过\n标题：{}\n正文：\n{}\n发送者 ID：{}\n来源 ID：{}",
        title,
        body,
        safe_metadata_value(sender_id),
        safe_metadata_value(source_id),
    );
    if let Some((end, _)) = preview.char_indices().nth(1300) {
        preview.truncate(end);
        preview.push_str("\n…（预览过长，已截断）");
    }
    preview
}

fn source_parts(target: &MessageTarget) -> (&'static str, &str) {
    match target {
        MessageTarget::Group(id) => ("Group", id),
        MessageTarget::Private(id) => ("Private", id),
        MessageTarget::Channel(id) => ("Channel", id),
        MessageTarget::GuildDirect(id) => ("GuildDirect", id),
    }
}

fn safe_metadata_value(value: &str) -> String {
    value
        .chars()
        .filter(|character| !matches!(character, '\r' | '\n'))
        .map(|character| if character == '`' { 'ˋ' } else { character })
        .take(256)
        .collect()
}

fn reply(event_id: &str, content: impl Into<String>) -> HandlerOutput {
    HandlerOutput {
        disposition: Disposition::Continue,
        state_ops: Vec::new(),
        commands: vec![reply_command("reply", event_id, content.into())],
        diagnostics: Vec::new(),
    }
}

fn reply_command(command_id: &str, event_id: &str, content: String) -> Command {
    Command {
        command_id: command_id.to_owned(),
        idempotency_key: Some(format!("{event_id}/{command_id}")),
        deadline_ms: Some(10_000),
        payload: CommandPayload::MessageReply(MessageReplyCommand { content }),
    }
}

fn ignored() -> HandlerOutput {
    HandlerOutput {
        disposition: Disposition::Ignore,
        state_ops: Vec::new(),
        commands: Vec::new(),
        diagnostics: Vec::new(),
    }
}

fn invalid_config(message: &str) -> PluginError {
    PluginError {
        code: PluginErrorCode::InvalidConfig,
        message: message.to_owned(),
        retryable: false,
    }
}

fn permanent(message: &str) -> PluginError {
    PluginError {
        code: PluginErrorCode::Permanent,
        message: message.to_owned(),
        retryable: false,
    }
}

fn host_error(error: types::HostError) -> PluginError {
    let mut failure = permanent(&format!("Host query failed: {}", error.message));
    if error.retryable {
        failure.code = PluginErrorCode::Transient;
        failure.retryable = true;
    }
    failure
}

fn safe_excerpt(message: &str) -> String {
    message.chars().take(300).collect()
}

#[derive(Deserialize)]
struct HttpResponse {
    status: u16,
    body: Vec<u8>,
}

#[derive(Deserialize)]
struct GithubIssueResponse {
    html_url: String,
    number: u64,
    title: String,
}

#[derive(Deserialize)]
struct GithubErrorResponse {
    message: String,
}

#[cfg(test)]
mod tests {
    use super::{
        CommandPayload, MessageTarget, issue_body_with_source, issue_test_reply, normalize_alias,
        parse_github_repository, source_parts, submission_command,
    };
    use super::{GithubIssuePlugin, LifecycleGuest, is_administrator, types};

    fn preview(args: &str, comment: bool, quote: Option<&str>) -> String {
        let output = super::handle_issue(
            "e",
            "a",
            "s",
            None,
            &MessageTarget::Private("p".into()),
            "m",
            args,
            "/",
            comment,
            quote,
            &[],
        )
        .unwrap();
        let [cmd] = output.commands.as_slice() else {
            panic!()
        };
        let CommandPayload::MessageReply(reply) = &cmd.payload else {
            panic!()
        };
        reply.content.clone()
    }

    #[test]
    fn test_images_stay_offline() {
        for (comment, args) in [(true, "TEST 13"), (false, "TEST title")] {
            let out = super::handle_issue(
                "e",
                "a",
                "s",
                None,
                &MessageTarget::Private("p".into()),
                "m",
                args,
                "/",
                comment,
                None,
                &["https://multimedia.nt.qq.com.cn/download?id=1".into()],
            )
            .unwrap();
            let result = super::submit(
                "e",
                out,
                vec!["https://multimedia.nt.qq.com.cn/download?id=1".into()],
            )
            .unwrap();
            assert!(result.state_ops.is_empty());
            assert_eq!(result.commands.len(), 1);
            assert!(
                matches!(&result.commands[0].payload, super::transfer_handler::TransferPayload::Core(CommandPayload::MessageReply(r)) if r.content.contains("[图片预览，未上传]") && !r.content.contains("> [图片]"))
            );
        }
    }

    #[test]
    fn comments_and_issues_quote_each_line_in_dry_runs() {
        assert!(preview("TEST 12", true, Some("[图片]")).contains("> [图片]"));
        assert!(
            preview("TEST 23\r\n    first\n    second", true, None)
                .contains("正文：\n    first\n    second")
        );

        assert!(preview("TEST 标题\n描述", false, Some("一\r\n二")).contains("描述\n\n> 一\n> 二"));
        assert!(preview("TEST #23", true, Some("引用")).contains("评论 #23\n正文：\n> 引用"));
        assert!(preview("TEST 23 内容  内容\n第二行", true, None).contains("内容  内容\n第二行"));
        for args in [
            "TEST",
            "TEST 0 文本",
            "TEST -1 文本",
            "TEST 1/2 文本",
            "TEST 12",
        ] {
            assert!(preview(args, true, None).starts_with("用法：/comment"));
        }
    }

    #[test]
    fn comment_api_accepts_a_response_without_issue_fields() {
        let cmd = submission_command("e", "owner/repo", "", "正文", Some(12)).unwrap();
        let CommandPayload::HttpRequest(req) = cmd.payload else {
            panic!()
        };
        assert_eq!(
            req.url,
            "https://api.github.com/repos/owner/repo/issues/12/comments"
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&req.body.unwrap()).unwrap(),
            serde_json::json!({"body":"正文"})
        );
        let body = br#"{"html_url":"https://github.com/owner/repo/issues/12#issuecomment-1"}"#;
        let output = super::handle_action_completion(
            "e",
            &types::ActionCompleted {
                source_event_id: "e".into(),
                source_invocation_id: "i".into(),
                command_id: cmd.command_id,
                kind: "http.request".into(),
                status: types::ActionStatus::Succeeded,
                retryable: false,
                error_code: None,
                error_message: None,
                result_data: Some(types::EncodedValue {
                    schema_version: "1".into(),
                    content_type: "application/json".into(),
                    data: serde_json::to_vec(
                        &serde_json::json!({"status":201,"body":body.as_slice()}),
                    )
                    .unwrap(),
                }),
            },
        )
        .unwrap();
        let CommandPayload::MessageReply(reply) = &output.commands[0].payload else {
            panic!()
        };
        assert!(
            reply.content.contains("评论追加成功") && reply.content.ends_with("#issuecomment-1")
        );
    }

    #[test]
    fn issue_arguments_preserve_multiline_body_exactly() {
        let output = super::handle_issue(
            "event",
            "adapter",
            "sender",
            None,
            &MessageTarget::Group("group".to_owned()),
            "message",
            "TEST 标题\n\n 第一行\r\n第二行\n ",
            "喵!",
            false,
            None,
            &[],
        )
        .unwrap();
        let CommandPayload::MessageReply(reply) = &output.commands[0].payload else {
            panic!("expected dry-run reply")
        };
        assert!(
            reply
                .content
                .contains("正文：\n\n 第一行\r\n第二行\n \n发送者")
        );
    }

    #[test]
    fn issue_usage_uses_the_host_prefix() {
        let output = super::handle_issue(
            "event",
            "adapter",
            "sender",
            None,
            &MessageTarget::Group("group".to_owned()),
            "message",
            "",
            "喵!",
            false,
            None,
            &[],
        )
        .unwrap();
        let CommandPayload::MessageReply(reply) = &output.commands[0].payload else {
            panic!("expected usage reply")
        };
        assert!(reply.content.starts_with("用法：喵!issue"));
    }

    #[test]
    fn administrators_come_only_from_the_hosts_platform_bound_authority() {
        for platform in ["qq.official", "onebot11", "unknown"] {
            for role in [
                types::CallerRole::User,
                types::CallerRole::Admin,
                types::CallerRole::Owner,
            ] {
                let authority = types::CallerAuthority {
                    role,
                    platform: platform.to_owned(),
                    subject_hint: None,
                };
                assert_eq!(
                    is_administrator(&authority),
                    platform == "qq.official" && !matches!(role, types::CallerRole::User)
                );
            }
        }
    }

    #[test]
    fn config_no_longer_accepts_an_independent_admin_list() {
        assert!(GithubIssuePlugin::validate_config(Vec::new()).is_ok());
        let legacy = types::ConfigEntry {
            key: "admins".to_owned(),
            value: types::EncodedValue {
                schema_version: "1.0".to_owned(),
                content_type: "application/json".to_owned(),
                data: br#"["owner-id"]"#.to_vec(),
            },
        };
        assert!(GithubIssuePlugin::validate_config(vec![legacy]).is_err());
    }

    #[test]
    fn normalizes_repository_aliases() {
        assert_eq!(normalize_alias("cdc").as_deref(), Some("CDC"));
        assert!(normalize_alias("bad alias").is_none());
    }

    #[test]
    fn identifies_guild_direct_sources() {
        assert_eq!(
            source_parts(&MessageTarget::GuildDirect("guild-id".to_owned())),
            ("GuildDirect", "guild-id")
        );
    }

    #[test]
    fn accepts_only_canonical_github_repository_urls() {
        assert_eq!(
            parse_github_repository("https://github.com/Jasons-impart/Create-Delight-Core")
                .as_deref(),
            Some("Jasons-impart/Create-Delight-Core")
        );
        assert_eq!(
            parse_github_repository("https://github.com/owner/repo.git/").as_deref(),
            Some("owner/repo")
        );
        assert!(parse_github_repository("http://github.com/owner/repo").is_none());
        assert!(parse_github_repository("https://github.com/owner/repo/issues").is_none());
    }

    #[test]
    fn creates_the_expected_github_api_request_without_an_authorization_header() {
        let issue_body = issue_body_with_source(
            "第一行\n第二行",
            "qq-official-main",
            "sender-open-id",
            Some("测试用户"),
            &MessageTarget::Group("group-open-id".to_owned()),
            "message-id",
        );
        let command = submission_command(
            "event-1",
            "Jasons-impart/Create-Delight-Core",
            "测试标题",
            &issue_body,
            None,
        )
        .unwrap();
        let CommandPayload::HttpRequest(request) = command.payload else {
            panic!("expected HTTP request");
        };
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.url,
            "https://api.github.com/repos/Jasons-impart/Create-Delight-Core/issues"
        );
        assert!(
            request
                .headers
                .iter()
                .all(|header| !header.name.eq_ignore_ascii_case("authorization"))
        );
        let body: serde_json::Value =
            serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["title"], "测试标题");
        let body = body["body"].as_str().unwrap();
        assert!(body.starts_with("第一行\n第二行\n\n---"));
        assert!(body.contains("Sender: 测试用户 (`sender-open-id`)"));
        assert!(body.contains("Source: Group (`group-open-id`)"));
        assert!(body.contains("Adapter: `qq-official-main`"));
        assert!(body.contains("Message ID: `message-id`"));
    }

    #[test]
    fn test_alias_returns_a_clear_dry_run_reply() {
        let reply = issue_test_reply(
            "功能补全测试",
            "第一行\n第二行",
            "sender-id",
            &MessageTarget::Group("group-id".to_owned()),
        );
        assert_eq!(
            reply,
            "✅ 测试通过\n标题：功能补全测试\n正文：\n第一行\n第二行\n发送者 ID：sender-id\n来源 ID：group-id"
        );
    }
}

#[cfg(target_arch = "wasm32")]
export!(GithubIssuePlugin);
