//! Local loopback HTTP API for pushing external subtitles into the Dynamic Island.
//!
//! Plain `std::net` is enough for a single-user localhost endpoint: one request per
//! connection, bounded headers/body, read/write timeouts and no keep-alive.

use macdesk_core::config::SubtitleApiConfig;
use macdesk_core::logger::Logger;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

pub const API_VERSION: u8 = 1;
pub const DISCOVERY_FILE_NAME: &str = "subtitle-api.json";
pub const DEFAULT_TTL_MS: u64 = 5_000;
pub const MIN_TTL_MS: u64 = 200;
pub const MAX_TTL_MS: u64 = 600_000;
pub const MAX_TEXT_CHARS: usize = 1_000;
pub const MAX_TRANSLATION_CHARS: usize = 1_000;
pub const MAX_SOURCE_CHARS: usize = 64;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024;
const PORT_FALLBACK_SPAN: u16 = 20;
const IO_TIMEOUT: Duration = Duration::from_millis(2_000);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubtitleApiEvent {
    Show {
        text: String,
        translation: Option<String>,
        source: String,
        ttl_ms: u64,
        sequence: u64,
    },
    Clear,
}

/// A fresh 64-char hex token from the Windows system-preferred CSPRNG.
pub fn generate_token() -> Option<String> {
    let mut bytes = [0u8; 32];
    if !macdesk_win32::util::fill_random(&mut bytes) {
        return None;
    }
    let mut out = String::with_capacity(64);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    Some(out)
}

