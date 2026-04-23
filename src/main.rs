use rand::RngExt;
use rand::distr::Alphanumeric;
use rouille::{Request, Response};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::env;
use std::io::Read;
use std::process;
use std::time::{SystemTime, UNIX_EPOCH};

const DEFAULT_BIND_ADDR: &str = "0.0.0.0:8080";
const DEFAULT_TIMEOUT_SECS: u64 = 10;
const TELEGRAM_TEXT_LIMIT: usize = 4000;

type AppResult<T> = Result<T, ApiError>;

#[derive(Debug, Clone)]
struct AppConfig {
    bind_addr: String,
    telegram_token: String,
    default_chat_id: Option<String>,
    chat_map: HashMap<String, String>,
    telegram_timeout_secs: u64,
}

impl AppConfig {
    fn from_env() -> Result<Self, String> {
        let bind_addr = env::var("NT_BIND_ADDR")
            .or_else(|_| env::var("BIND_ADDR"))
            .unwrap_or_else(|_| DEFAULT_BIND_ADDR.to_string());
        let telegram_token = env::var("NT_TELEGRAM_BOT_TOKEN")
            .or_else(|_| env::var("TELEGRAM_BOT_TOKEN"))
            .map_err(|_| {
                "missing NT_TELEGRAM_BOT_TOKEN or TELEGRAM_BOT_TOKEN environment variable"
                    .to_string()
            })?;
        let default_chat_id = env::var("NT_TELEGRAM_DEFAULT_CHAT_ID")
            .ok()
            .and_then(|value| clean_optional(Some(value)));
        let chat_map = parse_chat_map(env::var("NT_TELEGRAM_CHAT_MAP").ok())?;
        let telegram_timeout_secs = env::var("NT_TELEGRAM_TIMEOUT_SECS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(DEFAULT_TIMEOUT_SECS);

        Ok(Self {
            bind_addr,
            telegram_token,
            default_chat_id,
            chat_map,
            telegram_timeout_secs,
        })
    }

    fn resolve_chat_id(&self, topic: &str) -> Option<String> {
        self.chat_map
            .get(topic)
            .cloned()
            .or_else(|| topic_looks_like_chat_id(topic).then(|| topic.to_string()))
            .or_else(|| self.default_chat_id.clone())
    }
}

#[derive(Debug, Clone)]
struct PublishMessage {
    topic: String,
    message: String,
    title: Option<String>,
    priority: Option<u8>,
    tags: Vec<String>,
    click: Option<String>,
    attach: Option<String>,
    filename: Option<String>,
    icon: Option<String>,
    markdown: bool,
    actions: Option<String>,
    delay: Option<String>,
    email: Option<String>,
    call: Option<String>,
    sequence_id: Option<String>,
}

#[derive(Debug)]
struct ApiError {
    code: u16,
    message: String,
}

impl ApiError {
    fn new(code: u16, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn into_response(self) -> Response {
        json_response(json!({
            "code": self.code,
            "error": self.message,
        }))
        .with_status_code(self.code)
    }
}

fn main() {
    let config = match AppConfig::from_env() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("{error}");
            process::exit(1);
        }
    };

    eprintln!("listening on {}", config.bind_addr);
    let bind_addr = config.bind_addr.clone();
    rouille::start_server(bind_addr, move |request| handle_request(request, &config));
}

fn handle_request(request: &Request, config: &AppConfig) -> Response {
    let response = match route_request(request, config) {
        Ok(response) => response,
        Err(error) => error.into_response(),
    };

    with_cors(response)
}

fn route_request(request: &Request, config: &AppConfig) -> AppResult<Response> {
    let path = request.url();
    let segments = path_segments(&path);

    match request.method() {
        "OPTIONS" => Ok(Response::empty_204()),
        "GET" => route_get(request, config, &segments),
        "POST" | "PUT" => route_publish(request, config, &segments),
        _ => Err(ApiError::new(
            405,
            "method not allowed, use GET/POST/PUT/OPTIONS",
        )),
    }
}

