//! OpenAI Responses API client with schema fallback, retries, and response extraction.

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{env, sync::OnceLock, time::Duration};

const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);
const MAX_ERROR_BODY_CHARS: usize = 400;

pub(crate) struct Request {
    pub(crate) system: String,
    pub(crate) user: String,
    pub(crate) schema_name: String,
    pub(crate) schema: Value,
}

#[derive(Debug)]
struct AiError(String, bool, Option<OptionalField>, Option<Duration>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OptionalField {
    Format,
    Reasoning,
}

impl AiError {
    fn new(msg: impl Into<String>, retryable: bool) -> Self {
        Self(msg.into(), retryable, None, None)
    }
}
impl std::fmt::Display for AiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for AiError {}

pub(crate) fn is_retryable(error: &anyhow::Error) -> bool {
    error.downcast_ref::<AiError>().is_none_or(|e| e.1)
}
pub(crate) fn retry_delay(error: &anyhow::Error, attempt: usize) -> Duration {
    match error.downcast_ref::<AiError>() {
        Some(e) if e.1 => {
            e.3.unwrap_or(Duration::from_secs(1 << attempt.min(4)))
                .min(MAX_RETRY_DELAY)
        }
        _ => Duration::ZERO,
    }
}
fn requested_retry_delay(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let get = |name: &str| headers.get(name)?.to_str().ok()?.trim().parse::<f64>().ok();
    let secs = get("retry-after-ms")
        .map(|ms| ms / 1000.0)
        .or_else(|| get("retry-after"))?;
    Duration::try_from_secs_f64(secs).ok()
}
pub(crate) fn concurrency() -> Result<usize> {
    let n = env_positive("KITE_OPENAI_CONCURRENCY", 4, "request count")?;
    usize::try_from(n).context("Invalid request count in KITE_OPENAI_CONCURRENCY")
}
fn http_client() -> Result<&'static reqwest::Client> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(c) = CLIENT.get() {
        return Ok(c);
    }
    let b = reqwest::Client::builder().connect_timeout(Duration::from_secs(10));
    let c = b.build().context("Could not initialize the HTTP client")?;
    Ok(CLIENT.get_or_init(|| c))
}
pub(crate) async fn complete(request: &Request) -> Result<String> {
    let (cfg, client) = config_from_env()
        .and_then(|c| Ok((c, http_client()?)))
        .map_err(|e| AiError::new(format!("{e:#}"), false))?;
    let mut native_schema = true;
    let eff = first_env(&["KITE_OPENAI_REASONING_EFFORT"]).unwrap_or_else(|| "low".into());
    let mut effort = Some(eff);
    loop {
        let body = request_body(&cfg.model, request, native_schema, effort.as_deref());
        match send_responses(client, &cfg, body).await {
            Err(e) if e.2 == Some(OptionalField::Format) && native_schema => native_schema = false,
            Err(e) if e.2 == Some(OptionalField::Reasoning) && effort.is_some() => effort = None,
            other => return other.map_err(Into::into),
        }
    }
}
pub(crate) async fn complete_validated<T>(
    mut request: Request,
    attempts: usize,
    parse: impl Fn(&str) -> Result<T>,
    validate: impl Fn(&T) -> Result<()>,
    correction: &str,
) -> Result<T> {
    let input = request.user.clone();
    let (mut last_parsed, mut last_error) = (None, anyhow::anyhow!("synthesis was not attempted"));
    for attempt in 0..attempts {
        let reply = match complete(&request).await.and_then(|raw| parse(&raw)) {
            Ok(reply) => reply,
            Err(error) => {
                let (retryable, delay) = (is_retryable(&error), retry_delay(&error, attempt));
                last_error = error;
                if !retryable {
                    break;
                }
                if attempt + 1 < attempts {
                    tokio::time::sleep(delay).await;
                }
                continue;
            }
        };
        match validate(&reply) {
            Ok(()) => return Ok(reply),
            Err(error) => {
                request.user = format!(
                    "{input}\n\nYour previous reply was rejected: {error:#}.\n{correction}"
                );
                last_parsed = Some(reply);
                last_error = error;
            }
        }
    }
    last_parsed.ok_or(last_error)
}
fn request_body(model: &str, req: &Request, native_schema: bool, effort: Option<&str>) -> Value {
    let mut body = if native_schema {
        json!({
            "model": model, "instructions": req.system, "input": req.user,
            "text": { "format": { "type": "json_schema", "name": req.schema_name, "strict": true, "schema": req.schema } }
        })
    } else {
        prompt_schema_body(model, req)
    };
    if let Some(effort) = effort {
        body["reasoning"] = json!({ "effort": effort });
    }
    body
}
fn prompt_schema_body(model: &str, req: &Request) -> Value {
    let inst = format!(
        "{}\n\nRespond with a single JSON object and nothing else. It must satisfy this JSON Schema:\n{}",
        req.system, req.schema
    );
    json!({ "model": model, "instructions": inst, "input": req.user })
}
struct OpenAiConfig {
    url: String,
    model: String,
    api_key: String,
    timeout: Duration,
}
async fn send_responses(
    client: &reqwest::Client,
    cfg: &OpenAiConfig,
    body: Value,
) -> std::result::Result<String, AiError> {
    let ep = endpoint_name(&cfg.url);
    let mut req = client
        .post(&cfg.url)
        .timeout(cfg.timeout)
        .bearer_auth(&cfg.api_key)
        .json(&body);
    if url_uses_portkey(&cfg.url)
        && let Some(key) = first_env(&["PORTKEY_API_KEY"])
    {
        req = req.header("x-portkey-api-key", key);
    }
    let io_err = |what: &'static str| {
        let ep = ep.clone();
        move |e: reqwest::Error| {
            let msg = format!("{what} {ep}: {:#}", anyhow::Error::new(e.without_url()));
            AiError::new(msg, true)
        }
    };
    let resp = req.send().await.map_err(io_err("Could not reach"))?;
    let status = resp.status();
    if !status.is_success() {
        let retry_after = requested_retry_delay(resp.headers());
        let body = resp.text().await.unwrap_or_default();
        return Err(AiError(
            describe_api_failure(status, &body),
            is_retryable_status(status),
            rejected_field(status, &body),
            retry_after,
        ));
    }
    let body = resp
        .text()
        .await
        .map_err(io_err("Could not read the reply from"))?;
    let json: Value = serde_json::from_str(&body).map_err(|e| {
        let s = elide(&body, MAX_ERROR_BODY_CHARS);
        AiError::new(format!("{ep} returned a non-JSON reply ({e}): {s}"), true)
    })?;
    extract_openai_output_text(&json)
}
fn endpoint_name(url: &str) -> String {
    let Ok(mut parsed) = reqwest::Url::parse(url) else {
        return "the configured AI endpoint".into();
    };
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.to_string()
}
fn rejected_field(status: reqwest::StatusCode, body: &str) -> Option<OptionalField> {
    if status != reqwest::StatusCode::BAD_REQUEST {
        return None;
    }
    if mentions_format_rejection(body) {
        return Some(OptionalField::Format);
    }
    let param = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|j| j.pointer("/error/param")?.as_str().map(str::to_string));
    let lo = body.to_ascii_lowercase();
    let is_r = param.is_some_and(|p| p.starts_with("reasoning"))
        || (lo.contains("reasoning") && lo.contains("extra inputs are not permitted"));
    is_r.then_some(OptionalField::Reasoning)
}
fn mentions_format_rejection(body: &str) -> bool {
    let lo = body.to_ascii_lowercase();
    let is_tok = |c: char| !(c.is_ascii_alphanumeric() || c == '_');
    lo.contains("output_config.format")
        || (lo.contains("extra inputs are not permitted")
            && lo.split(is_tok).any(|w| w == "format"))
}
fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    status.is_server_error() || matches!(status.as_u16(), 408 | 409 | 425 | 429)
}
fn describe_api_failure(status: reqwest::StatusCode, body: &str) -> String {
    let detail = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|j| {
            ["/error/message", "/message", "/detail"]
                .iter()
                .find_map(|p| j.pointer(p)?.as_str().map(str::to_string))
        })
        .unwrap_or_else(|| body.trim().into());
    let detail = elide(&detail, MAX_ERROR_BODY_CHARS);
    let hint = match status.as_u16() {
        401 | 403 => " - check the API key in KITE_OPENAI_API_KEY or OPENAI_API_KEY",
        404 => " - check the model in KITE_OPENAI_MODEL and the base URL",
        429 => " - rate limited or out of quota",
        _ => "",
    };
    let sep = if detail.is_empty() { "" } else { ": " };
    format!("AI request failed ({status}){sep}{detail}{hint}")
}
fn elide(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let mut out: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}
fn host_is(url: &str, domain: &str) -> bool {
    let suf = format!(".{domain}");
    reqwest::Url::parse(url).is_ok_and(|u| {
        u.host_str()
            .is_some_and(|h| h == domain || h.ends_with(&suf))
    })
}
fn url_uses_portkey(url: &str) -> bool {
    host_is(url, "portkey.ai")
}
fn config_from_env() -> Result<OpenAiConfig> {
    let urls = [
        "KITE_OPENAI_URL",
        "KITE_OPENAI_BASE_URL",
        "OPENAI_URL",
        "OPENAI_BASE_URL",
    ];
    let base = first_env(&urls).unwrap_or_else(|| "https://api.openai.com/v1".into());
    let responses_url = format!("{}/responses", normalize_openai_base_url(&base));
    let model =
        first_env(&["KITE_OPENAI_MODEL", "OPENAI_MODEL"]).unwrap_or_else(|| "gpt-5.4".into());
    let no_key = "No OpenAI API key found in KITE_OPENAI_API_KEY, OPENAI_API_KEY, KITE_API_KEY, or OPENAI_KEY. AI_GATEWAY_API_KEY is only used together with a base URL other than OpenAI's, such as KITE_OPENAI_URL";
    let api_key = first_env(api_key_names(&responses_url)).context(no_key)?;
    let timeout = Duration::from_secs(env_positive("KITE_OPENAI_TIMEOUT_SECS", 120, "timeout")?);
    Ok(OpenAiConfig {
        url: responses_url,
        model,
        api_key,
        timeout,
    })
}
fn api_key_names(responses_url: &str) -> &'static [&'static str] {
    const NAMES: &[&str] = &[
        "KITE_OPENAI_API_KEY",
        "OPENAI_API_KEY",
        "KITE_API_KEY",
        "OPENAI_KEY",
        "AI_GATEWAY_API_KEY",
    ];
    if host_is(responses_url, "openai.com") {
        &NAMES[..4]
    } else {
        NAMES
    }
}
fn normalize_openai_base_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if let Some(s) = base
        .strip_suffix("/responses")
        .or_else(|| base.strip_suffix("/chat/completions"))
    {
        s.into()
    } else if base.ends_with("/v1") {
        base.into()
    } else {
        format!("{base}/v1")
    }
}
fn extract_openai_output_text(json: &Value) -> std::result::Result<String, AiError> {
    let fail = |msg, retry| Err(AiError::new(msg, retry));
    if let Some(err) = json.get("error").filter(|e| !e.is_null()) {
        let msg = err["message"].as_str().unwrap_or("unknown provider error");
        let d = elide(msg, MAX_ERROR_BODY_CHARS);
        let retry = matches!(
            err["code"].as_str(),
            Some("server_error" | "rate_limit_exceeded")
        );
        return fail(format!("AI response failed: {d}"), retry);
    }
    if let Some(st) = json["status"].as_str().filter(|&s| s != "completed") {
        let r = json
            .pointer("/incomplete_details/reason")
            .and_then(Value::as_str)
            .unwrap_or(st);
        let r = elide(r, MAX_ERROR_BODY_CHARS);
        return fail(format!("AI response did not complete: {r}"), false);
    }
    if let Some(text) = json["output_text"].as_str() {
        return Ok(text.into());
    }
    let mut text = String::new();
    for item in json["output"].as_array().into_iter().flatten() {
        if item["type"].as_str().is_some_and(|k| k != "message") {
            continue;
        }
        for c in item["content"].as_array().into_iter().flatten() {
            if let Some(s) = c.get("json") {
                return Ok(s.to_string());
            }
            if let Some(r) = c["refusal"].as_str() {
                let r = elide(r, MAX_ERROR_BODY_CHARS);
                return fail(format!("AI refused the request: {r}"), false);
            }
            if let Some(part) = c["text"].as_str() {
                text.push_str(part);
            }
        }
    }
    if text.is_empty()
        && let Some(c) = json
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
    {
        text.push_str(c);
    }
    if text.is_empty() {
        return fail("AI response contained no output text".into(), true);
    }
    Ok(text)
}
fn first_env(keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| {
        let v = env::var(k).ok()?;
        let t = v.trim();
        (!t.is_empty()).then(|| t.into())
    })
}
fn env_positive(key: &str, default: u64, what: &str) -> Result<u64> {
    match first_env(&[key]) {
        Some(raw) => parse_positive(&raw).with_context(|| format!("Invalid {what} in {key}")),
        None => Ok(default),
    }
}
fn parse_positive(raw: &str) -> Result<u64> {
    let value: u64 = raw.trim().parse()?;
    ensure!(value > 0, "the value must be greater than zero");
    Ok(value)
}
pub(crate) fn without_control_characters(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}
pub(crate) fn extract_json_block(raw: &str, open: char, close: char) -> Option<&str> {
    let (mut start, mut depth, mut in_str, mut esc) = (None, 0usize, false, false);
    for (idx, ch) in raw.char_indices() {
        if in_str {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            c if c == open => {
                start.get_or_insert(idx);
                depth += 1;
            }
            c if c == close && depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    return start.map(|s| &raw[s..=idx]);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{accept_ai_request, ehas, has, respond_json, serve_ai};
    use reqwest::StatusCode;

    fn send_to(url: &str) -> std::result::Result<String, AiError> {
        let cfg = OpenAiConfig {
            url: url.into(),
            model: "test-model".into(),
            api_key: "test-key".into(),
            timeout: Duration::from_secs(5),
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(send_responses(http_client().unwrap(), &cfg, json!({})))
    }
    fn local(payload: Value) -> std::result::Result<String, AiError> {
        serve_ai(
            move |l| respond_json(accept_ai_request(&l), &payload),
            |u| send_to(&format!("{u}/v1/responses")),
        )
    }

    #[test]
    fn http_responses_and_endpoint_errors() {
        let e = send_to("http://127.0.0.1:1/v1/responses").unwrap_err();
        assert!(
            e.0.to_ascii_lowercase().contains("refused") && e.1,
            "{}",
            e.0
        );
        let e = send_to("http://gateway:hunter2@127.0.0.1:1/v1/responses").unwrap_err();
        let exp = "http://127.0.0.1:1/v1/responses";
        assert!(e.0.contains(exp) && !e.0.contains("hunter2"), "{}", e.0);
        assert!(!endpoint_name("http://gateway:hunter2@127.0.0.1:99999").contains("hunter2"));
        let p = json!({ "status": "completed", "output": [{ "content": [{ "type": "output_text", "text": "{\"groups\":" }, { "type": "output_text", "text": "[]}" }] }] });
        assert_eq!(local(p).unwrap(), r#"{"groups":[]}"#);
        let e = local(json!({ "status": "failed", "error": { "code": "server_error", "message": "The provider could not complete this request" } })).unwrap_err();
        assert!(e.0.contains("The provider could not complete this request") && e.1);
        let inc = local(json!({ "status": "incomplete", "incomplete_details": { "reason": "max_output_tokens" }, "output_text": "{\"groups\":[]}" })).unwrap_err();
        assert!(inc.0.contains("max_output_tokens") && !inc.1);
        let refu = local(json!({ "status": "completed", "output": [{ "content": [{ "type": "refusal", "refusal": "Cannot process this request" }] }] })).unwrap_err();
        assert!(refu.0.contains("Cannot process this request") && !refu.1);
    }

    #[test]
    fn response_extraction_urls_and_parsing() {
        let o = api_key_names("https://api.openai.com/v1/responses");
        let g = api_key_names("https://gateway.example/v1/responses");
        assert!(!o.contains(&"AI_GATEWAY_API_KEY") && g.last() == Some(&"AI_GATEWAY_API_KEY"));
        assert!(o == &g[..4] && api_key_names("https://eu.api.openai.com/v1/responses") == o);
        let ex = extract_openai_output_text;
        let ans = r#"{"title":"feat: final answer","body":"The real body."}"#;
        let p = json!({ "status": "completed", "output": [{ "type": "reasoning", "summary": [], "content": [{ "type": "reasoning_text", "text": "A first idea would be {\"title\":\"draft\",\"body\":\"not the answer\"} [too vague]. " }] }, { "type": "message", "content": [{ "type": "output_text", "text": ans }] }] });
        assert_eq!(ex(&p).unwrap(), ans);
        let jv = json!({ "output": [{ "content": [{ "json": { "groups": [] } }] }] });
        assert_eq!(ex(&jv).unwrap(), r#"{"groups":[]}"#);
        assert_eq!(ex(&json!({ "output_text": "hello" })).unwrap(), "hello");
        let ch = json!({ "choices": [{ "message": { "content": "from proxy" } }] });
        assert_eq!(ex(&ch).unwrap(), "from proxy");
        let b1 = r#"noise "[ignore]" before [{"message":"feat: add parser","files":["src/main.rs"]}] after"#;
        let e1 = r#"[{"message":"feat: add parser","files":["src/main.rs"]}]"#;
        assert_eq!(extract_json_block(b1, '[', ']').unwrap(), e1);
        let b2 = "```json\n{\"title\":\"feat: add pr\",\"body\":\"Adds [kt pr].\"}\n```";
        let e2 = r#"{"title":"feat: add pr","body":"Adds [kt pr]."}"#;
        assert_eq!(extract_json_block(b2, '{', '}').unwrap(), e2);
        let b3 = "```json\n{\"title\":\"fix: handle \\\"}\\\" & 12\\\"\",\"body\":\"ok\"}\n```";
        let e3 = r#"{"title":"fix: handle \"}\" & 12\"","body":"ok"}"#;
        assert_eq!(extract_json_block(b3, '{', '}').unwrap(), e3);
        let (oa, pr) = ("https://api.openai.com/v1", "https://proxy.dev/v1");
        let n = |a, b| assert_eq!(normalize_openai_base_url(a), b);
        n("https://api.openai.com/v1/responses", oa);
        n("https://proxy.dev/v1/chat/completions", pr);
        n("https://api.openai.com/v1/", oa);
        n("https://proxy.dev", pr);
        assert!(parse_positive("120").unwrap() == 120 && parse_positive(" 45 ").unwrap() == 45);
        ehas(parse_positive("0"), "greater than zero");
        ehas(parse_positive("slow"), "invalid digit");
        assert!(elide("héllo", 10) == "héllo" && elide("héllo", 2) == "hé…");
        assert!(url_uses_portkey("https://example.PortKey.ai/v1/responses"));
        for u in [
            "https://api.openai.com/v1/responses",
            "https://example.com/portkey/responses",
            "https://portkey.ai.example.com/v1/responses",
        ] {
            assert!(!url_uses_portkey(u));
        }
    }

    #[test]
    fn retries_failure_hints_and_request_shaping() {
        let thr = |ra| {
            let msg = "AI request failed (429 Too Many Requests)".into();
            anyhow::Error::from(AiError(msg, true, None, ra))
        };
        assert_eq!(retry_delay(&thr(None), 0), Duration::from_secs(1));
        assert_eq!(retry_delay(&thr(None), 1), Duration::from_secs(2));
        let d = Duration::from_millis(7_500);
        assert_eq!(retry_delay(&thr(Some(d)), 0), d);
        let hr = Duration::from_secs(3_600);
        assert_eq!(retry_delay(&thr(Some(hr)), 0), MAX_RETRY_DELAY);
        let ng = anyhow::anyhow!("Model reply contained no commit groups");
        assert!(retry_delay(&ng, 1) == Duration::ZERO && is_retryable(&ng));
        let unauth = AiError::new("AI request failed (401 Unauthorized)", false);
        assert!(!is_retryable(&unauth.into()));
        let df = describe_api_failure;
        let br = StatusCode::BAD_REQUEST;
        let raw = r#"{"error":{"message":"Invalid schema for response_format 'commit_groups'.","type":"invalid_request_error"}}"#;
        let s = df(br, raw);
        has(&s, "400 Bad Request");
        has(&s, "Invalid schema for response_format 'commit_groups'.");
        let ua_raw = r#"{"error":{"message":"Incorrect API key."}}"#;
        has(&df(StatusCode::UNAUTHORIZED, ua_raw), "check the API key");
        let nf = df(StatusCode::NOT_FOUND, "<html>nope</html>");
        assert!(nf.contains("<html>nope</html>") && nf.contains("check the model"));
        let bg = df(StatusCode::BAD_GATEWAY, "");
        assert_eq!(bg, "AI request failed (502 Bad Gateway)");
        for c in [400, 401, 403, 404, 422] {
            assert!(!is_retryable_status(StatusCode::from_u16(c).unwrap()));
        }
        for c in [408, 409, 425, 429, 500, 502, 503] {
            assert!(is_retryable_status(StatusCode::from_u16(c).unwrap()));
        }
        let mut h = reqwest::header::HeaderMap::new();
        assert_eq!(requested_retry_delay(&h), None);
        h.insert("retry-after", "3".parse().unwrap());
        assert_eq!(requested_retry_delay(&h), Some(Duration::from_secs(3)));
        h.insert("retry-after-ms", "250".parse().unwrap());
        assert_eq!(requested_retry_delay(&h), Some(Duration::from_millis(250)));
        h.remove("retry-after-ms");
        let date = "Wed, 21 Oct 2026 07:28:00 GMT".parse().unwrap();
        h.insert("retry-after", date);
        assert_eq!(requested_retry_delay(&h), None);
        let fmt_err = r#"{"error":{"message":"bedrock error: The model returned the following errors: output_config.format: Extra inputs are not permitted"}}"#;
        assert!(mentions_format_rejection(fmt_err));
        let pyd = "1 validation error for ResponsesRequest\nreasoning\n  Extra inputs are not permitted [type=extra_forbidden, input_value={'effort': 'low'}, input_type=dict]\n    For further information visit https://errors.pydantic.dev/2.9/v/extra_forbidden";
        let inv = r#"{"error":{"message":"Invalid schema for response_format 'commit_groups'."}}"#;
        for b in [inv, "reasoning: Extra inputs are not permitted", pyd] {
            assert!(!mentions_format_rejection(b));
        }
        let p = r#"{"error": {"message": "Unsupported parameter: 'reasoning.effort' is not supported with this model.", "type": "invalid_request_error", "param": "reasoning.effort", "code": "unsupported_parameter"}}"#;
        let v = r#"{"error": {"message": "Unsupported value: 'none' is not supported with the 'gpt-5-mini' model.", "type": "invalid_request_error", "param": "reasoning.effort", "code": "unsupported_value"}}"#;
        for b in [pyd, p, v, "reasoning: Extra inputs are not permitted"] {
            assert_eq!(rejected_field(br, b), Some(OptionalField::Reasoning));
        }
        let bed = "bedrock error: output_config.format: Extra inputs are not permitted";
        assert_eq!(rejected_field(br, bed), Some(OptionalField::Format));
        let sch = r#"{"error": {"message": "Invalid schema", "param": "text.format.schema"}}"#;
        assert!(rejected_field(br, sch).is_none());
        assert!(rejected_field(StatusCode::UNAUTHORIZED, p).is_none());
        let req = Request {
            system: "You are terse.".into(),
            user: "Group the files.".into(),
            schema_name: "commit_groups".into(),
            schema: json!({ "type": "object" }),
        };
        let full = request_body("gpt-5.4", &req, true, Some("low"));
        assert!(full["reasoning"] == json!({ "effort": "low" }) && full.get("text").is_some());
        let stripped = request_body("gpt-4.1-mini", &req, false, None);
        assert!(stripped.get("reasoning").is_none() && stripped.get("text").is_none());
        let body = prompt_schema_body("@bedrock-au/au.anthropic.claude-opus-4-8", &req);
        let i = body["instructions"].as_str().unwrap();
        assert!(body.get("text").is_none() && i.contains("You are terse."));
        assert!(i.contains("JSON Schema") && i.contains("\"type\":\"object\""));
    }
}
