use serde_json::Value;

pub(super) fn extract(event: &super::EventEnvelope) -> Option<String> {
    let raw = event
        .extensions
        .iter()
        .find(|extension| extension.namespace == "qq.official.raw")?;
    extract_raw(&raw.data)
}

fn extract_raw(data: &[u8]) -> Option<String> {
    let raw: Value = serde_json::from_slice(data).ok()?;
    let message = raw.get("d")?;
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
                    let marker = if file["content_type"]
                        .as_str()
                        .is_some_and(|mime| mime.starts_with("image/"))
                    {
                        "[图片]"
                    } else {
                        "[附件]"
                    };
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