fn route_get(request: &Request, config: &AppConfig, segments: &[String]) -> AppResult<Response> {
    if segments.is_empty() {
        return Ok(json_response(json!({
            "service": "nt",
            "mode": "ntfy-to-telegram",
            "healthy": true,
            "routes": [
                "POST|PUT /<topic>",
                "POST|PUT /<topic>/<sequence_id>",
                "GET /<topic>/publish",
                "GET /<topic>/send",
                "GET /<topic>/trigger",
                "POST|PUT /  (ntfy JSON publish)",
                "GET /v1/health"
            ],
            "env": [
                "NT_TELEGRAM_BOT_TOKEN or TELEGRAM_BOT_TOKEN",
                "NT_TELEGRAM_DEFAULT_CHAT_ID",
                "NT_TELEGRAM_CHAT_MAP",
                "NT_BIND_ADDR",
                "NT_TELEGRAM_TIMEOUT_SECS"
            ]
        })));
    }

    if segments.len() == 2 && segments[0] == "v1" && segments[1] == "health" {
        return Ok(json_response(json!({ "healthy": true })));
    }

    if segments.len() == 2 && matches!(segments[1].as_str(), "publish" | "send" | "trigger") {
        let message = parse_trigger_request(request, normalize_topic(&segments[0])?)?;
        return publish_and_respond(config, message);
    }

    if segments.len() == 2 && matches!(segments[1].as_str(), "json" | "sse" | "raw" | "ws") {
        return Err(ApiError::new(
            501,
            "subscription endpoints are not implemented; this server only forwards publishes to Telegram",
        ));
    }

    if segments.len() == 1 {
        return Err(ApiError::new(
            501,
            "topic views and subscriptions are not implemented; use ntfy publish-compatible endpoints only",
        ));
    }

    Err(ApiError::new(404, "unknown route"))
}

fn route_publish(
    request: &Request,
    config: &AppConfig,
    segments: &[String],
) -> AppResult<Response> {
    if segments.is_empty() {
        let message = parse_root_json_publish(request)?;
        return publish_and_respond(config, message);
    }

    if segments.len() == 1 {
        let message = parse_topic_publish_request(request, normalize_topic(&segments[0])?, None)?;
        return publish_and_respond(config, message);
    }

    if segments.len() == 2 {
        let topic = normalize_topic(&segments[0])?;
        let sequence_id = clean_optional(Some(segments[1].clone()));
        let message = parse_topic_publish_request(request, topic, sequence_id)?;
        return publish_and_respond(config, message);
    }

    Err(ApiError::new(404, "unknown route"))
}

fn publish_and_respond(config: &AppConfig, message: PublishMessage) -> AppResult<Response> {
    forward_to_telegram(config, &message)?;
    eprintln!("forwarded topic={} to telegram", message.topic);
    Ok(json_response(build_publish_response_json(&message)))
}

fn parse_root_json_publish(request: &Request) -> AppResult<PublishMessage> {
    let body = read_request_body(request)?;
    if body.is_empty() {
        return Err(ApiError::new(
            400,
            "root publish expects a JSON body with at least a topic field",
        ));
    }

    let payload: Value = serde_json::from_slice(&body)
        .map_err(|error| ApiError::new(400, format!("invalid JSON publish body: {error}")))?;
    build_publish_from_json(&payload)
}

fn parse_topic_publish_request(
    request: &Request,
    topic: String,
    path_sequence_id: Option<String>,
) -> AppResult<PublishMessage> {
    let body = read_request_body(request)?;
    let body_message = body_to_message(&body);
    build_publish_from_request(request, topic, body_message, path_sequence_id)
}

fn parse_trigger_request(request: &Request, topic: String) -> AppResult<PublishMessage> {
    build_publish_from_request(request, topic, None, None)
}

