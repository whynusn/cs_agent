//! Extract whitelisted attachment metadata from Qianniu memory records.
//!
//! Platform URLs may carry session credentials in query strings, fragments or
//! userinfo. Only the scheme, host and path are retained; the collector never
//! fetches attachment URLs and never copies raw message payloads.

use serde_json::{json, Value};

use crate::normalize::msgpack::Value as MsgpackValue;

const MAX_ATTACHMENTS: usize = 8;
const MAX_URI_CHARS: usize = 2048;
const MAX_FILE_NAME_CHARS: usize = 200;
const MAX_DEPTH: usize = 6;

/// Explicit attachment URL keys found in MessagePack maps (lower-case keys).
const EXPLICIT_MSGPACK_KEYS: [(&str, bool); 12] = [
    ("picurl", true),
    ("pic_url", true),
    ("imageurl", true),
    ("image_url", true),
    ("imgurl", true),
    ("img_url", true),
    ("fileurl", false),
    ("file_url", false),
    ("downloadurl", false),
    ("download_url", false),
    ("attachmenturl", false),
    ("attachment_url", false),
];

/// Explicit attachment URL keys found in JSON-like memory records.
const EXPLICIT_JSON_KEYS: [(&str, bool); 12] = [
    ("picUrl", true),
    ("pic_url", true),
    ("imageUrl", true),
    ("image_url", true),
    ("imgUrl", true),
    ("img_url", true),
    ("fileUrl", false),
    ("file_url", false),
    ("downloadUrl", false),
    ("download_url", false),
    ("attachmentUrl", false),
    ("attachment_url", false),
];

/// Keep only non-credentialed http(s)/file URIs without query or fragment.
pub fn sanitize_uri(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_URI_CHARS
        || trimmed
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return None;
    }
    let scheme_end = trimmed.find("://")?;
    let scheme = trimmed[..scheme_end].to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "file") {
        return None;
    }
    let mut rest = &trimmed[scheme_end + 3..];
    let cut = rest.find(['?', '#']).unwrap_or(rest.len());
    rest = &rest[..cut];
    if rest.is_empty() {
        return None;
    }
    if scheme == "file" {
        let mut path = rest.to_string();
        if !path.starts_with('/') {
            path.insert(0, '/');
        }
        return Some(format!("file://{path}"));
    }
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    // Drop any userinfo (`user:password@`) before retaining the host.
    let host = authority.rsplit('@').next().unwrap_or("");
    if host.is_empty() || host.contains('\\') || path.contains('\\') {
        return None;
    }
    Some(format!("{scheme}://{host}{path}"))
}

/// Extract normalized attachments from a decoded MessagePack content tree.
pub fn attachments_from_msgpack(root: &MsgpackValue, message_id: &str) -> Vec<Value> {
    let mut attachments: Vec<Value> = Vec::new();
    collect_msgpack(root, message_id, &mut attachments, 0, "");
    attachments
}

/// Extract normalized attachments from a JSON-like memory window.
pub fn attachments_from_json_text(
    text: &str,
    message_id: &str,
    include_generic: bool,
    image_hint: bool,
) -> Vec<Value> {
    let mut attachments: Vec<Value> = Vec::new();
    let mut keys: Vec<(&str, bool)> = EXPLICIT_JSON_KEYS.to_vec();
    if include_generic {
        keys.extend([
            ("url", image_hint),
            ("uri", image_hint),
            ("src", image_hint),
        ]);
    }
    for (key, key_image_hint) in keys {
        if attachments.len() >= MAX_ATTACHMENTS {
            break;
        }
        let needle = format!("\"{key}\"");
        let mut search = 0usize;
        while attachments.len() < MAX_ATTACHMENTS {
            let Some(relative) = text[search..].find(&needle) else {
                break;
            };
            let position = search + relative;
            search = position + needle.len();
            let after = &text[search..];
            let Some(colon) = after.find(':') else {
                continue;
            };
            if colon > 16 {
                continue;
            }
            let Some(raw) = quoted_value_after_colon(&after[colon + 1..]) else {
                continue;
            };
            let raw_uri = unescape_json_string(&raw);
            let Some(attachment) = build_attachment(
                message_id,
                attachments.len(),
                &raw_uri,
                None,
                None,
                key_image_hint || image_hint,
            ) else {
                continue;
            };
            let Some(uri) = attachment.get("uri").and_then(Value::as_str) else {
                continue;
            };
            if attachments
                .iter()
                .any(|item| item.get("uri").and_then(Value::as_str) == Some(uri))
            {
                continue;
            }
            attachments.push(attachment);
        }
    }
    attachments
}

