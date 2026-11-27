use crate::proxy::ProxyError;
use http::{HeaderMap, HeaderValue};
use serde_json::{Map, Value};

pub(crate) const PROVIDER_ID: &str = "bytedance-modelhub-official-cli";
pub(crate) const SUPPORTED_MODEL: &str = "gpt-5.6-sol";
const MAX_CODEX_IDENTITY_BYTES: usize = 256;

/// Convert Codex's stable task identity into ModelHub's documented sticky-account key.
pub(crate) fn apply_sticky_session_headers(
    inbound: &HeaderMap,
    outbound: &mut HeaderMap,
) -> Result<(), ProxyError> {
    let session = required_identity(
        inbound,
        &["session-id", "session_id", "x-session-id"],
        "session",
    )?;
    let thread = required_identity(inbound, &["thread-id", "thread_id"], "thread")?;
    let session_text = session
        .to_str()
        .map_err(|_| ProxyError::InvalidRequest("ModelHub session header is not UTF-8".into()))?;

    let mut extra = parse_extra_object(outbound)?;
    extra.insert(
        "session_id".to_string(),
        Value::String(session_text.to_string()),
    );
    let extra = HeaderValue::from_str(&Value::Object(extra).to_string())
        .map_err(|_| ProxyError::ConfigError("ModelHub extra header is invalid".into()))?;

    outbound.remove("session-id");
    outbound.remove("thread-id");
    outbound.insert("session_id", session);
    outbound.insert("thread_id", thread);
    outbound.insert("extra", extra);
    log::info!(
        "[ModelHubCompat] sticky_session=true session_present=true thread_present=true extra_merged=true"
    );
    Ok(())
}

/// This local ModelHub credential is provisioned only for Sol. Pin background
/// metadata/suggestion requests too, so Codex Desktop cannot repeatedly retry
/// unavailable Luna or Terra models advertised by its general model catalog.
pub(crate) fn pin_supported_model(body: &mut Value) -> Option<String> {
    let requested = body.get("model").and_then(Value::as_str)?;
    if requested == SUPPORTED_MODEL {
        return None;
    }
    let previous = requested.to_string();
    body["model"] = Value::String(SUPPORTED_MODEL.to_string());
    Some(previous)
}

pub(crate) fn is_invalid_encrypted_content_error(error: &ProxyError) -> bool {
    let ProxyError::UpstreamError {
        status: 400,
        body: Some(body),
    } = error
    else {
        return false;
    };

    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    if value.pointer("/error/code").and_then(Value::as_str) == Some("invalid_encrypted_content") {
        return true;
    }

    value
        .pointer("/error/message")
        .and_then(Value::as_str)
        .and_then(|message| message.split(';').next())
        .and_then(|field| field.split_once(':'))
        .is_some_and(|(label, code)| {
            label.trim().eq_ignore_ascii_case("code") && code.trim() == "invalid_encrypted_content"
        })
}

/// Remove only opaque Responses state that the upstream explicitly rejected.
/// Function calls and outputs remain paired so the retry can continue the turn.
pub(crate) fn remove_rejected_encrypted_state_items(body: &mut Value) -> usize {
    let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return 0;
    };

    let before = input.len();
    input.retain(|item| {
        let item_type = item.get("type").and_then(Value::as_str);
        !matches!(item_type, Some("reasoning" | "compaction"))
            || item.get("encrypted_content").is_none()
    });
    before.saturating_sub(input.len())
}

fn required_identity(
    headers: &HeaderMap,
    names: &[&str],
    label: &str,
) -> Result<HeaderValue, ProxyError> {
    for name in names {
        let Some(value) = headers.get(*name) else {
            continue;
        };
        let Ok(text) = value.to_str() else {
            continue;
        };
        if !text.is_empty() && text.len() <= MAX_CODEX_IDENTITY_BYTES {
            return Ok(value.clone());
        }
    }
    Err(ProxyError::InvalidRequest(format!(
        "ModelHub Codex request is missing a valid {label} header"
    )))
}

fn parse_extra_object(headers: &HeaderMap) -> Result<Map<String, Value>, ProxyError> {
    let Some(value) = headers.get("extra") else {
        return Ok(Map::new());
    };
    let text = value
        .to_str()
        .map_err(|_| ProxyError::ConfigError("ModelHub extra header is not UTF-8".into()))?;
    let value: Value = serde_json::from_str(text)
        .map_err(|_| ProxyError::ConfigError("ModelHub extra header must be valid JSON".into()))?;
    value.as_object().cloned().ok_or_else(|| {
        ProxyError::ConfigError("ModelHub extra header must be a JSON object".into())
    })
}