fn build_publish_from_json(payload: &Value) -> AppResult<PublishMessage> {
    let object = payload
        .as_object()
        .ok_or_else(|| ApiError::new(400, "JSON publish body must be an object"))?;
    let topic = normalize_topic(
        &json_string_required(object, "topic")
            .ok_or_else(|| ApiError::new(400, "JSON publish body requires topic"))?,
    )?;

    Ok(PublishMessage {
        topic,
        message: normalize_message(json_message_value(object.get("message"))),
        title: json_string_optional(object, "title"),
        priority: parse_json_priority(object.get("priority"))?,
        tags: parse_json_tags(object.get("tags"))?,
        click: json_string_optional(object, "click"),
        attach: json_string_optional(object, "attach"),
        filename: json_string_optional(object, "filename"),
        icon: json_string_optional(object, "icon"),
        markdown: object
            .get("markdown")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        actions: object
            .get("actions")
            .map(actions_to_string)
            .and_then(|value| clean_optional(Some(value))),
        delay: json_string_optional(object, "delay"),
        email: json_string_optional(object, "email"),
        call: json_string_optional(object, "call"),
        sequence_id: json_string_optional(object, "sequence_id"),
    })
}

fn build_publish_from_request(
    request: &Request,
    topic: String,
    body_message: Option<String>,
    path_sequence_id: Option<String>,
) -> AppResult<PublishMessage> {
    let priority = first_param_or_header(
        request,
        &["X-Priority", "Priority", "prio", "p"],
        &["priority", "prio", "p"],
    )
    .map(|value| parse_priority_str(&value))
    .transpose()?;
    let query_sequence_id = first_param_or_header(
        request,
        &["X-Sequence-ID", "Sequence-ID", "SID"],
        &["sequence-id", "sid"],
    );
    let sequence_id = merge_sequence_ids(path_sequence_id, query_sequence_id)?;

    Ok(PublishMessage {
        topic,
        message: normalize_message(
            first_param_or_header(request, &["X-Message", "Message", "m"], &["message", "m"])
                .or(body_message),
        ),
        title: first_param_or_header(request, &["X-Title", "Title", "ti", "t"], &["title", "t"]),
        priority,
        tags: parse_tags(first_param_or_header(
            request,
            &["X-Tags", "Tags", "Tag", "ta"],
            &["tags", "tag", "ta"],
        )),
        click: first_param_or_header(request, &["X-Click", "Click"], &["click"]),
        attach: first_param_or_header(request, &["X-Attach", "Attach", "a"], &["attach", "a"]),
        filename: first_param_or_header(
            request,
            &["X-Filename", "Filename", "file", "f"],
            &["filename", "file", "f"],
        ),
        icon: first_param_or_header(request, &["X-Icon", "Icon"], &["icon"]),
        markdown: request.header("Content-Type").is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/markdown"))
        }) || first_param_or_header(
            request,
            &["X-Markdown", "Markdown", "md"],
            &["markdown", "md"],
        )
        .as_deref()
        .is_some_and(parse_bool),
        actions: first_param_or_header(
            request,
            &["X-Actions", "Actions", "Action"],
            &["actions", "action"],
        ),
        delay: first_param_or_header(
            request,
            &["X-Delay", "Delay", "X-At", "At", "X-In", "In"],
            &["delay", "at", "in"],
        ),
        email: first_param_or_header(
            request,
            &["X-Email", "X-E-Mail", "Email", "E-Mail", "mail", "e"],
            &["email", "mail", "e"],
        ),
        call: first_param_or_header(request, &["X-Call", "Call"], &["call"]),
        sequence_id,
    })
}

