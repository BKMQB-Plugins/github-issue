use std::hash::{DefaultHasher, Hash, Hasher};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::transfer_handler::{
    Command, HttpDownloadCommand, HttpUploadCommand, Output, TransferPayload,
};
use super::types::{
    ActionStatus, CommandPayload, DeleteState, Disposition, HttpHeader, PutState, StateOp,
};
use super::{
    ActionCompleted, HttpResponse, PluginError, core_output, host_error, permanent, queries, reply,
};

const PREFIX: &str = "github-image-";
const SOURCE: &str = "---\nSubmitted via BroKnowMyQQBot\n";
const ASSET_PREFIX: &str = "https://github.com/user-attachments/assets/";
const MAX_ASSET_ID: usize = 128;
const BODY_LIMIT: usize = 60_000;
const TTL_MS: i64 = 10 * 60_000;
const STATE_PREFIX: &str = "github-images/";
const TIMEOUT: u64 = 15_000;

#[derive(Serialize, Deserialize)]
struct Pending {
    #[serde(default)]
    expires: i64,
    original_event: String,
    source_event: String,
    repository: String,
    number: Option<u64>,
    title: String,
    body: String,
    urls: Vec<String>,
    repository_id: Option<u64>,
    uploading: bool,
    index: usize,
}

#[derive(Deserialize)]
struct Asset {
    asset_id: String,
    mime_type: String,
}

fn markdown(number: usize, url: &str) -> String {
    format!("![图片 {number}]({url})\n\n")
}

fn valid_url(url: &str) -> bool {
    let Some(query) = url.strip_prefix("https://multimedia.nt.qq.com.cn/download") else {
        return false;
    };
    (query.is_empty() || query.starts_with('?'))
        && url.len() <= 8192
        && !url.contains(['#', '\\'])
        && !url.chars().any(|c| c.is_control() || c.is_whitespace())
}

#[derive(Debug)]
enum Failure {
    Http(u16),
    Host(ActionStatus),
    Format,
    Invalid,
    Expired,
}

fn failure(event_id: &str, stage: &str, reason: Failure) -> Output {
    let detail = match reason {
        Failure::Http(status) => format!("HTTP {status}"),
        Failure::Host(status) => format!("{status:?}"),
        Failure::Format => "仅支持 PNG、JPEG、GIF 或 WebP".into(),
        Failure::Invalid => "数据无效".into(),
        Failure::Expired => "任务已过期，请重新发送".into(),
    };
    core_output(reply(
        event_id,
        format!("{stage}失败（{detail}），未提交 Issue 或评论。"),
    ))
}

pub(super) fn validate(urls: &[String], bytes: usize) -> Result<(), &'static str> {
    if !(1..=4).contains(&urls.len()) || !urls.iter().all(|url| valid_url(url)) {
        return Err("图片地址无效或超过 4 张，未提交。");
    }
    if bytes + urls.len() * (markdown(1, ASSET_PREFIX).len() + MAX_ASSET_ID) > BODY_LIMIT {
        return Err("正文过长，请缩短正文后再添加图片。");
    }
    Ok(())
}

pub(super) fn timer(kind: &str, token: &str, expires: i64) -> Command {
    let task_id = format!("{kind}-{token}-{expires}");
    Command {
        command_id: task_id.clone(),
        idempotency_key: Some(task_id.clone()),
        deadline_ms: None,
        payload: TransferPayload::Core(CommandPayload::ScheduleCreate(
            crate::types::ScheduleCreateCommand {
                task_id,
                run_at_ms: expires,
                payload: crate::types::EncodedValue {
                    schema_version: "1.0".into(),
                    content_type: "application/json".into(),
                    data: b"null".to_vec(),
                },
            },
        )),
    }
}