/// Tokens are a single header-safe ASCII token of 16..=256 visible characters.
pub fn token_is_valid(token: &str) -> bool {
    let token = token.trim();
    (16..=256).contains(&token.len()) && token.bytes().all(|byte| byte.is_ascii_graphic())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ValidatedSubtitle {
    text: String,
    translation: Option<String>,
    source: String,
    ttl_ms: u64,
}

struct RunningServer {
    port: u16,
    base_url: String,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

/// Owns the optional loopback listener thread and delivers accepted subtitle events
/// to the UI thread over a channel. `sync` is idempotent for an unchanged config.
pub struct SubtitleApiRuntime {
    data_dir: PathBuf,
    wake_hwnd: isize,
    wake_msg: u32,
    tx: Sender<SubtitleApiEvent>,
    rx: Receiver<SubtitleApiEvent>,
    running: Option<RunningServer>,
    last_signature: Option<(bool, u16, String)>,
}

impl SubtitleApiRuntime {
    pub fn new(data_dir: PathBuf, wake_hwnd: isize, wake_msg: u32) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            data_dir,
            wake_hwnd,
            wake_msg,
            tx,
            rx,
            running: None,
            last_signature: None,
        }
    }

    pub fn endpoint(&self) -> Option<&str> {
        self.running.as_ref().map(|running| running.base_url.as_str())
    }

    pub fn drain(&self) -> Vec<SubtitleApiEvent> {
        let mut events = Vec::new();
        while let Ok(event) = self.rx.try_recv() {
            events.push(event);
        }
        events
    }

    /// Start, stop or rebind the listener to match `cfg`. Cheap when unchanged.
    pub fn sync(&mut self, cfg: &SubtitleApiConfig, logger: &Arc<Logger>) {
        let token_view = cfg.token.trim();
        let unchanged = self.last_signature.as_ref().is_some_and(
            |(enabled, port, token)| {
                *enabled == cfg.enabled && *port == cfg.port && token == token_view
            },
        );
        if unchanged {
            return;
        }
        let token = token_view.to_string();
        let signature = (cfg.enabled, cfg.port, token.clone());
        let was_running = self.running.is_some();
        self.stop_server();
        if was_running {
            logger.info("subtitle-api", "已停止本机字幕接口");
        }
        self.last_signature = Some(signature);
        let discovery = self.data_dir.join(DISCOVERY_FILE_NAME);
        if !cfg.enabled {
            let _ = fs::remove_file(&discovery);
            return;
        }
        if !token_is_valid(&token) {
            logger.warn(
                "subtitle-api",
                "未启动本机字幕接口：token 需为 16~256 个 ASCII 可见字符",
            );
            let _ = fs::remove_file(&discovery);
            return;
        }
        let listener = match bind_listener(cfg.port) {
            Ok(listener) => listener,
            Err(error) => {
                logger.warn(
                    "subtitle-api",
                    format!("未启动本机字幕接口：无法绑定 127.0.0.1:{} ({error})", cfg.port),
                );
                let _ = fs::remove_file(&discovery);
                return;
            }
        };
        let port = listener
            .local_addr()
            .map(|addr| addr.port())
            .unwrap_or(cfg.port);
        let base_url = format!("http://127.0.0.1:{port}");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let tx = self.tx.clone();
        let wake_hwnd = self.wake_hwnd;
        let wake_msg = self.wake_msg;
        let token_thread = token.clone();
        let handle = thread::Builder::new()
            .name("macdesk-subtitle-api".into())
            .spawn(move || {
                let mut sequence = 0u64;
                let mut emit = |event: SubtitleApiEvent| {
                    let _ = tx.send(event);
                    if wake_hwnd != 0 {
                        unsafe {
                            let _ = PostMessageW(
                                Some(HWND(wake_hwnd as *mut _)),
                                wake_msg,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                };
                for incoming in listener.incoming() {
                    if stop_thread.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(mut stream) = incoming else { continue };
                    if stop_thread.load(Ordering::SeqCst) {
                        break;
                    }
                    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                    let _ = handle_connection(&mut stream, &token_thread, &mut sequence, &mut emit);
                }
            });
        let handle = match handle {
            Ok(handle) => handle,
            Err(error) => {
                logger.warn(
                    "subtitle-api",
                    format!("未启动本机字幕接口：无法创建监听线程 ({error})"),
                );
                let _ = fs::remove_file(&discovery);
                return;
            }
        };
        if let Err(error) = write_discovery(&self.data_dir, port, &base_url, &token) {
            logger.warn(
                "subtitle-api",
                format!("字幕接口已启动但发现文件写入失败: {error}"),
            );
        }
        self.running = Some(RunningServer {
            port,
            base_url: base_url.clone(),
            stop,
            handle: Some(handle),
        });
        logger.info(
            "subtitle-api",
            format!("本机字幕接口已启动: {base_url}（仅 127.0.0.1，Bearer 令牌保护）"),
        );
    }

    fn stop_server(&mut self) {
        let Some(mut running) = self.running.take() else {
            return;
        };
        running.stop.store(true, Ordering::SeqCst);
        // Wake the blocking accept with one loopback connection after the stop flag.
        let addr = SocketAddr::from(([127, 0, 0, 1], running.port));
        let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(300));
        if let Some(handle) = running.handle.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(self.data_dir.join(DISCOVERY_FILE_NAME));
    }
}

impl Drop for SubtitleApiRuntime {
    fn drop(&mut self) {
        self.stop_server();
    }
}

fn bind_listener(configured: u16) -> io::Result<TcpListener> {
    if configured == 0 {
        return TcpListener::bind(("127.0.0.1", 0));
    }
    let mut last_error = None;
    for offset in 0..=PORT_FALLBACK_SPAN {
        let port = configured.saturating_add(offset);
        match TcpListener::bind(("127.0.0.1", port)) {
            Ok(listener) => return Ok(listener),
            Err(error) => last_error = Some(error),
        }
        if port == u16::MAX {
            break;
        }
    }
    Err(last_error.unwrap_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, "no free port")))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DiscoveryFile<'a> {
    api_version: u8,
    pid: u32,
    host: &'a str,
    port: u16,
    base_url: &'a str,
    token: &'a str,
    docs: &'a str,
    updated_at_unix_ms: i64,
}