fn forward_to_telegram(config: &AppConfig, message: &PublishMessage) -> AppResult<()> {
    let chat_id = config.resolve_chat_id(&message.topic).ok_or_else(|| {
        ApiError::new(
            400,
            "unable to resolve Telegram chat_id; use NT_TELEGRAM_CHAT_MAP, NT_TELEGRAM_DEFAULT_CHAT_ID, or publish directly to a Telegram chat id/@username topic",
        )
    })?;
    let endpoint = format!(
        "https://api.telegram.org/bot{}/sendMessage",
        config.telegram_token
    );
    let text = build_telegram_text(message);
    let chunks = split_telegram_chunks(&text, TELEGRAM_TEXT_LIMIT);
    let reply_markup = telegram_reply_markup(message);

    for (index, chunk) in chunks.iter().enumerate() {
        let mut payload = Map::new();
        payload.insert("chat_id".to_string(), Value::String(chat_id.clone()));
        payload.insert("text".to_string(), Value::String(chunk.clone()));
        if index == 0 && let Some(reply_markup) = &reply_markup {
            payload.insert("reply_markup".to_string(), reply_markup.clone());
        }

        let response = minreq::post(&endpoint)
            .with_timeout(config.telegram_timeout_secs)
            .with_header("Content-Type", "application/json")
            .with_body(Value::Object(payload).to_string())
            .send()
            .map_err(|error| ApiError::new(502, format!("telegram request failed: {error}")))?;

        if !(200..300).contains(&response.status_code) {
            let detail = response
                .as_str()
                .map(|body| body.to_string())
                .unwrap_or_else(|_| response.reason_phrase.clone());
            return Err(ApiError::new(
                502,
                format!("telegram returned HTTP {}: {detail}", response.status_code),
            ));
        }

        let body = response
            .as_str()
            .map_err(|error| ApiError::new(502, format!("invalid telegram response: {error}")))?;
        let envelope: Value = serde_json::from_str(body)
            .map_err(|error| ApiError::new(502, format!("invalid telegram response: {error}")))?;
        let ok = envelope.get("ok").and_then(Value::as_bool).unwrap_or(false);
        if !ok {
            let description = envelope
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("telegram returned ok=false");
            return Err(ApiError::new(502, description.to_string()));
        }
    }

    Ok(())
}

fn telegram_reply_markup(message: &PublishMessage) -> Option<Value> {
    let mut row = Vec::new();

    if let Some(click) = &message.click {
        row.push(json!({
            "text": "Open",
            "url": click,
        }));
    }

    if let Some(attach) = &message.attach {
        row.push(json!({
            "text": "Attachment",
            "url": attach,
        }));
    }

    (!row.is_empty()).then(|| {
        json!({
            "inline_keyboard": [row]
        })
    })
}

fn build_telegram_text(message: &PublishMessage) -> String {
    let mut lines = vec![match &message.title {
        Some(title) => format!("[{}] {}", message.topic, title),
        None => format!("[{}]", message.topic),
    }];

    if !message.message.is_empty() {
        lines.push(String::new());
        lines.push(message.message.clone());
    }

    let mut metadata = Vec::new();
    if let Some(priority) = message.priority {
        metadata.push(format!("priority: {}", priority_label(priority)));
    }
    if !message.tags.is_empty() {
        metadata.push(format!("tags: {}", message.tags.join(", ")));
    }
    if let Some(sequence_id) = &message.sequence_id {
        metadata.push(format!("sequence: {sequence_id}"));
    }
    if let Some(click) = &message.click {
        metadata.push(format!("open: {click}"));
    }
    if let Some(attach) = &message.attach {
        metadata.push(format!("attach: {attach}"));
    }
    if let Some(filename) = &message.filename {
        metadata.push(format!("filename: {filename}"));
    }
    if let Some(icon) = &message.icon {
        metadata.push(format!("icon: {icon}"));
    }
    if message.markdown {
        metadata.push("markdown: true".to_string());
    }
    if let Some(actions) = &message.actions {
        metadata.push(format!("actions: {actions}"));
    }
    if let Some(delay) = &message.delay {
        metadata.push(format!("delay(requested): {delay}"));
    }
    if let Some(email) = &message.email {
        metadata.push(format!("email(requested): {email}"));
    }
    if let Some(call) = &message.call {
        metadata.push(format!("call(requested): {call}"));
    }

    if !metadata.is_empty() {
        lines.push(String::new());
        lines.extend(metadata);
    }

    lines.join("\n")
}

