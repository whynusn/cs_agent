use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Cursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use crate::api::chat_ui::CHAT_HTML;
use crate::api::decisions::{execute_prepared, prepare_decision};
use crate::api::overlay;
use crate::api::{
    authorize_overlay, authorize_request, dispatch_request, AppState, RequestContext,
};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

struct ParsedHttp {
    ctx: RequestContext,
    raw_head: Vec<u8>,
    extra: Vec<u8>,
    is_ws: bool,
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn percent_decode(input: &str, plus_as_space: bool) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let high = (bytes[index + 1] as char).to_digit(16);
                let low = (bytes[index + 2] as char).to_digit(16);
                if let (Some(high), Some(low)) = (high, low) {
                    out.push(((high << 4) | low) as u8);
                    index += 3;
                    continue;
                }
                out.push(bytes[index]);
                index += 1;
            }
            b'+' if plus_as_space => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query(query: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(percent_decode(key, true), percent_decode(value, true));
    }
    map
}

fn decode_chunked<R: Read>(reader: R) -> io::Result<Vec<u8>> {
    let mut reader = BufReader::new(reader);
    let mut body = Vec::new();
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated chunked request body",
            ));
        }
        let size_part = line.trim().split(';').next().unwrap_or("");
        let size = usize::from_str_radix(size_part, 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid chunk size"))?;
        if size == 0 {
            loop {
                let mut trailer = String::new();
                let read = reader.read_line(&mut trailer)?;
                if read == 0 || trailer == "\r\n" || trailer == "\n" {
                    break;
                }
            }
            break;
        }
        if body.len() + size > MAX_BODY_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request body is too large",
            ));
        }
        let start = body.len();
        body.resize(start + size, 0);
        reader.read_exact(&mut body[start..])?;
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf)?;
    }
    Ok(body)
}

fn read_body(
    stream: &mut TcpStream,
    headers: &HashMap<String, String>,
    extra: Vec<u8>,
) -> Result<Vec<u8>, (u16, String)> {
    if let Some(transfer_encoding) = headers.get("transfer-encoding") {
        if transfer_encoding
            .to_ascii_lowercase()
            .split(',')
            .any(|part| part.trim() == "chunked")
        {
            let reader = Cursor::new(extra).chain(&mut *stream);
            return decode_chunked(reader)
                .map_err(|error| (400, format!("invalid chunked body: {error}")));
        }
    }
    let content_length = match headers.get("content-length") {
        Some(raw) => raw
            .trim()
            .parse::<usize>()
            .map_err(|_| (400, "invalid content-length header".to_string()))?,
        None => 0,
    };
    if content_length > MAX_BODY_BYTES {
        return Err((413, "request body is too large".to_string()));
    }
    let mut body = extra;
    if body.len() > content_length {
        body.truncate(content_length);
    }
    while body.len() < content_length {
        let remaining = content_length - body.len();
        let mut chunk = vec![0u8; remaining.min(16 * 1024)];
        match stream.read(&mut chunk) {
            Ok(0) => return Err((400, "connection closed before request body".to_string())),
            Ok(read) => body.extend_from_slice(&chunk[..read]),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err((408, "timed out reading request body".to_string()));
            }
            Err(error) => return Err((400, error.to_string())),
        }
    }
    Ok(body)
}

fn read_http_request(stream: &mut TcpStream) -> Result<Option<ParsedHttp>, (u16, String)> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(position) = find_subsequence(&buffer, b"\r\n\r\n") {
            break position + 4;
        }
        if buffer.len() > MAX_HEADER_BYTES {
            return Err((431, "request headers are too large".to_string()));
        }
        match stream.read(&mut chunk) {
            Ok(0) => {
                if buffer.is_empty() {
                    return Ok(None);
                }
                return Err((400, "connection closed before request headers".to_string()));
            }
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err((408, "timed out reading request headers".to_string()));
            }
            Err(error) => return Err((400, error.to_string())),
        }
    };
    let raw_head = buffer[..header_end].to_vec();
    let extra = buffer[header_end..].to_vec();
    let head_text = String::from_utf8_lossy(&raw_head);
    let mut lines = head_text.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| (400, "missing request line".to_string()))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| (400, "missing method".to_string()))?
        .to_string();
    let target = parts
        .next()
        .ok_or_else(|| (400, "missing request target".to_string()))?;
    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            let key = name.trim().to_ascii_lowercase();
            let value = value.trim().to_string();
            headers
                .entry(key)
                .and_modify(|existing: &mut String| {
                    existing.push_str(", ");
                    existing.push_str(&value);
                })
                .or_insert(value);
        }
    }
    let (path_raw, query_raw) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (target, None),
    };
    let path = percent_decode(path_raw, false);
    let query = query_raw.map(parse_query).unwrap_or_default();
    let upgrade = headers
        .get("upgrade")
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"));
    let connection_upgrade = headers
        .get("connection")
        .is_some_and(|value| value.to_ascii_lowercase().contains("upgrade"));
    let is_ws = upgrade && connection_upgrade;
    let body = if is_ws {
        Vec::new()
    } else {
        read_body(stream, &headers, extra.clone())?
    };
    Ok(Some(ParsedHttp {
        ctx: RequestContext {
            method,
            path,
            query,
            headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        },
        raw_head,
        extra: if is_ws { extra } else { Vec::new() },
        is_ws,
    }))
}