pub(super) fn cleanup(task: &crate::types::ScheduleTriggered) -> Result<Output, PluginError> {
    let mut output = core_output(super::ignored());
    if let Some((token, _)) = task
        .task_id
        .strip_prefix("image-")
        .and_then(|v| v.split_once('-'))
    {
        let key = key(token);
        if let Some(state) = queries::state_get(&key).map_err(host_error)? {
            if expired(&state.value, task.scheduled_at_ms) {
                output.disposition = Disposition::Continue;
                output.state_ops.push(StateOp::Delete(DeleteState {
                    key,
                    expected_revision: Some(state.revision),
                }));
            }
        }
    }
    Ok(output)
}

pub(super) fn start(
    event_id: &str,
    command: super::Command,
    urls: Vec<String>,
) -> Result<Output, PluginError> {
    let now = queries::invocation_time_ms();
    let mut output = start_with(event_id, command, urls, now, queries::state_get)?;
    if let [StateOp::Put(put)] = output.state_ops.as_slice() {
        output.commands.insert(
            0,
            timer(
                "image",
                put.key.trim_start_matches(STATE_PREFIX),
                now.saturating_add(TTL_MS),
            ),
        );
        let entries = queries::state_scan(STATE_PREFIX, 8).map_err(host_error)?;
        let deletes = expired_entries(entries, &put.key, now);
        output.state_ops.splice(..0, deletes);
    }
    Ok(output)
}

fn expired_entries(
    entries: Vec<crate::types::StateEntry>,
    current: &str,
    now: i64,
) -> Vec<StateOp> {
    entries
        .into_iter()
        .filter(|entry| entry.key != current && expired(&entry.value, now))
        .map(|entry| {
            StateOp::Delete(DeleteState {
                key: entry.key,
                expected_revision: Some(entry.revision),
            })
        })
        .collect()
}

fn expired(value: &[u8], now: i64) -> bool {
    #[derive(Deserialize)]
    struct Expiry {
        expires: i64,
    }
    !serde_json::from_slice::<Expiry>(value).is_ok_and(|state| state.expires > now)
}

fn start_with(
    event_id: &str,
    command: super::Command,
    urls: Vec<String>,
    now: i64,
    get: impl FnOnce(&str) -> Result<Option<super::types::StateValue>, super::types::HostError>,
) -> Result<Output, PluginError> {
    let CommandPayload::HttpRequest(mut request) = command.payload else {
        return Err(permanent("expected submission request"));
    };
    let (repository, suffix) = request
        .url
        .strip_prefix("https://api.github.com/repos/")
        .and_then(|path| path.rsplit_once("/issues"))
        .ok_or_else(|| permanent("invalid submission URL"))?;
    let number = if suffix.is_empty() {
        None
    } else {
        Some(
            suffix
                .strip_prefix('/')
                .and_then(|s| s.strip_suffix("/comments"))
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| permanent("invalid comment URL"))?,
        )
    };
    #[derive(Deserialize)]
    struct Submission {
        #[serde(default)]
        title: String,
        body: String,
    }
    let submission: Submission = serde_json::from_slice(&request.body.take().unwrap_or_default())
        .map_err(|_| permanent("invalid submission body"))?;
    if let Err(reason) = validate(&urls, submission.body.len()) {
        return Ok(core_output(reply(event_id, reason)));
    }
    let pending = Pending {
        expires: now.saturating_add(TTL_MS),
        original_event: event_id.into(),
        source_event: event_id.into(),
        repository: repository.into(),
        number,
        title: submission.title,
        body: submission.body,
        urls,
        repository_id: None,
        uploading: false,
        index: 0,
    };
    request.method = "GET".into();
    request.url = format!("https://api.github.com/repos/{repository}");
    request
        .headers
        .retain(|h| !h.name.eq_ignore_ascii_case("content-type"));
    let mut hash = DefaultHasher::new();
    event_id.hash(&mut hash);
    let token = format!("{:016x}", hash.finish());
    let revision = match get(&key(&token)).map_err(host_error)? {
        Some(state) if expired(&state.value, now) => Some(state.revision),
        Some(_) => return Ok(core_output(super::ignored())),
        None => None,
    };
    pending.emit(
        &token,
        revision,
        TransferPayload::Core(CommandPayload::HttpRequest(request)),
    )
}