fn split_telegram_chunks(text: &str, limit: usize) -> Vec<String> {
    if text.chars().count() <= limit {
        return vec![text.to_string()];
    }

    let mut chunks = Vec::new();
    let mut current = String::new();

    for line in text.split('\n') {
        let candidate = if current.is_empty() {
            line.to_string()
        } else {
            format!("{current}\n{line}")
        };

        if candidate.chars().count() <= limit {
            current = candidate;
            continue;
        }

        if !current.is_empty() {
            chunks.push(current);
        }

        if line.chars().count() <= limit {
            current = line.to_string();
            continue;
        }

        let mut partial = String::new();
        let mut partial_len = 0;
        for ch in line.chars() {
            if partial_len >= limit {
                chunks.push(partial);
                partial = String::new();
                partial_len = 0;
            }
            partial.push(ch);
            partial_len += 1;
        }
        current = partial;
    }

    if !current.is_empty() {
        chunks.push(current);
    }

    chunks
}

fn build_publish_response_json(message: &PublishMessage) -> Value {
    let mut response = Map::new();
    response.insert("id".to_string(), Value::String(generate_message_id()));
    response.insert("time".to_string(), json!(unix_now()));
    response.insert("event".to_string(), Value::String("message".to_string()));
    response.insert("topic".to_string(), Value::String(message.topic.clone()));
    response.insert(
        "message".to_string(),
        Value::String(message.message.clone()),
    );

    if let Some(title) = &message.title {
        response.insert("title".to_string(), Value::String(title.clone()));
    }
    if let Some(priority) = message.priority {
        response.insert("priority".to_string(), json!(priority));
    }
    if !message.tags.is_empty() {
        response.insert("tags".to_string(), json!(message.tags));
    }
    if let Some(click) = &message.click {
        response.insert("click".to_string(), Value::String(click.clone()));
    }
    if let Some(attach) = &message.attach {
        response.insert(
            "attachment".to_string(),
            json!({
                "name": attachment_name(message, attach),
                "url": attach,
            }),
        );
    }
    if let Some(sequence_id) = &message.sequence_id {
        response.insert(
            "sequence_id".to_string(),
            Value::String(sequence_id.clone()),
        );
    }

    Value::Object(response)
}

fn json_response(value: Value) -> Response {
    Response::from_data("application/json; charset=utf-8", value.to_string())
}

fn first_param_or_header(
    request: &Request,
    header_aliases: &[&str],
    query_aliases: &[&str],
) -> Option<String> {
    for query_alias in query_aliases {
        if let Some(value) = request.get_param(query_alias) && let Some(cleaned) = clean_optional(Some(value)) {
            return Some(cleaned);
        }
    }

    for header_alias in header_aliases {
        if let Some(value) = request.header(header_alias) && let Some(cleaned) = clean_optional(Some(value.to_string())) {
            return Some(cleaned);
        }
    }

    None
}

fn parse_json_priority(value: Option<&Value>) -> AppResult<Option<u8>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => {
            let raw = number
                .as_u64()
                .ok_or_else(|| ApiError::new(400, "priority must be an integer between 1 and 5"))?;
            let priority = u8::try_from(raw)
                .map_err(|_| ApiError::new(400, "priority must be an integer between 1 and 5"))?;
            parse_priority_number(priority).map(Some)
        }
        Some(Value::String(text)) => parse_priority_str(text).map(Some),
        Some(_) => Err(ApiError::new(
            400,
            "priority must be a string or integer between 1 and 5",
        )),
    }
}

fn parse_json_tags(value: Option<&Value>) -> AppResult<Vec<String>> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => Ok(items
            .iter()
            .filter_map(json_value_to_clean_string)
            .collect()),
        Some(Value::String(text)) => Ok(parse_tags(Some(text.clone()))),
        Some(_) => Err(ApiError::new(
            400,
            "tags must be a JSON array or comma-separated string",
        )),
    }
}

fn json_string_required(object: &Map<String, Value>, key: &str) -> Option<String> {
    object.get(key).and_then(json_value_to_clean_string)
}

fn json_string_optional(object: &Map<String, Value>, key: &str) -> Option<String> {
    object.get(key).and_then(json_value_to_clean_string)
}

fn json_message_value(value: Option<&Value>) -> Option<String> {
    value.and_then(|value| match value {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    })
}

