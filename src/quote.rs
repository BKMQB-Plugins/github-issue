use serde_json::Value;
fn message(event: &super::EventEnvelope) -> Option<Value> {
    let Some(ext) = event
        .extensions
        .iter()
        .find(|e| e.namespace == "qq.official.raw")
    else {
        return Some(Value::Null);
    };
    let mut raw: Value = serde_json::from_slice(&ext.data).ok()?;
    let d = raw.get_mut("d").filter(|d| d.is_object())?;
    let parallel = &d["parallel_message"];
    if !parallel.is_null() && !parallel.is_object() {
        return None;
    }
    let lists = [
        &d["msg_elements"],
        &parallel["msg_elements"],
        &parallel["msg_nodes"],
    ];
    if lists.iter().any(|v| !v.is_null() && !v.is_array()) {
        return None;
    }
    for item in std::iter::once(&*d).chain(lists.into_iter().filter_map(Value::as_array).flatten())
    {
        if !item.is_object()
            || (!item["message_type"].is_null() && !item["message_type"].is_u64())
            || (!item["content"].is_null() && !item["content"].is_string())
        {
            return None;
        }
        if !item["attachments"].is_null() {
            for f in item["attachments"].as_array()? {
                if !f.is_object()
                    || (!f["content_type"].is_null() && !f["content_type"].is_string())
                    || (!f["url"].is_null() && !f["url"].is_string())
                {
                    return None;
                }
            }
        }
    }
    Some(d.take())
}

pub(super) fn parts(event: &super::EventEnvelope) -> Option<(Option<String>, Vec<String>)> {
    let d = message(event)?;
    Some((extract_message(&d), image_urls(&d)))
}

fn image_urls(message: &Value) -> Vec<String> {
    let mut urls = Vec::new();
    let parallel = &message["parallel_message"];
    let elements = [&message["msg_elements"], &parallel["msg_elements"]]
        .into_iter()
        .filter_map(Value::as_array)
        .flatten()
        .filter(|e| e["message_type"] == 103);
    let quoted = elements
        .chain(parallel["msg_nodes"].as_array().into_iter().flatten())
        .filter(|_| message["message_type"] == 103);
    for item in std::iter::once(message).chain(quoted) {
        for file in item["attachments"].as_array().into_iter().flatten() {
            if !image(file) {
                continue;
            }
            // An empty URL makes the entire transfer fail validation before publishing.
            let url = file["url"].as_str().unwrap_or_default();
            if !urls.iter().any(|u| u == url) {
                urls.push(url.to_owned());
                if urls.len() > 4 {
                    return urls;
                }
            }
        }
    }
    urls
}

#[test]
fn direct_and_quoted_images_preserve_order() {
    let file = serde_json::json!({"content_type":"image/png","url":"first"});
    let d = serde_json::json!({"message_type":103,"attachments":[file],
        "msg_elements":[{"message_type":103,"attachments":[file,{"content_type":"image/jpeg","url":"second"}]}]});
    assert_eq!(image_urls(&d), ["first", "second"]);
}

#[test]
fn nested_images_and_invalid_attachments_are_not_lost() {
    use serde_json::json;
    let image = json!({"content_type":"image/jpeg","url":"url"});
    let missing = json!({"content_type":"image/png"});
    for key in ["msg_nodes", "msg_elements"] {
        let d = json!({"message_type":103,"parallel_message":{(key):[{"message_type":103,"attachments":[image]}]}});
        assert_eq!(image_urls(&d), ["url"]);
    }
    assert_eq!(image_urls(&json!({"attachments":[missing]})), [""]);
    assert_eq!(
        image_urls(&json!({"attachments":[image,missing]})),
        ["url", ""]
    );
}

fn image(file: &Value) -> bool {
    file["content_type"]
        .as_str()
        .and_then(|m| m.get(..6))
        .is_some_and(|p| p.eq_ignore_ascii_case("image/"))
}

#[cfg(test)]
fn extract_raw(data: &[u8]) -> Option<String> {
    let raw: Value = serde_json::from_slice(data).ok()?;
    extract_message(&raw["d"])
}