fn key(token: &str) -> String {
    format!("{STATE_PREFIX}{token}")
}

fn response<T: DeserializeOwned>(data: &[u8], status: u16) -> Result<T, Failure> {
    let http: HttpResponse = serde_json::from_slice(data).map_err(|_| Failure::Invalid)?;
    if http.status != status {
        return Err(Failure::Http(http.status));
    }
    serde_json::from_slice(&http.body).map_err(|_| Failure::Invalid)
}

enum Next {
    Transfer(TransferPayload),
    Submit(super::Command),
}

impl Pending {
    fn kind(&self) -> &'static str {
        if self.repository_id.is_none() {
            "http.request"
        } else if self.uploading {
            "http.upload"
        } else {
            "http.download"
        }
    }

    fn id(&self, token: &str) -> String {
        format!(
            "{PREFIX}{token}-{}-{}-{}",
            self.expires,
            self.kind(),
            self.index
        )
    }

    fn emit(
        &self,
        token: &str,
        revision: Option<u64>,
        payload: TransferPayload,
    ) -> Result<Output, PluginError> {
        let id = self.id(token);
        Ok(Output {
            disposition: Disposition::Continue,
            state_ops: vec![StateOp::Put(PutState {
                key: key(token),
                expected_revision: revision,
                value: serde_json::to_vec(self)
                    .map_err(|_| permanent("cannot save image state"))?,
            })],
            commands: vec![Command {
                idempotency_key: Some(format!("{}/{id}", self.original_event)),
                command_id: id,
                deadline_ms: Some(TIMEOUT),
                payload,
            }],
            diagnostics: vec![],
        })
    }

    fn advance(&mut self, data: &[u8]) -> Result<Next, Failure> {
        if let Some(repository_id) = self.repository_id {
            if !self.uploading {
                let asset: Asset = serde_json::from_slice(data).map_err(|_| Failure::Invalid)?;
                let mime = asset
                    .mime_type
                    .strip_prefix("image/")
                    .ok_or(Failure::Format)?;
                let extension = match mime {
                    "jpeg" => "jpg",
                    "png" | "gif" | "webp" => mime,
                    _ => return Err(Failure::Format),
                };
                if asset.asset_id.is_empty() {
                    return Err(Failure::Invalid);
                }
                self.uploading = true;
                let name = format!("image-{}.{extension}", self.index + 1);
                return Ok(Next::Transfer(TransferPayload::HttpUpload(
                    HttpUploadCommand {
                        asset_id: asset.asset_id,
                        url: format!(
                            "https://uploads.github.com/user-attachments/assets?name={name}&content_type=image%2F{mime}&repository_id={repository_id}"
                        ),
                        headers: vec![
                            HttpHeader {
                                name: "Content-Type".into(),
                                value: "application/octet-stream".into(),
                            },
                            HttpHeader {
                                name: "User-Agent".into(),
                                value: concat!(
                                    "bkmqb-plugin-github-issue/",
                                    env!("CARGO_PKG_VERSION")
                                )
                                .into(),
                            },
                        ],
                        timeout_ms: TIMEOUT,
                        max_response_bytes: 128 * 1024,
                    },
                )));
            }
            #[derive(Deserialize)]
            struct Uploaded {
                url: String,
            }
            let Uploaded { url } = response(data, 201)?;
            let id = url.strip_prefix(ASSET_PREFIX).ok_or(Failure::Invalid)?;
            if id.is_empty()
                || id.len() > MAX_ASSET_ID
                || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Err(Failure::Invalid);
            }
            let pos = self.body.rfind(SOURCE).ok_or(Failure::Invalid)?;
            self.body.insert_str(pos, &markdown(self.index + 1, &url));
            if self.body.len() > BODY_LIMIT {
                return Err(Failure::Invalid);
            }
            self.index += 1;
            self.uploading = false;
            if self.index == self.urls.len() {
                let command = super::submission_command(
                    &self.original_event,
                    &self.repository,
                    &self.title,
                    &self.body,
                    self.number,
                )
                .map_err(|_| Failure::Invalid)?;
                return Ok(Next::Submit(command));
            }
        } else {
            #[derive(Deserialize)]
            struct Repository {
                id: u64,
            }
            let repository: Repository = response(data, 200)?;
            if repository.id == 0 {
                return Err(Failure::Invalid);
            }
            self.repository_id = Some(repository.id);
        }
        let url = std::mem::take(self.urls.get_mut(self.index).ok_or(Failure::Invalid)?);
        if !valid_url(&url) {
            return Err(Failure::Invalid);
        }
        Ok(Next::Transfer(TransferPayload::HttpDownload(
            HttpDownloadCommand {
                url,
                headers: vec![],
                timeout_ms: TIMEOUT,
                max_response_bytes: 8 * 1024 * 1024,
            },
        )))
    }
}