fn json_value_to_clean_string(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) => clean_optional(Some(text.clone())),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn parse_priority_str(value: &str) -> AppResult<u8> {
    let normalized = value.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "1" | "min" => Ok(1),
        "2" | "low" => Ok(2),
        "3" | "default" => Ok(3),
        "4" | "high" => Ok(4),
        "5" | "max" | "urgent" => Ok(5),
        _ => Err(ApiError::new(
            400,
            format!("invalid priority value: {value}"),
        )),
    }
}

fn parse_priority_number(value: u8) -> AppResult<u8> {
    if (1..=5).contains(&value) {
        Ok(value)
    } else {
        Err(ApiError::new(
            400,
            format!("invalid priority value: {value}"),
        ))
    }
}

fn priority_label(priority: u8) -> &'static str {
    match priority {
        1 => "min",
        2 => "low",
        3 => "default",
        4 => "high",
        5 => "urgent",
        _ => "unknown",
    }
}

fn parse_tags(raw: Option<String>) -> Vec<String> {
    raw.unwrap_or_default()
        .split(',')
        .filter_map(|tag| clean_optional(Some(tag.to_string())))
        .collect()
}

fn parse_bool(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "y" | "on"
    )
}

fn merge_sequence_ids(
    path_sequence_id: Option<String>,
    request_sequence_id: Option<String>,
) -> AppResult<Option<String>> {
    match (path_sequence_id, request_sequence_id) {
        (Some(path), Some(request)) if path != request => Err(ApiError::new(
            400,
            format!("sequence id mismatch between path ({path}) and header/query ({request})"),
        )),
        (Some(path), _) => Ok(Some(path)),
        (_, Some(request)) => Ok(Some(request)),
        _ => Ok(None),
    }
}

fn read_request_body(request: &Request) -> AppResult<Vec<u8>> {
    let Some(mut body) = request.data() else {
        return Ok(Vec::new());
    };
    let mut buf = Vec::new();
    body.read_to_end(&mut buf)
        .map_err(|error| ApiError::new(500, format!("failed to read request body: {error}")))?;
    Ok(buf)
}

fn body_to_message(body: &[u8]) -> Option<String> {
    if body.is_empty() {
        None
    } else {
        Some(String::from_utf8_lossy(body).into_owned())
    }
}

fn normalize_message(message: Option<String>) -> String {
    match message {
        Some(message) if !message.is_empty() => message,
        _ => "triggered".to_string(),
    }
}

fn normalize_topic(topic: &str) -> AppResult<String> {
    let normalized = topic.trim().trim_matches('/').to_string();
    if normalized.is_empty() {
        return Err(ApiError::new(400, "topic is required"));
    }
    if normalized.contains('/') {
        return Err(ApiError::new(400, "topic must not contain '/'"));
    }
    Ok(normalized)
}