fn status_text(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        _ => "OK",
    }
}

const CORS_HEADERS: &str = "Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type, Authorization, X-Overlay-Token, X-Collector-Token, X-Collector-Id, X-Shop-Id, X-API-Token\r\n";

fn write_response_with_extra_headers(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    extra_headers: &str,
) {
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\n{CORS_HEADERS}{extra_headers}\r\n",
        status_text(status),
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn write_response(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) {
    write_response_with_extra_headers(stream, status, content_type, body, "");
}

fn write_json_response_with_cookie(
    stream: &mut TcpStream,
    status: u16,
    value: &Value,
    cookie: &str,
) {
    let body =
        serde_json::to_vec(value).unwrap_or_else(|_| b"{\"error\":\"serialization\"}".to_vec());
    let extra_headers = if cookie.is_empty() {
        String::new()
    } else {
        format!("Set-Cookie: {cookie}\r\n")
    };
    write_response_with_extra_headers(
        stream,
        status,
        "application/json; charset=utf-8",
        &body,
        &extra_headers,
    );
}

fn write_json_response(stream: &mut TcpStream, status: u16, value: &Value) {
    write_json_response_with_cookie(stream, status, value, "");
}

fn write_sse_headers(stream: &mut TcpStream) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nX-Accel-Buffering: no\r\nConnection: close\r\nTransfer-Encoding: chunked\r\nX-Content-Type-Options: nosniff\r\n{CORS_HEADERS}\r\n"
    );
    stream.write_all(head.as_bytes())?;
    stream.flush()
}

fn write_chunk(stream: &mut TcpStream, data: &[u8]) -> io::Result<()> {
    if data.is_empty() {
        return Ok(());
    }
    let header = format!("{:x}\r\n", data.len());
    stream.write_all(header.as_bytes())?;
    stream.write_all(data)?;
    stream.write_all(b"\r\n")?;
    stream.flush()
}

fn write_sse_event(stream: &mut TcpStream, event: &str, data: &Value) -> io::Result<()> {
    let payload = format!(
        "event: {event}\ndata: {}\n\n",
        serde_json::to_string(data).unwrap_or_else(|_| "{}".to_string())
    );
    write_chunk(stream, payload.as_bytes())
}

fn stream_decision(stream: &mut TcpStream, ctx: &RequestContext, state: &Arc<AppState>) {
    if let Err((status, message)) = authorize_request(ctx, state) {
        write_json_response(stream, status, &json!({"error": message}));
        return;
    }
    let prepared = match prepare_decision(ctx, state) {
        Ok(prepared) => prepared,
        Err((status, message)) => {
            write_json_response(stream, status, &json!({"error": message}));
            return;
        }
    };
    if write_sse_headers(stream).is_err() {
        return;
    }
    let _ = write_sse_event(stream, "stage", &json!({"message": "prepare"}));
    let _ = write_sse_event(stream, "stage", &json!({"message": "generate"}));
    match execute_prepared(prepared, state) {
        Ok(value) => {
            let draft = value
                .get("draft")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !draft.is_empty() {
                let chars = draft.chars().collect::<Vec<_>>();
                for chunk in chars.chunks(12) {
                    let text = chunk.iter().collect::<String>();
                    if write_sse_event(stream, "token", &json!({"text": text})).is_err() {
                        return;
                    }
                }
            }
            let _ = write_sse_event(stream, "result", &value);
        }
        Err((_status, message)) => {
            let _ = write_sse_event(stream, "error", &json!({"message": message}));
        }
    }
    let _ = write_chunk(stream, b"");
    let _ = stream.write_all(b"0\r\n\r\n");
    let _ = stream.flush();
}