fn collect_msgpack(
    value: &MsgpackValue,
    message_id: &str,
    attachments: &mut Vec<Value>,
    depth: usize,
    context: &str,
) {
    if depth > MAX_DEPTH || attachments.len() >= MAX_ATTACHMENTS {
        return;
    }
    match value {
        MsgpackValue::Map(entries) => {
            if msgpack_map_is_identity(entries) {
                return;
            }
            let mut explicit_uri: Option<(&str, bool)> = None;
            let mut generic_uri: Option<&str> = None;
            let mut declared_type: Option<String> = None;
            let mut file_name: Option<String> = None;
            let mut marker = false;
            for (key, field) in entries {
                let Some(key) = key.as_str() else {
                    continue;
                };
                let lower = key.to_ascii_lowercase();
                if let Some(text) = field.as_str() {
                    if let Some((_, image_hint)) = EXPLICIT_MSGPACK_KEYS
                        .iter()
                        .find(|(candidate, _)| candidate.eq_ignore_ascii_case(&lower))
                    {
                        if explicit_uri.is_none() {
                            explicit_uri = Some((text, *image_hint));
                        }
                    } else if matches!(lower.as_str(), "uri" | "url" | "src") {
                        if generic_uri.is_none() {
                            generic_uri = Some(text);
                        }
                    } else if matches!(
                        lower.as_str(),
                        "content_type" | "contenttype" | "mime_type" | "mimetype"
                    ) {
                        if declared_type.is_none() {
                            declared_type = Some(text.to_string());
                        }
                        marker = true;
                    } else if matches!(lower.as_str(), "file_name" | "filename" | "name") {
                        if file_name.is_none() {
                            file_name = Some(text.to_string());
                        }
                        marker = true;
                    } else if matches!(
                        lower.as_str(),
                        "attachment_id"
                            | "attachmentid"
                            | "fileid"
                            | "file_id"
                            | "mediaid"
                            | "media_id"
                    ) {
                        marker = true;
                    }
                } else if matches!(lower.as_str(), "width" | "height")
                    && matches!(field, MsgpackValue::Int(_))
                {
                    marker = true;
                }
            }
            let chosen = if let Some((uri, image_hint)) = explicit_uri {
                Some((uri, image_hint))
            } else if let Some(uri) = generic_uri {
                let context_hint = context_is_attachment_like(context);
                if marker || context_hint || !msgpack_map_has_text(entries) {
                    Some((uri, context_hint))
                } else {
                    None
                }
            } else {
                None
            };
            if let Some((uri, image_hint)) = chosen {
                if let Some(attachment) = build_attachment(
                    message_id,
                    attachments.len(),
                    uri,
                    declared_type.as_deref(),
                    file_name.as_deref(),
                    image_hint,
                ) {
                    if let Some(normalized_uri) = attachment.get("uri").and_then(Value::as_str) {
                        if !attachments.iter().any(|item| {
                            item.get("uri").and_then(Value::as_str) == Some(normalized_uri)
                        }) {
                            attachments.push(attachment);
                        }
                    }
                }
            }
            for (key, child) in entries {
                let child_context = key
                    .as_str()
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_else(|| context.to_string());
                collect_msgpack(child, message_id, attachments, depth + 1, &child_context);
                if attachments.len() >= MAX_ATTACHMENTS {
                    return;
                }
            }
        }
        MsgpackValue::Array(items) => {
            for item in items {
                collect_msgpack(item, message_id, attachments, depth + 1, context);
                if attachments.len() >= MAX_ATTACHMENTS {
                    return;
                }
            }
        }
        _ => {}
    }
}

fn msgpack_map_is_identity(entries: &[(MsgpackValue, MsgpackValue)]) -> bool {
    entries.iter().any(|(key, _)| {
        key.as_str().is_some_and(|key| {
            matches!(
                key.to_ascii_lowercase().as_str(),
                "sender_nick"
                    | "receiver_nick"
                    | "sender"
                    | "receiver"
                    | "avatar"
                    | "avatarurl"
                    | "usericon"
            )
        })
    })
}

fn msgpack_map_has_text(entries: &[(MsgpackValue, MsgpackValue)]) -> bool {
    entries.iter().any(|(key, field)| {
        let is_text_key = matches!(key, MsgpackValue::Int(1))
            || key.as_str().is_some_and(|key| {
                matches!(
                    key.to_ascii_lowercase().as_str(),
                    "text" | "content" | "message" | "msg"
                )
            });
        is_text_key && field.as_str().is_some_and(|text| !text.trim().is_empty())
    })
}

