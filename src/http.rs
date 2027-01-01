//! Adapted from santissimoo/imessage-mcp (MIT, copyright 2026 santissimoo).
//! MCP over streamable HTTP, bound to loopback and gated by a bearer token.
//! Every POST is answered with one JSON body; there are no sessions or streams.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

const DEFAULT_PORT: u16 = 4320;
const ENDPOINT_PATH: &str = "/whatsapp/mcp";
const TOKEN_FILE_OVERRIDE: &str = "WHATSAPP_MCP_TOKEN_FILE";
const SOCKET_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HEADER_BYTES: u64 = 16 * 1024;
const MAX_BODY_BYTES: usize = crate::MAX_REQUEST as usize;
const MIN_TOKEN_LENGTH: usize = 32;
const MAX_CONNECTIONS: usize = 32;

fn token_path() -> PathBuf {
    if let Some(overridden) = std::env::var_os(TOKEN_FILE_OVERRIDE) {
        return PathBuf::from(overridden);
    }
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
        .join("Library/Application Support/whatsapp-mcp/token")
}

pub fn serve(database: PathBuf) -> Result<(), String> {
    let port = match std::env::var("WHATSAPP_MCP_PORT") {
        Ok(value) => value
            .parse::<u16>()
            .map_err(|_| "Invalid WHATSAPP_MCP_PORT")?,
        Err(_) => DEFAULT_PORT,
    };
    let token = Arc::new(read_token(&token_path())?);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .map_err(|error| format!("Cannot listen on 127.0.0.1:{port}: {error}"))?;
    let address = listener.local_addr().map_err(|error| error.to_string())?;
    eprintln!("whatsapp-mcp listening on http://{address}{ENDPOINT_PATH}");
    for stream in listener.incoming().flatten() {
        // One token reference per connection, plus the listener's own reference.
        if Arc::strong_count(&token) > MAX_CONNECTIONS {
            continue;
        }
        let token = Arc::clone(&token);
        let database = database.clone();
        std::thread::spawn(move || {
            let _ = answer(stream, &token, &database);
        });
    }
    Ok(())
}

fn read_token(path: &Path) -> Result<String, String> {
    let mut file = std::fs::File::open(path).map_err(|error| {
        format!(
            "Cannot open token file {}: {error}. See README for setup.",
            path.display()
        )
    })?;
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file() || metadata.len() > 4096 {
        return Err("Expected a token file of at most 4096 bytes".into());
    }
    if metadata.permissions().mode() & 0o077 != 0 {
        return Err(format!(
            "The token file {} must be readable by its owner only (chmod 600).",
            path.display()
        ));
    }
    let mut token = String::new();
    file.read_to_string(&mut token)
        .map_err(|error| error.to_string())?;
    let token = token.trim().to_owned();
    if token.len() < MIN_TOKEN_LENGTH {
        return Err(format!(
            "The token file {} holds fewer than {MIN_TOKEN_LENGTH} characters.",
            path.display()
        ));
    }
    Ok(token)
}

struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
    }
}

struct Response {
    status: &'static str,
    extra_header: &'static str,
    body: String,
}

impl Response {
    fn empty(status: &'static str) -> Self {
        Self {
            status,
            extra_header: "",
            body: String::new(),
        }
    }

    fn core_failure() -> Self {
        Self::json(
            "500 Internal Server Error",
            &serde_json::json!({
                "jsonrpc":"2.0",
                "id":null,
                "error":{"code":-32603,"message":"WhatsApp core failed. Inspect the chat before retrying a send."}
            }),
        )
    }

    fn json(status: &'static str, body: &Value) -> Self {
        Self {
            status,
            extra_header: "Content-Type: application/json\r\n",
            body: body.to_string(),
        }
    }
}

fn answer(stream: TcpStream, token: &str, database: &Path) -> std::io::Result<()> {
    stream.set_read_timeout(Some(SOCKET_TIMEOUT))?;
    stream.set_write_timeout(Some(SOCKET_TIMEOUT))?;
    let mut reader = BufReader::new(&stream);
    let response = match read_request(&mut reader) {
        Some(request) => respond(&request, &mut reader, token, database),
        None => Response::empty("400 Bad Request"),
    };
    let mut stream = &stream;
    write!(
        stream,
        "HTTP/1.1 {}\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
        response.status,
        response.extra_header,
        response.body.len(),
        response.body
    )?;
    stream.flush()
}

fn read_request(reader: &mut impl BufRead) -> Option<Request> {
    let mut head = reader.take(MAX_HEADER_BYTES);
    let mut line = String::new();
    head.read_line(&mut line).ok()?;
    let mut request_line = line.split_whitespace();
    let method = request_line.next()?.to_string();
    let target = request_line.next()?;
    let path = target.split('?').next()?.to_string();
    let mut headers = Vec::new();
    loop {
        line.clear();
        if head.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let header = line.trim_end();
        if header.is_empty() {
            return Some(Request {
                method,
                path,
                headers,
            });
        }
        let (name, value) = header.split_once(':')?;
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
    }
}

fn respond(request: &Request, body: &mut impl Read, token: &str, database: &Path) -> Response {
    // A browser page is never a client: refusing foreign Host values and every Origin stops DNS rebinding.
    if !request.header("host").is_some_and(is_loopback_host) || request.header("origin").is_some() {
        return Response::empty("403 Forbidden");
    }
    if !is_authorized(request.header("authorization"), token) {
        return Response {
            status: "401 Unauthorized",
            extra_header: "WWW-Authenticate: Bearer\r\n",
            body: String::new(),
        };
    }
    if request.path != ENDPOINT_PATH {
        return Response::empty("404 Not Found");
    }
    if request.method != "POST" {
        return Response {
            status: "405 Method Not Allowed",
            extra_header: "Allow: POST\r\n",
            body: String::new(),
        };
    }
    let Some(length) = request
        .header("content-length")
        .and_then(|length| length.parse::<usize>().ok())
    else {
        return Response::empty("411 Length Required");
    };
    if length > MAX_BODY_BYTES {
        return Response::empty("413 Content Too Large");
    }
    let mut bytes = vec![0; length];
    if body.read_exact(&mut bytes).is_err() {
        return Response::empty("400 Bad Request");
    }
    let Ok(mut host) = crate::Host::new(database) else {
        return Response::core_failure();
    };
    match host.run("executor", &bytes) {
        Ok(Some(reply)) if reply["error"]["code"] == -32700 => {
            Response::json("400 Bad Request", &reply)
        }
        Ok(Some(reply)) => Response::json("200 OK", &reply),
        Ok(None) => Response::empty("202 Accepted"),
        Err(_) => Response::core_failure(),
    }
}

fn is_loopback_host(host: &str) -> bool {
    let name = match host.split_once(':') {
        Some((name, port)) if port.parse::<u16>().is_ok() => name,
        Some(_) => return false,
        None => host,
    };
    name == "127.0.0.1" || name.eq_ignore_ascii_case("localhost")
}

fn is_authorized(authorization: Option<&str>, token: &str) -> bool {
    let Some((scheme, presented)) = authorization.and_then(|value| value.split_once(' ')) else {
        return false;
    };
    scheme.eq_ignore_ascii_case("bearer")
        && constant_time_equals(presented.trim().as_bytes(), token.as_bytes())
}

fn constant_time_equals(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0, |difference, (a, b)| difference | (a ^ b))
            == 0
}