pub(super) fn complete(
    event_id: &str,
    completion: &ActionCompleted,
) -> Result<Option<Output>, PluginError> {
    complete_with(
        event_id,
        completion,
        queries::invocation_time_ms(),
        queries::state_get,
    )
}

fn complete_with(
    event_id: &str,
    completion: &ActionCompleted,
    now: i64,
    get: impl FnOnce(&str) -> Result<Option<super::types::StateValue>, super::types::HostError>,
) -> Result<Option<Output>, PluginError> {
    if completion.kind == "schedule.create" && completion.status != ActionStatus::Succeeded {
        if let Some((token, stamp)) = completion
            .command_id
            .strip_prefix("image-")
            .and_then(|s| s.split_once('-'))
        {
            let mut output = core_output(super::ignored());
            if let Some(state) = get(&key(token)).map_err(host_error)? {
                if let Ok(p) = serde_json::from_slice::<Pending>(&state.value) {
                    if p.original_event == completion.source_event_id
                        && p.expires.to_string() == stamp
                    {
                        output =
                            failure(event_id, "定时清理注册", Failure::Host(completion.status));
                        output.state_ops.push(StateOp::Delete(DeleteState {
                            key: key(token),
                            expected_revision: Some(state.revision),
                        }));
                    }
                }
            }
            return Ok(Some(output));
        }
    }
    let Some((token, _)) = completion
        .command_id
        .strip_prefix(PREFIX)
        .and_then(|id| id.split_once('-'))
    else {
        return Ok(None);
    };
    if token.len() != 16 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(None);
    }
    let created = completion.status == ActionStatus::Succeeded
        && completion.kind == "http.upload"
        && completion
            .result_data
            .as_ref()
            .and_then(|r| serde_json::from_slice::<HttpResponse>(&r.data).ok())
            .is_some_and(|r| r.status == 201);
    let Some(state) = get(&key(token)).map_err(host_error)? else {
        return Ok(Some(core_output(super::ignored())));
    };
    if state.value.starts_with(b"{\"done\":true,") {
        return Ok(Some(core_output(super::ignored())));
    }
    let mut pending: Pending =
        serde_json::from_slice(&state.value).map_err(|_| permanent("invalid image state"))?;
    if pending.source_event != completion.source_event_id
        || pending.id(token) != completion.command_id
        || pending.kind() != completion.kind
    {
        return Ok(Some(core_output(super::ignored())));
    }
    pending.source_event = event_id.into();
    let stage = match pending.kind() {
        "http.request" => "GitHub 仓库查询",
        "http.download" => "QQ 图片下载",
        _ => "GitHub 图片上传",
    };
    let next = if pending.expires <= now {
        Err(Failure::Expired)
    } else if completion.status != ActionStatus::Succeeded {
        Err(Failure::Host(completion.status))
    } else {
        completion
            .result_data
            .as_ref()
            .ok_or(Failure::Invalid)
            .and_then(|result| pending.advance(&result.data))
    };

    let mut output = match next {
        Ok(Next::Submit(mut command)) => {
            command
                .command_id
                .push_str(&format!("-images-{}", pending.index));
            core_output(super::HandlerOutput {
                disposition: Disposition::Continue,
                state_ops: vec![],
                diagnostics: vec![],
                commands: vec![command],
            })
        }
        Ok(Next::Transfer(payload)) => {
            return pending.emit(token, Some(state.revision), payload).map(Some);
        }
        Err(reason) => {
            let mut failed = failure(event_id, stage, reason);
            warn_uploads(&mut failed, pending.index + usize::from(created));
            if completion.kind == "http.upload"
                && matches!(
                    completion.status,
                    ActionStatus::TimedOut | ActionStatus::Unknown
                )
            {
                if let TransferPayload::Core(CommandPayload::MessageReply(r)) =
                    &mut failed.commands[0].payload
                {
                    r.content
                        .push_str("本张图片的上传结果未知，GitHub 可能已保存。");
                }
            }
            failed
        }
    };
    let value = format!(r#"{{"done":true,"expires":{}}}"#, pending.expires).into_bytes();
    output.state_ops.push(StateOp::Put(PutState {
        key: key(token),
        value,
        expected_revision: Some(state.revision),
    }));
    Ok(Some(output))
}