fn write_discovery(data_dir: &Path, port: u16, base_url: &str, token: &str) -> io::Result<()> {
    fs::create_dir_all(data_dir)?;
    let discovery = DiscoveryFile {
        api_version: API_VERSION,
        pid: std::process::id(),
        host: "127.0.0.1",
        port,
        base_url,
        token,
        docs: "docs/subtitle-api.md",
        updated_at_unix_ms: chrono::Utc::now().timestamp_millis(),
    };
    let bytes = serde_json::to_vec_pretty(&discovery)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let path = data_dir.join(DISCOVERY_FILE_NAME);
    let tmp = data_dir.join(format!("{DISCOVERY_FILE_NAME}.tmp"));
    fs::write(&tmp, bytes)?;
    let _ = fs::remove_file(&path);
    if let Err(error) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    Ok(())
}

struct HttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

#[derive(Debug)]
struct HttpError {
    status: u16,
    code: &'static str,
    message: String,
}

impl HttpError {
    fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self { status, code, message: message.into() }
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n").map(|pos| pos + 4)
}

fn read_request(stream: &mut TcpStream) -> Result<HttpRequest, HttpError> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    let header_end = loop {
        if let Some(end) = find_header_end(&buf) {
            break end;
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err(HttpError::new(431, "headers_too_large", "请求头超过 16 KiB 限制"));
        }
        let n = stream.read(&mut chunk).map_err(|error| {
            HttpError::new(400, "bad_request", format!("读取请求失败: {error}"))
        })?;
        if n == 0 {
            return Err(HttpError::new(400, "bad_request", "在收到完整请求头前连接已关闭"));
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    if header_end > MAX_HEADER_BYTES {
        return Err(HttpError::new(431, "headers_too_large", "请求头超过 16 KiB 限制"));
    }
    let header_text = std::str::from_utf8(&buf[..header_end - 4])
        .map_err(|_| HttpError::new(400, "bad_request", "请求头不是有效 UTF-8"))?;
    let mut lines = header_text.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| HttpError::new(400, "bad_request", "缺少请求行"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| HttpError::new(400, "bad_request", "缺少 HTTP 方法"))?
        .to_ascii_uppercase();
    let target = parts
        .next()
        .ok_or_else(|| HttpError::new(400, "bad_request", "缺少请求路径"))?;
    let version = parts
        .next()
        .ok_or_else(|| HttpError::new(400, "bad_request", "缺少 HTTP 版本"))?;
    if parts.next().is_some() || !version.starts_with("HTTP/1.") {
        return Err(HttpError::new(400, "bad_request", "仅支持 HTTP/1.1 请求行格式"));
    }
    if !target.starts_with('/') {
        return Err(HttpError::new(400, "bad_request", "请求路径必须以 / 开头"));
    }
    let path = target.split('?').next().unwrap_or(target).to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| HttpError::new(400, "bad_request", "请求头格式错误"))?;
        let name = name.trim().to_ascii_lowercase();
        if name.is_empty() {
            return Err(HttpError::new(400, "bad_request", "请求头名称为空"));
        }
        if headers.insert(name, value.trim().to_string()).is_some() {
            return Err(HttpError::new(400, "bad_request", "请求头重复"));
        }
    }
    if headers.contains_key("transfer-encoding") {
        return Err(HttpError::new(400, "bad_request", "不支持 Transfer-Encoding，请发送 Content-Length"));
    }
    let content_length = match headers.get("content-length") {
        Some(value) => value
            .parse::<usize>()
            .map_err(|_| HttpError::new(400, "bad_request", "Content-Length 无效"))?,
        None => 0,
    };
    if content_length > MAX_BODY_BYTES {
        return Err(HttpError::new(413, "payload_too_large", "请求体超过 64 KiB 限制"));
    }
    let mut body = buf[header_end..].to_vec();
    if body.len() > content_length {
        body.truncate(content_length);
    }
    while body.len() < content_length {
        let want = (content_length - body.len()).min(chunk.len());
        let n = stream.read(&mut chunk[..want]).map_err(|error| {
            HttpError::new(400, "bad_request", format!("读取请求体失败: {error}"))
        })?;
        if n == 0 {
            return Err(HttpError::new(400, "bad_request", "请求体不完整"));
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Ok(HttpRequest { method, path, headers, body })
}

fn token_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

fn authorized(request: &HttpRequest, expected: &str) -> bool {
    let bearer = request.headers.get("authorization").and_then(|value| {
        let (scheme, token) = value.split_once(' ')?;
        scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
    });
    let presented = bearer
        .or_else(|| request.headers.get("x-macdesk-token").map(|value| value.trim()))
        .unwrap_or("");
    !expected.is_empty() && token_eq(presented, expected)
}

fn is_json_content_type(request: &HttpRequest) -> bool {
    request
        .headers
        .get("content-type")
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
}

fn clean_field(raw: &str, max_chars: usize, field: &str) -> Result<String, HttpError> {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    if normalized.contains('\0') {
        return Err(HttpError::new(400, "invalid_request", format!("{field} 不能包含 NUL 字符")));
    }
    let trimmed = normalized.trim();
    if trimmed.chars().count() > max_chars {
        return Err(HttpError::new(
            400,
            "invalid_request",
            format!("{field} 超过 {max_chars} 字符限制"),
        ));
    }
    Ok(trimmed.to_string())
}

#[derive(Deserialize)]
struct SubtitlePayload {
    text: String,
    #[serde(default)]
    translation: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    ttl_ms: Option<u64>,
}

fn validate_subtitle_body(body: &[u8]) -> Result<ValidatedSubtitle, HttpError> {
    if body.is_empty() {
        return Err(HttpError::new(400, "invalid_json", "请求体为空，需要 JSON 对象"));
    }
    let payload: SubtitlePayload = serde_json::from_slice(body)
        .map_err(|error| HttpError::new(400, "invalid_json", format!("JSON 解析失败: {error}")))?;
    let text = clean_field(&payload.text, MAX_TEXT_CHARS, "text")?;
    if text.is_empty() {
        return Err(HttpError::new(400, "invalid_request", "text 不能为空"));
    }
    let translation = match payload.translation {
        Some(value) => {
            let cleaned = clean_field(&value, MAX_TRANSLATION_CHARS, "translation")?;
            (!cleaned.is_empty()).then_some(cleaned)
        }
        None => None,
    };
    let source = match payload.source {
        Some(value) => clean_field(&value, MAX_SOURCE_CHARS, "source")?,
        None => String::new(),
    };
    let ttl_ms = payload.ttl_ms.unwrap_or(DEFAULT_TTL_MS);
    if !(MIN_TTL_MS..=MAX_TTL_MS).contains(&ttl_ms) {
        return Err(HttpError::new(
            400,
            "invalid_request",
            format!("ttl_ms 必须在 {MIN_TTL_MS}..={MAX_TTL_MS} 之间"),
        ));
    }
    Ok(ValidatedSubtitle { text, translation, source, ttl_ms })
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        _ => "Error",
    }
}

