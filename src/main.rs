use std::{
    env, fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

const MAX_BODY: usize = 8 * 1024 * 1024;
const DASHBOARD: &str = include_str!("dashboard.html");

#[derive(Clone, Debug)]
struct Route {
    public: String,
    base: String,
    model: String,
    key_env: String,
}
struct State {
    routes: Vec<Route>,
    api_key: Option<String>,
    requests: AtomicU64,
    failures: AtomicU64,
}

fn parse_routes(text: &str) -> Result<Vec<Route>, String> {
    let mut routes = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<_> = line.split('|').map(str::trim).collect();
        if fields.len() != 4 || fields.iter().any(|v| v.is_empty()) {
            return Err(format!("line {}: expected four nonempty fields", i + 1));
        }
        if !(fields[1].starts_with("https://") || fields[1].starts_with("http://"))
            || fields[1]
                .chars()
                .any(|c| c.is_whitespace() || c == '"' || c == '\\')
        {
            return Err(format!("line {}: invalid provider URL", i + 1));
        }
        if fields.iter().any(|v| v.chars().any(char::is_control)) {
            return Err(format!("line {}: control character in route", i + 1));
        }
        routes.push(Route {
            public: fields[0].into(),
            base: fields[1].trim_end_matches('/').into(),
            model: fields[2].into(),
            key_env: fields[3].into(),
        });
    }
    Ok(routes)
}
fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < ' ' => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