#[cfg(test)]
mod tests {
    use super::{
        apply_sticky_session_headers, is_invalid_encrypted_content_error, pin_supported_model,
        remove_rejected_encrypted_state_items, SUPPORTED_MODEL,
    };
    use crate::proxy::ProxyError;
    use http::HeaderMap;
    use serde_json::{json, Value};

    const SESSION_ID: &str = "67e55044-10b1-426f-9247-bb680e5fe0c7";
    const THREAD_ID: &str = "77e55044-10b1-426f-9247-bb680e5fe0c8";

    #[test]
    fn unavailable_catalog_models_are_pinned_to_sol() {
        let mut luna = json!({"model": "gpt-5.6-luna", "input": "hello"});
        assert_eq!(
            pin_supported_model(&mut luna).as_deref(),
            Some("gpt-5.6-luna")
        );
        assert_eq!(luna["model"], SUPPORTED_MODEL);

        let mut sol = json!({"model": SUPPORTED_MODEL, "input": "hello"});
        assert_eq!(pin_supported_model(&mut sol), None);
        assert_eq!(sol["model"], SUPPORTED_MODEL);
    }

    #[test]
    fn codex_identity_becomes_modelhub_sticky_session() {
        let mut inbound = HeaderMap::new();
        inbound.insert("session-id", SESSION_ID.parse().unwrap());
        inbound.insert("thread-id", THREAD_ID.parse().unwrap());
        let mut outbound = inbound.clone();
        outbound.insert("extra", r#"{"region":"internal"}"#.parse().unwrap());

        apply_sticky_session_headers(&inbound, &mut outbound).unwrap();

        assert_eq!(outbound.get("session_id").unwrap(), SESSION_ID);
        assert_eq!(outbound.get("thread_id").unwrap(), THREAD_ID);
        assert!(outbound.get("session-id").is_none());
        assert!(outbound.get("thread-id").is_none());
        let extra: Value =
            serde_json::from_str(outbound.get("extra").unwrap().to_str().unwrap()).unwrap();
        assert_eq!(
            extra,
            json!({"region": "internal", "session_id": SESSION_ID})
        );
    }

    #[test]
    fn missing_sticky_identity_fails_closed() {
        let inbound = HeaderMap::new();
        let mut outbound = HeaderMap::new();
        assert!(matches!(
            apply_sticky_session_headers(&inbound, &mut outbound),
            Err(ProxyError::InvalidRequest(_))
        ));
    }

    #[test]
    fn detects_modelhub_wrapped_invalid_encrypted_content() {
        let error = ProxyError::UpstreamError {
            status: 400,
            body: Some(
                r#"{"error":{"message":"code: invalid_encrypted_content; message: opaque content could not be verified","type":"invalid_request_error","code":"-4003"}}"#
                    .to_string(),
            ),
        };
        assert!(is_invalid_encrypted_content_error(&error));

        let other = ProxyError::UpstreamError {
            status: 400,
            body: Some(r#"{"error":{"code":"invalid_request"}}"#.to_string()),
        };
        assert!(!is_invalid_encrypted_content_error(&other));
    }

    #[test]
    fn rejected_state_cleanup_preserves_tool_pair_and_visible_reasoning() {
        let mut body = json!({
            "input": [
                {"type": "reasoning", "id": "rs_1", "encrypted_content": "opaque-1"},
                {"type": "compaction", "id": "cmp_1", "encrypted_content": "opaque-2"},
                {"type": "reasoning", "id": "rs_2", "summary": []},
                {"type": "function_call", "call_id": "call_1", "name": "read", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "call_1", "output": "ok"},
                {"type": "message", "role": "user", "content": "continue"}
            ]
        });

        assert_eq!(remove_rejected_encrypted_state_items(&mut body), 2);
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 4);
        assert_eq!(input[0]["id"], "rs_2");
        assert_eq!(input[1]["call_id"], "call_1");
        assert_eq!(input[2]["call_id"], "call_1");
        assert_eq!(input[3]["content"], "continue");
    }
}