fn extract_message(message: &Value) -> Option<String> {
    if message.get("message_type")?.as_u64()? != 103 {
        return None;
    }

    // Nodes already include media placeholders. Elements can repeat the same quote.
    let parallel = message.get("parallel_message");
    parallel
        .and_then(|p| contents(p.get("msg_nodes")?, false))
        .or_else(|| parallel.and_then(|p| contents(p.get("msg_elements")?, true)))
        .or_else(|| contents(message.get("msg_elements")?, true))
}

fn contents(items: &Value, elements: bool) -> Option<String> {
    let lines = items
        .as_array()?
        .iter()
        .filter(|item| !elements || item["message_type"] == 103)
        .filter_map(|item| {
            let text = item["content"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_default();
            let mut line = String::new();
            if elements || text.is_empty() {
                for file in item["attachments"].as_array().into_iter().flatten() {
                    let marker = if image(file) { "[图片]" } else { "[附件]" };
                    line.push_str(marker);
                }
            }
            line.push_str(text);
            (!line.is_empty()).then_some(line)
        })
        .collect::<Vec<_>>();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn quote(message: Value) -> Option<String> {
        extract_raw(&serde_json::to_vec(&json!({"d": message})).unwrap())
    }

    #[test]
    fn prefers_nodes_with_placeholders_over_duplicate_elements() {
        let message = json!({
            "message_type": 103,
            "content": "/issue title",
            "parallel_message": {"msg_nodes": [
                {"message_type": 0, "content": "[图片]文本"},
                {"content": "[聊天记录]"}
            ]},
            "msg_elements": [{"message_type": 103, "content": "文本",
                "attachments": [{"url": "https://private.example"}]}]
        });
        assert_eq!(quote(message).as_deref(), Some("[图片]文本\n[聊天记录]"));
    }

    #[test]
    fn fallback_reads_only_quoted_element_content() {
        let message = json!({
            "message_type": 103,
            "msg_elements": [
                {"message_type": 0, "content": "/issue title"},
                {"message_type": 103, "msg_idx": "123", "content": "原文",
                 "attachments": [{"url": "https://private.example"}]}
            ]
        });
        assert_eq!(quote(message).as_deref(), Some("[附件]原文"));
    }

    #[test]
    fn keeps_indentation_and_hides_attachment_urls() {
        let message = json!({"message_type":103,"msg_elements":[
            {"message_type":103,"content":"    first\n    second"},
            {"message_type":103,"content":"","attachments":[{"content_type":"image/png","url":"https://private.example"},{"content_type":"application/pdf"}]},
            {"message_type":103,"content":"说明","attachments":[{"content_type":"image/jpeg"}]}
        ]});
        assert_eq!(
            quote(message).as_deref(),
            Some("    first\n    second\n[图片][附件]\n[图片]说明")
        );
    }

    #[test]
    fn ignores_malformed_empty_and_unquoted_messages() {
        assert_eq!(extract_raw(b"{"), None);
        assert_eq!(
            quote(json!({"message_type": 103, "content": "/issue title"})),
            None
        );
        assert_eq!(
            quote(json!({"message_type": 0, "parallel_message": {
                "msg_nodes": [{"content": "/issue title"}]
            }})),
            None
        );
    }
}

#[test]
fn duplicates_at_limit_do_not_hide_a_fifth_image() {
    use serde_json::json;
    let file = |i| json!({"content_type":"Image/PNG","url":format!("{i}")});
    let mut d = json!({"message_type":103,"attachments":[file(1),file(2),file(3),file(4)],
        "msg_elements":[{"message_type":103,"attachments":[file(1)]}]});
    assert_eq!(image_urls(&d), ["1", "2", "3", "4"]);
    d["msg_elements"][0]["attachments"] = json!([file(1), file(5), file(6)]);
    assert_eq!(image_urls(&d), ["1", "2", "3", "4", "5"]);
}

pub(super) fn mixed_terminator(event: &super::EventEnvelope) -> bool {
    message(event).is_none_or(|d| {
        let p = &d["parallel_message"];
        d["message_type"] == 103
            || [
                &d["attachments"],
                &d["msg_elements"],
                &p["msg_nodes"],
                &p["msg_elements"],
            ]
            .into_iter()
            .any(|v| v.as_array().is_some_and(|a| !a.is_empty()))
    })
}