fn context_is_attachment_like(context: &str) -> bool {
    matches!(
        context,
        "image" | "pic" | "img" | "file" | "attachment" | "media"
    ) || context.starts_with("image_")
        || context.starts_with("pic_")
        || context.starts_with("img_")
        || context.starts_with("file_")
        || context.starts_with("attachment_")
        || context.ends_with("image")
        || context.ends_with("pic")
        || context.ends_with("file")
        || context.ends_with("attachment")
}

fn build_attachment(
    message_id: &str,
    index: usize,
    raw_uri: &str,
    declared_type: Option<&str>,
    file_name: Option<&str>,
    image_hint: bool,
) -> Option<Value> {
    let uri = sanitize_uri(raw_uri)?;
    let content_type = infer_content_type(&uri, declared_type, image_hint);
    let mut attachment = json!({
        "attachment_id": stable_attachment_id(message_id, index, &uri),
        "content_type": content_type,
        "uri": uri,
    });
    if let Some(name) = clean_file_name(file_name) {
        if let Some(object) = attachment.as_object_mut() {
            object.insert("file_name".to_string(), Value::String(name));
        }
    }
    Some(attachment)
}

fn stable_attachment_id(message_id: &str, index: usize, uri: &str) -> String {
    let first = fnv1a64(
        format!("{message_id}|{index}|{uri}").as_bytes(),
        0xcbf2_9ce4_8422_2325,
    );
    let second = fnv1a64(
        format!("{uri}|{message_id}|{index}").as_bytes(),
        0x8422_2325_cbf2_9ce4,
    );
    format!("att_{first:016x}{second:016x}")
}

fn fnv1a64(bytes: &[u8], seed: u64) -> u64 {
    let mut hash = seed;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn infer_content_type(uri: &str, declared: Option<&str>, image_hint: bool) -> String {
    if let Some(declared) = declared {
        let normalized = declared
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if normalized.len() <= 100
            && (normalized.starts_with("image/")
                || normalized.starts_with("application/")
                || normalized.starts_with("video/"))
        {
            return normalized;
        }
    }
    let lower = uri.to_ascii_lowercase();
    let path = lower.split('?').next().unwrap_or(&lower);
    for (suffix, content_type) in [
        (".png", "image/png"),
        (".webp", "image/webp"),
        (".gif", "image/gif"),
        (".bmp", "image/bmp"),
        (".jpg", "image/jpeg"),
        (".jpeg", "image/jpeg"),
        (".mp4", "video/mp4"),
        (".pdf", "application/pdf"),
    ] {
        if path.ends_with(suffix) {
            return content_type.to_string();
        }
    }
    if image_hint {
        "image/jpeg".to_string()
    } else {
        "application/octet-stream".to_string()
    }
}

fn clean_file_name(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.chars().any(|character| character.is_control()) {
        return None;
    }
    Some(trimmed.chars().take(MAX_FILE_NAME_CHARS).collect())
}

fn quoted_value_after_colon(text: &str) -> Option<String> {
    let rest = text.trim_start();
    if !rest.starts_with('"') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut index = 1usize;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return Some(rest[1..index].to_string()),
            _ => index += 1,
        }
    }
    None
}

fn unescape_json_string(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(character) = chars.next() {
        if character == '\\' {
            match chars.next() {
                Some('/') => output.push('/'),
                Some('\\') => output.push('\\'),
                Some(other) => {
                    output.push('\\');
                    output.push(other);
                }
                None => output.push('\\'),
            }
        } else {
            output.push(character);
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_urls_and_rejects_unsafe_schemes() {
        assert_eq!(
            sanitize_uri("https://user:secret@cdn.example.invalid/a/b.jpg?sessionkey=x#frag"),
            Some("https://cdn.example.invalid/a/b.jpg".to_string())
        );
        assert_eq!(
            sanitize_uri("file:///fixtures/scratch.jpg?token=secret"),
            Some("file:///fixtures/scratch.jpg".to_string())
        );
        assert_eq!(sanitize_uri("data:image/png;base64,AAAA"), None);
        assert_eq!(sanitize_uri("javascript:alert(1)"), None);
        assert_eq!(sanitize_uri("https:///missing-host"), None);
    }

    #[test]
    fn attachment_ids_are_stable_and_bounded() {
        let first = stable_attachment_id("mid-1", 0, "https://cdn.example.invalid/a.jpg");
        let replay = stable_attachment_id("mid-1", 0, "https://cdn.example.invalid/a.jpg");
        assert_eq!(first, replay);
        assert_eq!(first.len(), 36);
        assert!(first.starts_with("att_"));
        assert_ne!(
            first,
            stable_attachment_id("mid-2", 0, "https://cdn.example.invalid/a.jpg")
        );
    }
}