// Parse JSON to locate the top-level model value without changing any other request fields.
struct Parser<'a> {
    s: &'a [u8],
    pos: usize,
    model: Option<(String, usize, usize)>,
}
impl<'a> Parser<'a> {
    fn ws(&mut self) {
        while self.pos < self.s.len() && matches!(self.s[self.pos], b' ' | b'\n' | b'\r' | b'\t') {
            self.pos += 1;
        }
    }
    fn string(&mut self) -> Result<String, ()> {
        if self.s.get(self.pos) != Some(&b'"') {
            return Err(());
        }
        self.pos += 1;
        let mut result = String::new();
        let mut start = self.pos;
        while self.pos < self.s.len() {
            match self.s[self.pos] {
                b'"' => {
                    result.push_str(std::str::from_utf8(&self.s[start..self.pos]).map_err(|_| ())?);
                    self.pos += 1;
                    return Ok(result);
                }
                b'\\' => {
                    result.push_str(std::str::from_utf8(&self.s[start..self.pos]).map_err(|_| ())?);
                    self.pos += 1;
                    let ch = *self.s.get(self.pos).ok_or(())?;
                    self.pos += 1;
                    match ch {
                        b'"' => result.push('"'),
                        b'\\' => result.push('\\'),
                        b'/' => result.push('/'),
                        b'b' => result.push('\u{8}'),
                        b'f' => result.push('\u{c}'),
                        b'n' => result.push('\n'),
                        b'r' => result.push('\r'),
                        b't' => result.push('\t'),
                        b'u' => {
                            let first = self.hex4()?;
                            let code = if (0xD800..=0xDBFF).contains(&first) {
                                if self.s.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                    return Err(());
                                }
                                self.pos += 2;
                                let second = self.hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&second) {
                                    return Err(());
                                }
                                0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00)
                            } else {
                                first
                            };
                            result.push(char::from_u32(code).ok_or(())?);
                        }
                        _ => return Err(()),
                    }
                    start = self.pos;
                }
                0..=31 => return Err(()),
                _ => self.pos += 1,
            }
        }
        Err(())
    }
    fn hex4(&mut self) -> Result<u32, ()> {
        let slice = self.s.get(self.pos..self.pos + 4).ok_or(())?;
        let n =
            u32::from_str_radix(std::str::from_utf8(slice).map_err(|_| ())?, 16).map_err(|_| ())?;
        self.pos += 4;
        Ok(n)
    }
    fn value(&mut self, depth: usize) -> Result<(), ()> {
        if depth > 128 {
            return Err(());
        }
        self.ws();
        match self.s.get(self.pos).copied().ok_or(())? {
            b'"' => {
                self.string()?;
            }
            b'{' => {
                self.pos += 1;
                self.ws();
                if self.s.get(self.pos) == Some(&b'}') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.ws();
                    let key = self.string()?;
                    self.ws();
                    if self.s.get(self.pos) != Some(&b':') {
                        return Err(());
                    }
                    self.pos += 1;
                    self.ws();
                    if depth == 0 && key == "model" {
                        if self.model.is_some() {
                            return Err(());
                        }
                        let start = self.pos;
                        let value = self.string()?;
                        self.model = Some((value, start, self.pos));
                    } else {
                        self.value(depth + 1)?;
                    }
                    self.ws();
                    match self.s.get(self.pos) {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            break;
                        }
                        _ => return Err(()),
                    }
                }
            }
            b'[' => {
                self.pos += 1;
                self.ws();
                if self.s.get(self.pos) == Some(&b']') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.value(depth + 1)?;
                    self.ws();
                    match self.s.get(self.pos) {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            break;
                        }
                        _ => return Err(()),
                    }
                }
            }
            b't' | b'f' | b'n' => {
                let word: &[u8] = match self.s[self.pos] {
                    b't' => b"true",
                    b'f' => b"false",
                    _ => b"null",
                };
                if self.s.get(self.pos..self.pos + word.len()) != Some(word) {
                    return Err(());
                }
                self.pos += word.len();
            }
            b'-' | b'0'..=b'9' => {
                if self.s[self.pos] == b'-' {
                    self.pos += 1;
                }
                match self.s.get(self.pos) {
                    Some(b'0') => self.pos += 1,
                    Some(b'1'..=b'9') => {
                        self.pos += 1;
                        while matches!(self.s.get(self.pos), Some(b'0'..=b'9')) {
                            self.pos += 1;
                        }
                    }
                    _ => return Err(()),
                }
                if self.s.get(self.pos) == Some(&b'.') {
                    self.pos += 1;
                    let start = self.pos;
                    while matches!(self.s.get(self.pos), Some(b'0'..=b'9')) {
                        self.pos += 1;
                    }
                    if start == self.pos {
                        return Err(());
                    }
                }
                if matches!(self.s.get(self.pos), Some(b'e' | b'E')) {
                    self.pos += 1;
                    if matches!(self.s.get(self.pos), Some(b'+' | b'-')) {
                        self.pos += 1;
                    }
                    let start = self.pos;
                    while matches!(self.s.get(self.pos), Some(b'0'..=b'9')) {
                        self.pos += 1;
                    }
                    if start == self.pos {
                        return Err(());
                    }
                }
            }
            _ => return Err(()),
        }
        Ok(())
    }
}
fn model_range(body: &[u8]) -> Result<(String, usize, usize), ()> {
    let mut p = Parser {
        s: body,
        pos: 0,
        model: None,
    };
    p.ws();
    if p.s.get(p.pos) != Some(&b'{') {
        return Err(());
    }
    p.value(0)?;
    p.ws();
    if p.pos != body.len() {
        return Err(());
    }
    p.model.ok_or(())
}
fn respond(stream: &mut TcpStream, status: &str, content_type: &str, body: &str) -> io::Result<()> {
    write!(stream, "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\n\r\n{}", status, content_type, body.len(), body)
}
fn error(stream: &mut TcpStream, status: &str, message: &str) {
    let _ = respond(
        stream,
        status,
        "application/json",
        &format!(
            "{{\"error\":{{\"message\":{},\"type\":\"router_error\"}}}}",
            quote(message)
        ),
    );
}
fn authorized(headers: &[(String, String)], key: &Option<String>) -> bool {
    match key {
        None => true,
        Some(k) => headers.iter().any(|(n, v)| {
            n == "authorization" && v.strip_prefix("Bearer ").is_some_and(|x| x == k)
        }),
    }
}
fn read_request(
    stream: &TcpStream,
) -> Result<(String, String, Vec<(String, String)>, Vec<u8>), &'static str> {
    let mut r = BufReader::new(stream);
    let mut line = String::new();
    r.read_line(&mut line).map_err(|_| "Invalid request")?;
    if line.len() > 8192 {
        return Err("Request line too long");
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().ok_or("Invalid request")?.to_string();
    let path = parts
        .next()
        .ok_or("Invalid request")?
        .split('?')
        .next()
        .unwrap_or("")
        .to_string();
    if parts.next().is_none() || parts.next().is_some() {
        return Err("Invalid request");
    }
    let mut headers = Vec::new();
    let mut size = line.len();
    loop {
        line.clear();
        if r.read_line(&mut line).map_err(|_| "Invalid headers")? == 0 {
            return Err("Incomplete headers");
        }
        size += line.len();
        if size > 32768 {
            return Err("Headers too large");
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        let (k, v) = line
            .trim_end_matches(['\r', '\n'])
            .split_once(':')
            .ok_or("Invalid header")?;
        headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
    }
    if headers.iter().any(|(n, _)| n == "transfer-encoding") {
        return Err("Transfer-Encoding is not supported");
    }
    let lengths: Vec<_> = headers
        .iter()
        .filter(|(n, _)| n == "content-length")
        .collect();
    if lengths.len() > 1 {
        return Err("Duplicate Content-Length");
    }
    let length = match lengths.first() {
        Some((_, v)) => v.parse::<usize>().map_err(|_| "Invalid Content-Length")?,
        None => 0,
    };
    if length > MAX_BODY {
        return Err("Body too large");
    }
    let mut body = vec![0; length];
    r.read_exact(&mut body).map_err(|_| "Incomplete body")?;
    Ok((method, path, headers, body))
}
fn curl_quote(s: &str) -> String {
    format!(
        "\"{}\"",
        s.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
    )
}
fn upstream(
    route: &Route,
    path: &str,
    body: &str,
    key: &str,
) -> io::Result<(
    u16,
    String,
    BufReader<std::process::ChildStdout>,
    std::process::Child,
)> {
    let mut child = Command::new("curl")
        .args([
            "-q",
            "--config",
            "-",
            "--silent",
            "--show-error",
            "--no-buffer",
            "--include",
            "--suppress-connect-headers",
            "--max-time",
            "300",
            "--connect-timeout",
            "15",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let config = format!("url = {}\nrequest = \"POST\"\nheader = \"Content-Type: application/json\"\n{}data-binary = {}\n", curl_quote(&format!("{}{}", route.base, path)), if key.is_empty() { String::new() } else { format!("header = {}\n", curl_quote(&format!("Authorization: Bearer {}", key))) }, curl_quote(body));
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(config.as_bytes())?;
    }
    let mut reader = BufReader::new(
        child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("missing stdout"))?,
    );
    // curl may print proxy CONNECT and informational responses before the actual response.
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            let _ = child.wait();
            return Err(io::Error::other("upstream connection failed"));
        }
        let status: u16 = line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| io::Error::other("invalid upstream response"))?;
        let mut content_type = "application/json".to_string();
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                return Err(io::Error::other("incomplete upstream headers"));
            }
            if line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                if k.eq_ignore_ascii_case("content-type") {
                    content_type = v.trim().to_string();
                }
            }
        }
        if (100..200).contains(&status) {
            continue;
        }
        return Ok((status, content_type, reader, child));
    }
}
fn handle(mut stream: TcpStream, state: Arc<State>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(300)));
    let (method, path, headers, body) = match read_request(&stream) {
        Ok(req) => req,
        Err(msg) => {
            error(&mut stream, "400 Bad Request", msg);
            return;
        }
    };
    if method == "GET" && (path == "/" || path == "/dashboard") {
        let _ = respond(&mut stream, "200 OK", "text/html; charset=utf-8", DASHBOARD);
        return;
    }
    if method == "GET" && path == "/health" {
        let _ = respond(
            &mut stream,
            "200 OK",
            "application/json",
            "{\"status\":\"ok\"}",
        );
        return;
    }
    if !authorized(&headers, &state.api_key) {
        error(
            &mut stream,
            "401 Unauthorized",
            "Invalid or missing API key",
        );
        return;
    }
    if method == "GET" && path == "/api/status" {
        let mut seen = Vec::new();
        for r in &state.routes {
            if !seen.contains(&r.public) {
                seen.push(r.public.clone());
            }
        }
        let routes = seen
            .iter()
            .map(|name| {
                format!(
                    "{{\"id\":{},\"providers\":{}}}",
                    quote(name),
                    state.routes.iter().filter(|r| &r.public == name).count()
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        let json = format!(
            "{{\"routes\":[{}],\"requests\":{},\"failures\":{},\"auth_enabled\":{}}}",
            routes,
            state.requests.load(Ordering::Relaxed),
            state.failures.load(Ordering::Relaxed),
            state.api_key.is_some()
        );
        let _ = respond(&mut stream, "200 OK", "application/json", &json);
        return;
    }
    if method == "GET" && path == "/v1/models" {
        let mut seen = Vec::new();
        for r in &state.routes {
            if !seen.contains(&r.public) {
                seen.push(r.public.clone());
            }
        }
        let data = seen
            .iter()
            .map(|n| {
                format!(
                    "{{\"id\":{},\"object\":\"model\",\"owned_by\":\"rust9router\"}}",
                    quote(n)
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        let _ = respond(
            &mut stream,
            "200 OK",
            "application/json",
            &format!("{{\"object\":\"list\",\"data\":[{}]}}", data),
        );
        return;
    }
    if method != "POST"
        || !matches!(
            path.as_str(),
            "/v1/chat/completions" | "/v1/completions" | "/v1/embeddings"
        )
    {
        error(&mut stream, "404 Not Found", "Endpoint not found");
        return;
    }
    let (model, start, end) = match model_range(&body) {
        Ok(m) => m,
        Err(_) => {
            error(
                &mut stream,
                "400 Bad Request",
                "Expected a valid JSON object with a string model",
            );
            return;
        }
    };
    let routes: Vec<_> = state.routes.iter().filter(|r| r.public == model).collect();
    if routes.is_empty() {
        error(&mut stream, "404 Not Found", "Unknown model");
        return;
    }
    state.requests.fetch_add(1, Ordering::Relaxed);
    for (i, route) in routes.iter().enumerate() {
        let key = if route.key_env == "-" {
            String::new()
        } else {
            match env::var(&route.key_env) {
                Ok(k) if !k.is_empty() && !k.contains(['\n', '\r']) => k,
                _ => {
                    if i + 1 < routes.len() {
                        continue;
                    }
                    state.failures.fetch_add(1, Ordering::Relaxed);
                    error(
                        &mut stream,
                        "502 Bad Gateway",
                        "Provider key is missing or invalid",
                    );
                    return;
                }
            }
        };
        let mut new_body = Vec::with_capacity(body.len());
        new_body.extend_from_slice(&body[..start]);
        new_body.extend_from_slice(quote(&route.model).as_bytes());
        new_body.extend_from_slice(&body[end..]);
        let result = upstream(
            route,
            path.strip_prefix("/v1").unwrap_or(&path),
            std::str::from_utf8(&new_body).unwrap(),
            &key,
        );
        match result {
            Ok((status, ct, mut reader, mut child)) => {
                if (status == 429 || status >= 500) && i + 1 < routes.len() {
                    let _ = child.kill();
                    let _ = child.wait();
                    continue;
                }
                if status >= 400 {
                    state.failures.fetch_add(1, Ordering::Relaxed);
                }
                if write!(stream,"HTTP/1.1 {} Upstream\r\nContent-Type: {}\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\n\r\n",status,ct).is_ok() { let _ = io::copy(&mut reader, &mut stream); }
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
            Err(_) => {
                if i + 1 < routes.len() {
                    continue;
                }
                state.failures.fetch_add(1, Ordering::Relaxed);
                error(
                    &mut stream,
                    "502 Bad Gateway",
                    "Could not connect to provider",
                );
                return;
            }
        }
    }
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let file = env::var("ROUTER_CONFIG").unwrap_or_else(|_| "routes.conf".into());
    let text = fs::read_to_string(&file).map_err(|e| {
        format!("Cannot read {file}: {e}. Copy routes.example.conf to routes.conf first.")
    })?;
    let routes = parse_routes(&text).map_err(|e| format!("Invalid configuration: {e}"))?;
    let api_key = env::var("ROUTER_API_KEY").ok().filter(|v| !v.is_empty());
    let host = env::var("HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let port = env::var("PORT").unwrap_or_else(|_| "20128".into());
    if api_key.is_none() && host != "127.0.0.1" && host != "localhost" {
        eprintln!("WARNING: listening on {host} without ROUTER_API_KEY; anyone with access can use your providers.");
    }
    let listener = TcpListener::bind(format!("{host}:{port}"))?;
    eprintln!(
        "rust9router listening on http://{host}:{port} ({} routes)",
        routes.len()
    );
    let state = Arc::new(State {
        routes,
        api_key,
        requests: AtomicU64::new(0),
        failures: AtomicU64::new(0),
    });
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let state = Arc::clone(&state);
                thread::spawn(move || handle(stream, state));
            }
            Err(e) => eprintln!("Connection error: {e}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_model_and_preserves_position() {
        let b = br#"{"messages":[{"model":"no"}],"model":"openai\/gpt-4o","stream":true}"#;
        let (m, s, e) = model_range(b).unwrap();
        assert_eq!(m, "openai/gpt-4o");
        assert_eq!(&b[s..e], br#""openai\/gpt-4o""#);
    }
    #[test]
    fn rejects_invalid_and_duplicate_model() {
        for s in [
            "{}",
            "{\"model\":1}",
            "{\"model\":\"a\",\"model\":\"b\"}",
            "{\"model\":\"a\",}",
            "{\"model\":\"a\"}x",
            "{\"model\":\"a\",\"n\":01}",
        ] {
            assert!(model_range(s.as_bytes()).is_err(), "{s}");
        }
    }
    #[test]
    fn parses_unicode() {
        assert_eq!(model_range(br#"{"model":"\uD83D\uDE80"}"#).unwrap().0, "🚀");
    }
    #[test]
    fn validates_routes() {
        assert!(parse_routes("a | ftp://bad | b | K").is_err());
        assert_eq!(
            parse_routes("# hi\na | http://localhost/v1 | b | -")
                .unwrap()
                .len(),
            1
        );
    }
}