fn warn_uploads(output: &mut Output, count: usize) {
    if count > 0 {
        if let TransferPayload::Core(CommandPayload::MessageReply(r)) =
            &mut output.commands[0].payload
        {
            r.content.push_str(&retained(count));
        }
    }
}

pub(super) fn retained(count: usize) -> String {
    format!("已有 {count} 张图片上传到 GitHub，未撤回。")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pending() -> Pending {
        Pending {
            expires: TTL_MS,
            original_event: "message".into(),
            source_event: "message".into(),
            repository: "owner/repo".into(),
            number: Some(12),
            title: String::new(),
            body: format!("正文\n\n{SOURCE}metadata"),
            urls: (1..=2)
                .map(|i| format!("https://multimedia.nt.qq.com.cn/download?id={i}"))
                .collect(),
            repository_id: None,
            uploading: false,
            index: 0,
        }
    }

    fn http(status: u16, body: serde_json::Value) -> Vec<u8> {
        serde_json::to_vec(&json!({"status":status,"body":body.to_string().into_bytes()})).unwrap()
    }

    fn comment(body: &str) -> super::super::Command {
        crate::submission_command("message", "owner/repo", "", body, Some(12)).unwrap()
    }

    #[test]
    fn abandoned_transfer_expires_without_a_completion() {
        let start = |now, state| {
            start_with("message", comment(SOURCE), pending().urls, now, |_| {
                Ok(state)
            })
            .unwrap()
        };
        let first = start(0, None);
        let [StateOp::Put(put)] = &first.state_ops[..] else {
            panic!()
        };
        let entry = || crate::types::StateEntry {
            key: put.key.clone(),
            value: put.value.clone(),
            revision: 7,
        };
        assert!(expired_entries(vec![entry()], "other", TTL_MS - 1).is_empty());
        assert!(expired_entries(vec![entry()], &put.key, TTL_MS).is_empty());
        assert!(
            matches!(&expired_entries(vec![entry()], "other", TTL_MS)[..],
            [StateOp::Delete(d)] if d.key == put.key && d.expected_revision == Some(7))
        );
        let retry = start(
            TTL_MS,
            Some(crate::types::StateValue {
                value: put.value.clone(),
                revision: 7,
            }),
        );
        assert!(
            matches!(&retry.state_ops[..], [StateOp::Put(p)] if p.expected_revision == Some(7))
        );
        assert_ne!(first.commands[0].command_id, retry.commands[0].command_id);
    }

    #[test]
    fn reserves_longest_links_before_reading_state() {
        let urls = pending().urls;
        let url = format!("{ASSET_PREFIX}{}", "a".repeat(MAX_ASSET_ID));
        let limit = BODY_LIMIT - markdown(1, &url).len() * urls.len();
        let rejected = start_with(
            "message",
            comment(&"a".repeat(limit + 1)),
            urls.clone(),
            0,
            |_| panic!(),
        )
        .unwrap();
        assert!(rejected.state_ops.is_empty());
        assert!(matches!(
            rejected.commands[0].payload,
            TransferPayload::Core(CommandPayload::MessageReply(_))
        ));
        let accepted = start_with("message", comment(&"a".repeat(limit)), urls, 0, |_| {
            Ok(None)
        })
        .unwrap();
        assert!(matches!(accepted.state_ops.as_slice(), [StateOp::Put(_)]));
    }

    #[test]
    fn round_trip_retries_reads_and_cleans_up_both_outcomes() {
        use crate::types::{EncodedValue, HostError, HostErrorCode, StateValue};
        let input = pending();
        let mut out =
            start_with("message", comment(&input.body), input.urls, 0, |_| Ok(None)).unwrap();
        let mut source = "message".to_owned();
        let mut previous = None;
        for revision in 1..=5 {
            let [StateOp::Put(put)] = out.state_ops.as_slice() else {
                panic!()
            };
            assert_eq!(
                put.expected_revision,
                (revision > 1).then_some(revision - 1)
            );
            let get = |key: &str| {
                assert_eq!(key, put.key);
                Ok(Some(StateValue {
                    revision,
                    value: put.value.clone(),
                }))
            };
            let [command] = out.commands.as_slice() else {
                panic!()
            };
            let (kind, data) = match &command.payload {
                TransferPayload::Core(CommandPayload::HttpRequest(req)) => {
                    assert_eq!(req.method, "GET");
                    assert_eq!(req.url, "https://api.github.com/repos/owner/repo");
                    ("http.request", http(200, json!({"id":42})))
                }
                TransferPayload::HttpDownload(req) => {
                    assert!(req.url.ends_with(&format!("?id={}", revision / 2)));
                    (
                        "http.download",
                        br#"{"asset_id":"asset","mime_type":"image/png"}"#.to_vec(),
                    )
                }
                TransferPayload::HttpUpload(req) => {
                    assert_eq!(req.asset_id, "asset");
                    assert!(
                        req.url
                            .ends_with("&content_type=image%2Fpng&repository_id=42")
                    );
                    assert!(
                        req.headers
                            .iter()
                            .any(|h| h.value == "application/octet-stream")
                    );
                    (
                        "http.upload",
                        http(201, json!({"url":format!("{ASSET_PREFIX}{}",revision/2)})),
                    )
                }
                _ => panic!(),
            };
            let event = format!("event-{revision}");
            if let Some(stale) = previous.as_ref() {
                let ignored = complete_with(&event, stale, 1, get).unwrap().unwrap();
                assert!(ignored.commands.is_empty() && ignored.state_ops.is_empty());
            }
            let mut receipt = ActionCompleted {
                source_event_id: source,
                source_invocation_id: "invocation".into(),
                command_id: command.command_id.clone(),
                kind: kind.into(),
                status: ActionStatus::Succeeded,
                retryable: false,
                error_code: None,
                error_message: None,
                result_data: Some(EncodedValue {
                    schema_version: "1".into(),
                    content_type: "application/json".into(),
                    data,
                }),
            };
            if revision == 5 {
                receipt.status = ActionStatus::Denied;
                receipt.error_message = Some("secret signed URL".into());
                receipt.error_code = Some("secret".into());
                let failed = complete_with(&event, &receipt, 1, get).unwrap().unwrap();
                let TransferPayload::Core(CommandPayload::MessageReply(msg)) =
                    &failed.commands[0].payload
                else {
                    panic!()
                };
                assert!(msg.content.contains("GitHub 图片上传") && msg.content.contains("Denied"));
                assert!(!msg.content.contains("secret"));
                assert!(msg.content.contains("1 张图片"));
                assert!(
                    matches!(&failed.state_ops[..], [StateOp::Put(d)] if d.key == put.key && d.expected_revision == Some(revision))
                );
                let StateOp::Put(marker) = &failed.state_ops[0] else {
                    panic!()
                };
                assert!(
                    start_with("message", comment(SOURCE), pending().urls, 2, |_| Ok(Some(
                        StateValue {
                            value: marker.value.clone(),
                            revision: 6
                        }
                    )))
                    .unwrap()
                    .commands
                    .is_empty()
                );
                receipt.status = ActionStatus::Succeeded;
                let error = complete_with(&event, &receipt, 1, |_| {
                    Err(HostError {
                        code: HostErrorCode::Transient,
                        message: "busy".into(),
                        retryable: true,
                    })
                })
                .unwrap_err();
                assert!(error.retryable);
                assert_eq!(error.code, crate::types::PluginErrorCode::Transient);
            }
            let next = complete_with(&event, &receipt, 1, get).unwrap().unwrap();
            if revision == 5 {
                assert!(
                    matches!(&next.state_ops[..], [StateOp::Put(d)] if d.key == put.key && d.expected_revision == Some(revision))
                );
            }
            if let [StateOp::Put(marker)] = next.state_ops.as_slice() {
                if revision == 5 {
                    let replay = start_with("message", comment(SOURCE), pending().urls, 10, |_| {
                        Ok(Some(StateValue {
                            value: marker.value.clone(),
                            revision: 6,
                        }))
                    })
                    .unwrap();
                    assert!(replay.commands.is_empty());
                    assert!(!String::from_utf8_lossy(&marker.value).contains("qq.com"));
                }
            }
            previous = Some(receipt);
            source = event;
            out = next;
        }
        let command = out.commands.pop().unwrap();
        assert_eq!(
            command.idempotency_key.as_deref(),
            Some("message/github-issue")
        );
        let TransferPayload::Core(CommandPayload::HttpRequest(req)) = command.payload else {
            panic!()
        };
        assert!(req.url.ends_with("/owner/repo/issues/12/comments"));
        let body: serde_json::Value = serde_json::from_slice(&req.body.unwrap()).unwrap();
        let body = body["body"].as_str().unwrap();
        assert!(body.find("assets/1").unwrap() < body.find("assets/2").unwrap());
        assert!(body.find("assets/2").unwrap() < body.find(SOURCE).unwrap());
        assert!(!body.contains("qq.com"));
    }

    #[test]
    fn rejects_untrusted_urls_and_unexpected_responses() {
        for url in [
            "https://multimedia.nt.qq.com.cn/download/../other",
            "https://multimedia.nt.qq.com.cn/download#fragment",
            "https://multimedia.nt.qq.com.cn@other.test/download",
        ] {
            assert!(!valid_url(url));
        }
        let mut state = pending();
        assert!(matches!(
            state.advance(&http(403, json!({"id":42}))),
            Err(Failure::Http(403))
        ));
        state.advance(&http(200, json!({"id":42}))).unwrap();
        assert!(matches!(
            state.advance(br#"{"asset_id":"asset","mime_type":"text/html"}"#),
            Err(Failure::Format)
        ));
        state
            .advance(br#"{"asset_id":"asset","mime_type":"image/png"}"#)
            .unwrap();
        assert!(
            state
                .advance(&http(
                    201,
                    json!({"url":"https://github.com/user-attachments/assets/id)![x](bad"})
                ))
                .is_err()
        );
        assert_eq!(state.index, 0);
    }
}