fn write_json(
    stream: &mut TcpStream,
    status: u16,
    body: &serde_json::Value,
    extra_headers: &[(&str, &str)],
) -> io::Result<()> {
    let payload = serde_json::to_vec(body)
        .unwrap_or_else(|_| b"{\"ok\":false,\"error\":{\"code\":\"internal_error\",\"message\":\"serialize failed\"}}".to_vec());
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\n",
        status_reason(status),
        payload.len()
    );
    for (name, value) in extra_headers {
        let _ = write!(head, "{name}: {value}\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(&payload)?;
    stream.flush()
}

fn write_error(stream: &mut TcpStream, error: &HttpError) -> io::Result<()> {
    let body = serde_json::json!({
        "ok": false,
        "error": { "code": error.code, "message": error.message }
    });
    let extra: &[(&str, &str)] = if error.status == 401 {
        &[("WWW-Authenticate", "Bearer realm=\"MacDesk Subtitle API\"")]
    } else {
        &[]
    };
    write_json(stream, error.status, &body, extra)
}

fn handle_connection(
    stream: &mut TcpStream,
    token: &str,
    sequence: &mut u64,
    emit: &mut dyn FnMut(SubtitleApiEvent),
) -> io::Result<()> {
    let request = match read_request(stream) {
        Ok(request) => request,
        Err(error) => return write_error(stream, &error),
    };
    if !authorized(&request, token) {
        return write_error(
            stream,
            &HttpError::new(
                401,
                "unauthorized",
                "缺少或错误的 Bearer 令牌；请使用 Authorization: Bearer <token> 或 X-MacDesk-Token: <token>",
            ),
        );
    }
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/v1/health") => {
            let body = serde_json::json!({
                "ok": true,
                "service": "macdesk-subtitle-api",
                "apiVersion": API_VERSION,
                "pid": std::process::id(),
                "limits": {
                    "maxTextChars": MAX_TEXT_CHARS,
                    "maxTranslationChars": MAX_TRANSLATION_CHARS,
                    "maxSourceChars": MAX_SOURCE_CHARS,
                    "defaultTtlMs": DEFAULT_TTL_MS,
                    "minTtlMs": MIN_TTL_MS,
                    "maxTtlMs": MAX_TTL_MS
                }
            });
            write_json(stream, 200, &body, &[])
        }
        ("POST", "/v1/subtitle") => {
            if !is_json_content_type(&request) {
                return write_error(
                    stream,
                    &HttpError::new(415, "unsupported_media_type", "Content-Type 必须为 application/json"),
                );
            }
            let subtitle = match validate_subtitle_body(&request.body) {
                Ok(subtitle) => subtitle,
                Err(error) => return write_error(stream, &error),
            };
            *sequence = sequence.wrapping_add(1);
            let seq = *sequence;
            let body = serde_json::json!({
                "ok": true,
                "accepted": true,
                "sequence": seq,
                "ttlMs": subtitle.ttl_ms
            });
            emit(SubtitleApiEvent::Show {
                text: subtitle.text,
                translation: subtitle.translation,
                source: subtitle.source,
                ttl_ms: subtitle.ttl_ms,
                sequence: seq,
            });
            write_json(stream, 200, &body, &[])
        }
        ("DELETE", "/v1/subtitle") => {
            emit(SubtitleApiEvent::Clear);
            write_json(stream, 200, &serde_json::json!({"ok": true}), &[])
        }
        ("GET", "/v1/subtitle") | ("POST", "/v1/health") | ("DELETE", "/v1/health") => {
            write_error(
                stream,
                &HttpError::new(405, "method_not_allowed", "该路径不支持此 HTTP 方法"),
            )
        }
        ("OPTIONS", _) => write_error(
            stream,
            &HttpError::new(405, "method_not_allowed", "本接口不支持 CORS，浏览器页面不能直接调用"),
        ),
        _ => write_error(stream, &HttpError::new(404, "not_found", "未知接口路径")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    fn test_config(port: u16) -> SubtitleApiConfig {
        SubtitleApiConfig {
            enabled: true,
            port,
            token: "0123456789abcdef0123456789abcdef01234567".into(),
        }
    }

    fn send_raw(port: u16, raw: &[u8]) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        stream.write_all(raw).unwrap();
        let mut reader = BufReader::new(stream);
        let mut response = String::new();
        let mut buf = String::new();
        while reader.read_line(&mut buf).unwrap_or(0) > 0 {
            response.push_str(&buf);
            if buf == "\r\n" && response.contains("\r\n\r\n") {
                // Read Content-Length bytes below.
                buf.clear();
                break;
            }
            buf.clear();
        }
        // Simpler and deterministic: read until EOF (Connection: close).
        let mut rest = String::new();
        let _ = reader.read_to_string(&mut rest);
        response.push_str(&rest);
        response
    }

    #[test]
    fn generated_tokens_are_hex_and_validate_expected_shape() {
        let first = generate_token().expect("CSPRNG token");
        let second = generate_token().expect("CSPRNG token");
        assert_eq!(first.len(), 64);
        assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(first, second);
        assert!(token_is_valid(&first));
        assert!(!token_is_valid(""));
        assert!(!token_is_valid("short"));
        assert!(!token_is_valid("has space 0123456789abcdef"));
        assert!(token_is_valid("0123456789abcdef"));
    }

    #[test]
    fn subtitle_payload_validation_defaults_and_bounds() {
        let valid = validate_subtitle_body(
            r#"{"text":"  hello  ","translation":" 你好 ","source":" Player "}"#.as_bytes(),
        )
        .unwrap();
        assert_eq!(valid.text, "hello");
        assert_eq!(valid.translation.as_deref(), Some("你好"));
        assert_eq!(valid.source, "Player");
        assert_eq!(valid.ttl_ms, DEFAULT_TTL_MS);

        assert!(validate_subtitle_body(br#"{"text":"   "}"#).is_err());
        assert!(validate_subtitle_body(br#"{"text":"a","ttl_ms":199}"#).is_err());
        assert!(validate_subtitle_body(br#"{"text":"a","ttl_ms":600001}"#).is_err());
        assert!(validate_subtitle_body(br#"{"text":123}"#).is_err());
        assert!(validate_subtitle_body(br#"{}"#).is_err());
        let long = format!(r#"{{"text":"{}"}}"#, "字".repeat(MAX_TEXT_CHARS + 1));
        assert!(validate_subtitle_body(long.as_bytes()).is_err());
        let source = format!(r#"{{"text":"a","source":"{}"}}"#, "x".repeat(MAX_SOURCE_CHARS + 1));
        assert!(validate_subtitle_body(source.as_bytes()).is_err());
        let no_translation = validate_subtitle_body(br#"{"text":"a","translation":""}"#).unwrap();
        assert_eq!(no_translation.translation, None);
    }

    #[test]
    fn authorized_accepts_bearer_and_header_and_rejects_wrong_token() {
        let mut headers = HashMap::new();
        headers.insert("authorization".into(), "Bearer abcdef0123456789".into());
        let request = HttpRequest { method: "GET".into(), path: "/v1/health".into(), headers, body: vec![] };
        assert!(authorized(&request, "abcdef0123456789"));
        assert!(!authorized(&request, "wrongwrongwrongwrong"));

        let mut headers = HashMap::new();
        headers.insert("x-macdesk-token".into(), "abcdef0123456789".into());
        let request = HttpRequest { method: "GET".into(), path: "/v1/health".into(), headers, body: vec![] };
        assert!(authorized(&request, "abcdef0123456789"));
    }

    #[test]
    fn loopback_http_end_to_end_health_push_clear_and_errors() {
        let dir = std::env::temp_dir().join(format!("macdesk-subtitle-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let logger = Arc::new(Logger::new(dir.join("logs"), true));
        let mut runtime = SubtitleApiRuntime::new(dir.clone(), 0, 0);
        let mut cfg = test_config(0);
        runtime.sync(&cfg, &logger);
        let base = runtime.endpoint().expect("server should start").to_string();
        // Syncing the unchanged config is a no-op: same port, no restart.
        runtime.sync(&cfg, &logger);
        assert_eq!(runtime.endpoint(), Some(base.as_str()));
        let port = base.rsplit(':').next().unwrap().parse::<u16>().unwrap();
        let token = cfg.token.clone();
        let auth = format!("Authorization: Bearer {token}\r\n");

        // Discovery file is written with the actual ephemeral port.
        let discovery: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(dir.join(DISCOVERY_FILE_NAME)).unwrap()).unwrap();
        assert_eq!(discovery["port"], port);
        assert_eq!(discovery["token"], token);
        assert_eq!(discovery["baseUrl"], base);

        // Missing auth -> 401 challenge
        let resp = send_raw(port, b"GET /v1/health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        assert!(resp.starts_with("HTTP/1.1 401"));
        assert!(resp.contains("WWW-Authenticate: Bearer"));

        // Health with auth
        let raw = format!("GET /v1/health HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}\r\n");
        let resp = send_raw(port, raw.as_bytes());
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        assert!(resp.contains("\"service\":\"macdesk-subtitle-api\""));
        assert!(resp.contains("\"apiVersion\":1"));

        // Wrong content type
        let body = r#"{"text":"hi"}"#;
        let raw = format!(
            "POST /v1/subtitle HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Content-Type: text/plain\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let resp = send_raw(port, raw.as_bytes());
        assert!(resp.starts_with("HTTP/1.1 415"), "{resp}");

        // Valid push
        let body = r#"{"text":"你好，世界","translation":"Hello, world","source":"demo","ttl_ms":900}"#;
        let raw = format!(
            "POST /v1/subtitle HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Content-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let resp = send_raw(port, raw.as_bytes());
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        assert!(resp.contains("\"sequence\":1"));
        assert!(resp.contains("\"ttlMs\":900"));
        let events = runtime.drain();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0],
            SubtitleApiEvent::Show {
                text: "你好，世界".into(),
                translation: Some("Hello, world".into()),
                source: "demo".into(),
                ttl_ms: 900,
                sequence: 1,
            }
        );

        // Invalid JSON -> 400 with stable error shape
        let body = "{";
        let raw = format!(
            "POST /v1/subtitle HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let resp = send_raw(port, raw.as_bytes());
        assert!(resp.starts_with("HTTP/1.1 400"), "{resp}");
        assert!(resp.contains("\"code\":\"invalid_json\""));
        assert!(resp.contains("\"ok\":false"));

        // Oversized declared body -> 413
        let raw = format!(
            "POST /v1/subtitle HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY_BYTES + 1
        );
        let resp = send_raw(port, raw.as_bytes());
        assert!(resp.starts_with("HTTP/1.1 413"), "{resp}");

        // Clear -> 200 + event
        let raw = format!("DELETE /v1/subtitle HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}\r\n");
        let resp = send_raw(port, raw.as_bytes());
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        assert_eq!(runtime.drain(), vec![SubtitleApiEvent::Clear]);

        // Unknown route
        let raw = format!("GET /v1/nope HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}\r\n");
        let resp = send_raw(port, raw.as_bytes());
        assert!(resp.starts_with("HTTP/1.1 404"), "{resp}");

        // Disable removes discovery and stops listening.
        cfg.enabled = false;
        runtime.sync(&cfg, &logger);
        assert!(runtime.endpoint().is_none());
        assert!(!dir.join(DISCOVERY_FILE_NAME).exists());
        assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn disabled_runtime_opens_nothing_and_writes_no_discovery_file() {
        let dir = std::env::temp_dir().join(format!("macdesk-subtitle-off-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let logger = Arc::new(Logger::new(dir.join("logs"), true));
        let mut runtime = SubtitleApiRuntime::new(dir.clone(), 0, 0);
        let cfg = SubtitleApiConfig::default();
        runtime.sync(&cfg, &logger);
        runtime.sync(&cfg, &logger);
        assert!(runtime.endpoint().is_none());
        assert!(runtime.drain().is_empty());
        assert!(!dir.join(DISCOVERY_FILE_NAME).exists());
        drop(runtime);
        let _ = fs::remove_dir_all(&dir);
    }
}