fn attachment_name(message: &PublishMessage, url: &str) -> String {
    message
        .filename
        .clone()
        .or_else(|| {
            url.rsplit('/')
                .next()
                .map(str::trim)
                .filter(|segment| !segment.is_empty())
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| "attachment".to_string())
}

fn generate_message_id() -> String {
    rand::rng()
        .sample_iter(&Alphanumeric)
        .take(12)
        .map(char::from)
        .collect()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn with_cors(response: Response) -> Response {
    response
        .with_additional_header("Access-Control-Allow-Origin", "*")
        .with_additional_header("Access-Control-Allow-Headers", "*")
        .with_additional_header("Access-Control-Allow-Methods", "GET, POST, PUT, OPTIONS")
}

fn path_segments(path: &str) -> Vec<String> {
    path.trim_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn clean_optional(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn topic_looks_like_chat_id(topic: &str) -> bool {
    topic.starts_with('@') || topic.parse::<i64>().is_ok()
}

fn parse_chat_map(raw: Option<String>) -> Result<HashMap<String, String>, String> {
    let mut map = HashMap::new();
    let Some(raw) = raw else {
        return Ok(map);
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(map);
    }

    if raw.starts_with('{') {
        let parsed: Value = serde_json::from_str(raw)
            .map_err(|error| format!("invalid NT_TELEGRAM_CHAT_MAP JSON: {error}"))?;
        let object = parsed
            .as_object()
            .ok_or_else(|| "NT_TELEGRAM_CHAT_MAP JSON must be an object".to_string())?;
        for (topic, chat_id) in object {
            if let (Some(topic), Some(chat_id)) = (
                clean_optional(Some(topic.clone())),
                json_value_to_clean_string(chat_id),
            ) {
                map.insert(topic, chat_id);
            }
        }
        return Ok(map);
    }

    for entry in raw.split(&[',', '\n'][..]) {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let (topic, chat_id) = entry.split_once('=').ok_or_else(|| {
            format!("invalid NT_TELEGRAM_CHAT_MAP entry: {entry} (expected topic=chat_id)")
        })?;
        let topic = clean_optional(Some(topic.to_string()))
            .ok_or_else(|| format!("invalid empty topic in NT_TELEGRAM_CHAT_MAP entry: {entry}"))?;
        let chat_id = clean_optional(Some(chat_id.to_string())).ok_or_else(|| {
            format!("invalid empty chat_id in NT_TELEGRAM_CHAT_MAP entry: {entry}")
        })?;
        map.insert(topic, chat_id);
    }

    Ok(map)
}

fn actions_to_string(actions: &Value) -> String {
    match actions {
        Value::String(value) => value.clone(),
        _ => actions.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_chat_map() {
        let chat_map = parse_chat_map(Some("alerts=-100123,ops=@mychannel".to_string())).unwrap();
        assert_eq!(chat_map.get("alerts").unwrap(), "-100123");
        assert_eq!(chat_map.get("ops").unwrap(), "@mychannel");
    }

    #[test]
    fn parses_json_root_publish() {
        let request = Request::fake_http(
            "POST",
            "/",
            vec![("Content-Type".into(), "application/json".into())],
            br#"{"topic":"alerts","title":"Disk","message":"full","priority":5,"tags":["warning","db"]}"#
                .to_vec(),
        );

        let message = parse_root_json_publish(&request).unwrap();
        assert_eq!(message.topic, "alerts");
        assert_eq!(message.title.as_deref(), Some("Disk"));
        assert_eq!(message.message, "full");
        assert_eq!(message.priority, Some(5));
        assert_eq!(message.tags, vec!["warning".to_string(), "db".to_string()]);
    }

    #[test]
    fn parses_topic_publish_request() {
        let request = Request::fake_http(
            "POST",
            "/alerts?priority=high",
            vec![
                ("Title".into(), "Disk Full".into()),
                ("Tags".into(), "warning,server1".into()),
            ],
            b"remaining space below 5%".to_vec(),
        );

        let message = parse_topic_publish_request(&request, "alerts".to_string(), None).unwrap();
        assert_eq!(message.topic, "alerts");
        assert_eq!(message.title.as_deref(), Some("Disk Full"));
        assert_eq!(message.priority, Some(4));
        assert_eq!(
            message.tags,
            vec!["warning".to_string(), "server1".to_string()]
        );
        assert_eq!(message.message, "remaining space below 5%");
    }

    #[test]
    fn parses_trigger_request() {
        let request = Request::fake_http(
            "GET",
            "/alerts/trigger?message=Webhook+hit&click=https%3A%2F%2Fexample.com",
            vec![],
            vec![],
        );

        let message = parse_trigger_request(&request, "alerts".to_string()).unwrap();
        assert_eq!(message.message, "Webhook hit");
        assert_eq!(message.click.as_deref(), Some("https://example.com"));
    }

    #[test]
    fn splits_telegram_chunks_under_limit() {
        let text = format!("header\n\n{}", "a".repeat(5005));
        let chunks = split_telegram_chunks(&text, 4000);
        assert!(chunks.len() >= 2);
        assert!(chunks.iter().all(|chunk| chunk.chars().count() <= 4000));
    }
}