fn handle_http(mut stream: TcpStream, ctx: RequestContext, state: &Arc<AppState>) {
    let method = ctx.method.to_ascii_uppercase();
    if method == "OPTIONS" {
        write_response(&mut stream, 204, "text/plain; charset=utf-8", b"");
        return;
    }
    let path = ctx.path.trim_end_matches('/');
    if method == "GET" && matches!(path, "" | "/chat" | "/ui/chat") {
        write_response(
            &mut stream,
            200,
            "text/html; charset=utf-8",
            CHAT_HTML.as_bytes(),
        );
        return;
    }
    if method == "GET" && path == "/favicon.ico" {
        write_response(&mut stream, 204, "image/x-icon", b"");
        return;
    }
    if method == "POST" && path == "/v1/auth/login" {
        let (status, value, cookie) = crate::api::ui_login(&ctx, state);
        write_json_response_with_cookie(&mut stream, status, &value, &cookie);
        return;
    }
    if method == "POST" && path == "/v1/auth/logout" {
        let (status, value, cookie) = crate::api::ui_logout(&ctx, state);
        write_json_response_with_cookie(&mut stream, status, &value, &cookie);
        return;
    }
    if method == "POST" && (path == "/v1/context/decision/stream" || path == "/v1/decisions/stream")
    {
        stream_decision(&mut stream, &ctx, state);
        return;
    }
    let (status, value) = dispatch_request(&ctx, state);
    write_json_response(&mut stream, status, &value);
}

fn handle_connection(mut stream: TcpStream, state: &Arc<AppState>) {
    let _ = stream.set_nodelay(true);
    match read_http_request(&mut stream) {
        Ok(Some(parsed)) => {
            let path = parsed.ctx.path.trim_end_matches('/');
            if parsed.is_ws || path == "/v1/overlay/ws" {
                if !parsed.is_ws {
                    write_json_response(
                        &mut stream,
                        400,
                        &json!({"error": "websocket upgrade required"}),
                    );
                    return;
                }
                if let Err((status, message)) = authorize_overlay(&parsed.ctx, state) {
                    write_json_response(&mut stream, status, &json!({"error": message}));
                    return;
                }
                let mut prefix = parsed.raw_head;
                prefix.extend_from_slice(&parsed.extra);
                let ctx = parsed.ctx;
                let state = Arc::clone(state);
                let _ = thread::Builder::new()
                    .name("csagent-overlay-ws".to_string())
                    .stack_size(512 * 1024)
                    .spawn(move || overlay::serve_ws(stream, prefix, ctx, state));
            } else {
                handle_http(stream, parsed.ctx, state);
            }
        }
        Ok(None) => {}
        Err((status, message)) => {
            write_json_response(&mut stream, status, &json!({"error": message}));
        }
    }
}

pub fn serve(
    address: &str,
    state: Arc<AppState>,
    workers: usize,
    shutdown: Arc<AtomicBool>,
) -> Result<(), String> {
    let listener = TcpListener::bind(address).map_err(|error| error.to_string())?;
    serve_listener(listener, state, workers, shutdown)
}

pub fn serve_listener(
    listener: TcpListener,
    state: Arc<AppState>,
    workers: usize,
    shutdown: Arc<AtomicBool>,
) -> Result<(), String> {
    listener
        .set_nonblocking(true)
        .map_err(|error| error.to_string())?;
    let (sender, receiver) = mpsc::channel::<TcpStream>();
    let receiver = Arc::new(Mutex::new(receiver));
    let mut handles = Vec::new();
    for index in 0..workers.max(1) {
        let receiver = Arc::clone(&receiver);
        let state = Arc::clone(&state);
        let handle = thread::Builder::new()
            .name(format!("csagent-http-worker-{index}"))
            .spawn(move || loop {
                let stream = {
                    let guard = receiver
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    match guard.recv() {
                        Ok(stream) => stream,
                        Err(_) => break,
                    }
                };
                handle_connection(stream, &state);
            })
            .map_err(|error| error.to_string())?;
        handles.push(handle);
    }
    while !shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                if sender.send(stream).is_err() {
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                drop(sender);
                for handle in handles {
                    let _ = handle.join();
                }
                return Err(error.to_string());
            }
        }
    }
    drop(sender);
    for handle in handles {
        let _ = handle.join();
    }
    Ok(())
}
