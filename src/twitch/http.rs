//! Cliente HTTPS mínimo (HTTP/1.1, una petición por conexión) sobre el mismo
//! rustls que usa RTMPS. Suficiente para la API de Twitch, sin dependencias nuevas.

use crate::i18n::tr;
use anyhow::{Context, Result, anyhow, bail};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(15);
/// Las respuestas de la API de Twitch ocupan unos pocos KB.
const MAX_RESPONSE: usize = 4 * 1024 * 1024;

pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Response {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn json<T: serde::de::DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_slice(&self.body).context(tr("Respuesta JSON inesperada", "Unexpected JSON response"))
    }

    /// El campo `message` de los errores de Twitch, o el cuerpo tal cual.
    pub fn error_message(&self) -> String {
        #[derive(serde::Deserialize)]
        struct Error {
            message: String,
        }
        serde_json::from_slice::<Error>(&self.body)
            .map(|e| e.message)
            .unwrap_or_else(|_| String::from_utf8_lossy(&self.body).trim().chars().take(200).collect())
    }
}

/// Descarga un recurso (p. ej. la imagen de una insignia).
pub fn download(url: &str) -> Result<Vec<u8>> {
    let resp = request("GET", url, &[], Body::None)?;
    if !resp.ok() {
        bail!("{}", trf!("Descarga fallida ({}): {url}", "Download failed ({}): {url}", resp.status));
    }
    Ok(resp.body)
}

/// Abre una conexión TLS con timeouts de lectura y escritura.
pub fn tls_connect(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<rustls::StreamOwned<rustls::ClientConnection, TcpStream>> {
    let addrs: Vec<_> =
        (host, port).to_socket_addrs().with_context(|| trf!("No se pudo resolver {host}", "Could not resolve {host}"))?.collect();
    let mut last_err = None;
    let per_addr = if addrs.len() > 1 { timeout.min(Duration::from_secs(4)) } else { timeout };
    let deadline = std::time::Instant::now() + timeout;
    let sock = addrs
        .iter()
        .find_map(|addr| {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return None;
            }
            TcpStream::connect_timeout(addr, per_addr.min(left)).map_err(|e| last_err = Some(e)).ok()
        })
        .ok_or_else(|| {
            let reason = last_err.map(|e| e.to_string()).unwrap_or_else(|| tr("sin direcciones", "no addresses").into());
            anyhow!(trf!("No se pudo conectar a {host}:{port} ({reason})", "Could not connect to {host}:{port} ({reason})"))
        })?;
    sock.set_nodelay(true).ok();
    sock.set_read_timeout(Some(timeout))?;
    sock.set_write_timeout(Some(timeout))?;
    let name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|_| anyhow!(tr("Nombre de servidor inválido para TLS", "Invalid server name for TLS")))?;
    let conn = rustls::ClientConnection::new(crate::engine::rtmp::tls_config(), name)?;
    Ok(rustls::StreamOwned::new(conn, sock))
}

/// `https://host[:puerto]/ruta?consulta` → (host, puerto, "/ruta?consulta").
fn split_url(url: &str) -> Result<(&str, u16, &str)> {
    let rest = url.strip_prefix("https://").ok_or_else(|| anyhow!(tr("Sólo se admiten URLs https", "Only https URLs are supported")))?;
    let (authority, path) = match rest.find('/') {
        Some(ix) => rest.split_at(ix),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, port.parse().context(tr("Puerto inválido", "Invalid port"))?),
        None => (authority, 443),
    };
    if host.is_empty() {
        bail!("{}", tr("URL sin servidor", "URL without a server"));
    }
    Ok((host, port, path))
}

/// Codificación de porcentaje para formularios y consultas (RFC 3986, sin reservados).
pub fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Cuerpo `application/x-www-form-urlencoded`.
pub fn form(fields: &[(&str, &str)]) -> String {
    fields.iter().map(|(k, v)| format!("{}={}", encode(k), encode(v))).collect::<Vec<_>>().join("&")
}

pub enum Body<'a> {
    None,
    Form(String),
    Json(&'a serde_json::Value),
}

pub fn request(method: &str, url: &str, headers: &[(&str, &str)], body: Body) -> Result<Response> {
    fetch(method, url, headers, body, MAX_RESPONSE, &mut |_, _| {})
}

/// Descarga grande (p. ej. una versión nueva de la app) de hasta `max` bytes.
/// `progress(recibido, total)` se llama tras cada lectura del cuerpo final (el
/// de después de las redirecciones); `total` es `None` si el servidor no lo dice.
pub fn download_with_progress(url: &str, max: usize, progress: &mut dyn FnMut(usize, Option<usize>)) -> Result<Vec<u8>> {
    let resp = fetch("GET", url, &[], Body::None, max, progress)?;
    if !resp.ok() {
        bail!("{}", trf!("Descarga fallida ({}): {url}", "Download failed ({}): {url}", resp.status));
    }
    Ok(resp.body)
}

fn fetch(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Body,
    max: usize,
    progress: &mut dyn FnMut(usize, Option<usize>),
) -> Result<Response> {
    let (content_type, payload) = match body {
        Body::None => (None, Vec::new()),
        Body::Form(text) => (Some("application/x-www-form-urlencoded"), text.into_bytes()),
        Body::Json(value) => (Some("application/json"), serde_json::to_vec(value)?),
    };
    let origin_host = split_url(url)?.0.to_string();
    let mut current_url = url.to_string();
    for _ in 0..=5 {
        let (host, port, path) = split_url(&current_url)?;
        let same_host = host.eq_ignore_ascii_case(&origin_host);
        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: Midulive/{}\r\nAccept: application/json\r\nConnection: close\r\n",
            env!("CARGO_PKG_VERSION")
        );
        for (name, value) in headers {
            if !same_host && name.eq_ignore_ascii_case("authorization") {
                continue;
            }
            let clean_name: String = name.chars().filter(|c| *c != '\r' && *c != '\n').collect();
            let clean_val: String = value.chars().filter(|c| *c != '\r' && *c != '\n').collect();
            head.push_str(&format!("{clean_name}: {clean_val}\r\n"));
        }
        if let Some(content_type) = content_type {
            head.push_str(&format!("Content-Type: {content_type}\r\n"));
        }
        if !payload.is_empty() || matches!(method, "POST" | "PATCH" | "PUT") {
            head.push_str(&format!("Content-Length: {}\r\n", payload.len()));
        }
        head.push_str("\r\n");

        let mut stream = tls_connect(host, port, TIMEOUT)?;
        stream.write_all(head.as_bytes())?;
        stream.write_all(&payload)?;
        stream.flush()?;

        let mut buf = Vec::with_capacity(8 * 1024);
        let mut chunk = [0u8; 16 * 1024];
        let mut parsed_head: Option<Head> = None;
        let (resp, location) = loop {
            if parsed_head.is_none() {
                if let Some(h) = parse_head(&buf)? {
                    if h.content_length.is_some_and(|len| len > max) {
                        bail!("{}", tr("Respuesta demasiado grande", "Response too large"));
                    }
                    parsed_head = Some(h);
                } else if buf.len() > 64 * 1024 {
                    bail!("{}", tr("Cabeceras HTTP demasiado grandes", "HTTP headers too large"));
                }
            }
            if let Some(h) = &parsed_head {
                if h.location.is_none() {
                    let got = buf.len() - h.body_start;
                    progress(h.content_length.map_or(got, |total| got.min(total)), h.content_length);
                }
                if let Some(response) = finish_response(h, &buf, max)? {
                    break (response, h.location.clone());
                }
            }
            if buf.len() > max + 64 * 1024 {
                bail!("{}", tr("Respuesta demasiado grande", "Response too large"));
            }
            match stream.read(&mut chunk) {
                Ok(0) => break (parse_response_eof(&buf, max)?, parsed_head.and_then(|h| h.location)),
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                // Muchos servidores cierran sin close_notify: es el fin del cuerpo.
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    break (parse_response_eof(&buf, max)?, parsed_head.and_then(|h| h.location));
                }
                Err(e) => return Err(e).with_context(|| trf!("Error leyendo de {host}", "Error reading from {host}")),
            }
        };
        if method == "GET"
            && matches!(resp.status, 301 | 302 | 303 | 307 | 308)
            && let Some(loc) = location
        {
            current_url = if loc.starts_with('/') {
                if port == 443 { format!("https://{host}{loc}") } else { format!("https://{host}:{port}{loc}") }
            } else {
                loc
            };
            continue;
        }
        return Ok(resp);
    }
    bail!("{}", tr("Demasiadas redirecciones HTTP", "Too many HTTP redirects"))
}

struct Head {
    status: u16,
    body_start: usize,
    content_length: Option<usize>,
    chunked: bool,
    location: Option<String>,
}

fn parse_head(buf: &[u8]) -> Result<Option<Head>> {
    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else { return Ok(None) };
    let text = std::str::from_utf8(&buf[..end]).context(tr("Cabeceras HTTP no válidas", "Invalid HTTP headers"))?;
    let mut lines = text.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow!(trf!("Respuesta HTTP no válida: {status_line}", "Invalid HTTP response: {status_line}")))?;
    let (mut content_length, mut chunked, mut location) = (None, false, None);
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            content_length = Some(value.parse().context(tr("Content-Length inválido", "Invalid Content-Length"))?);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            chunked = value.to_ascii_lowercase().contains("chunked");
        } else if name.eq_ignore_ascii_case("location") && !value.is_empty() {
            location = Some(value.to_string());
        }
    }
    Ok(Some(Head { status, body_start: end + 4, content_length, chunked, location }))
}

fn finish_response(head: &Head, buf: &[u8], max: usize) -> Result<Option<Response>> {
    let rest = &buf[head.body_start..];
    // 1xx, 204 y 304 no llevan cuerpo.
    if head.status == 204 || head.status == 304 || (100..200).contains(&head.status) {
        return Ok(Some(Response { status: head.status, body: Vec::new() }));
    }
    if head.chunked {
        return Ok(decode_chunked(rest, max)?.map(|body| Response { status: head.status, body }));
    }
    match head.content_length {
        Some(len) if rest.len() >= len => Ok(Some(Response { status: head.status, body: rest[..len].to_vec() })),
        _ => Ok(None),
    }
}

/// `Ok(None)` mientras la respuesta no esté completa.
#[cfg(test)]
fn parse_response(buf: &[u8]) -> Result<Option<Response>> {
    let Some(head) = parse_head(buf)? else { return Ok(None) };
    finish_response(&head, buf, MAX_RESPONSE)
}

fn parse_response_eof(buf: &[u8], max: usize) -> Result<Response> {
    let head = parse_head(buf)?.ok_or_else(|| anyhow!(tr("La conexión se cerró antes de recibir la respuesta", "The connection closed before the response arrived")))?;
    if let Some(resp) = finish_response(&head, buf, max)? {
        return Ok(resp);
    }
    if head.chunked || head.content_length.is_some() {
        bail!("{}", tr("La conexión se cerró a mitad de la respuesta", "The connection closed in the middle of the response"));
    }
    if buf.len() - head.body_start > max {
        bail!("{}", tr("Respuesta demasiado grande", "Response too large"));
    }
    Ok(Response { status: head.status, body: buf[head.body_start..].to_vec() })
}

/// Decodifica `Transfer-Encoding: chunked`; `Ok(None)` si falta el último trozo.
/// Se llama tras cada lectura: sólo copia el cuerpo cuando ya está completo.
fn decode_chunked(data: &[u8], max: usize) -> Result<Option<Vec<u8>>> {
    let Some(len) = chunked_body(data, max, None)? else { return Ok(None) };
    let mut body = Vec::with_capacity(len);
    chunked_body(data, max, Some(&mut body))?;
    Ok(Some(body))
}

/// Recorre los trozos; con `out`, copia su contenido. Devuelve la longitud del cuerpo.
fn chunked_body(mut data: &[u8], max: usize, mut out: Option<&mut Vec<u8>>) -> Result<Option<usize>> {
    let mut total = 0usize;
    loop {
        let Some(line_end) = data.windows(2).position(|w| w == b"\r\n") else { return Ok(None) };
        let line = std::str::from_utf8(&data[..line_end]).context(tr("Trozo HTTP no válido", "Invalid HTTP chunk"))?;
        let size_text = line.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size_text, 16).with_context(|| trf!("Tamaño de trozo inválido: {line}", "Invalid chunk size: {line}"))?;
        data = &data[line_end + 2..];
        if size == 0 {
            return if data.len() >= 2 { Ok(Some(total)) } else { Ok(None) };
        }
        // Un tamaño absurdo no puede desbordar la suma (y abortar la app).
        let Some(needed) = size.checked_add(2) else { anyhow::bail!("{}", trf!("Tamaño de trozo inválido: {line}", "Invalid chunk size: {line}")) };
        if data.len() < needed {
            return Ok(None);
        }
        if &data[size..size + 2] != b"\r\n" {
            bail!("{}", tr("Trozo HTTP mal terminado", "HTTP chunk not properly terminated"));
        }
        total = total
            .checked_add(size)
            .filter(|&t| t <= max)
            .ok_or_else(|| anyhow!(tr("Respuesta demasiado grande", "Response too large")))?;
        if let Some(out) = out.as_deref_mut() {
            out.extend_from_slice(&data[..size]);
        }
        data = &data[size + 2..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_urls() {
        assert_eq!(split_url("https://api.twitch.tv/helix/users?id=1").unwrap(), ("api.twitch.tv", 443, "/helix/users?id=1"));
        assert_eq!(split_url("https://localhost:8443").unwrap(), ("localhost", 8443, "/"));
        assert!(split_url("http://api.twitch.tv/").is_err());
    }

    #[test]
    fn encodes_forms() {
        assert_eq!(encode("a b&c=d/é"), "a%20b%26c%3Dd%2F%C3%A9");
        assert_eq!(form(&[("scope", "chat:read chat:edit"), ("id", "x")]), "scope=chat%3Aread%20chat%3Aedit&id=x");
    }

    #[test]
    fn parses_content_length() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhel";
        assert!(parse_response(raw).unwrap().is_none());
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
        let r = parse_response(raw).unwrap().unwrap();
        assert_eq!((r.status, r.body.as_slice()), (200, &b"hello"[..]));
    }

    #[test]
    fn parses_chunked() {
        let raw = b"HTTP/1.1 400 Bad Request\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nWiki\r\n5;x=1\r\npedia\r\n";
        assert!(parse_response(raw).unwrap().is_none());
        let mut full = raw.to_vec();
        full.extend_from_slice(b"0\r\n\r\n");
        let r = parse_response(&full).unwrap().unwrap();
        assert_eq!((r.status, r.body.as_slice()), (400, &b"Wikipedia"[..]));
    }

    #[test]
    fn no_content_and_eof() {
        let r = parse_response(b"HTTP/1.1 204 No Content\r\n\r\n").unwrap().unwrap();
        assert_eq!(r.status, 204);
        assert!(parse_response(b"HTTP/1.1 200 OK\r\n\r\n{}").unwrap().is_none());
        assert_eq!(parse_response_eof(b"HTTP/1.1 200 OK\r\n\r\n{}", MAX_RESPONSE).unwrap().body, b"{}");
    }

    #[test]
    fn error_messages() {
        let r = Response { status: 400, body: br#"{"status":400,"message":"authorization_pending"}"#.to_vec() };
        assert_eq!(r.error_message(), "authorization_pending");
    }
}

#[cfg(test)]
mod network_tests {
    use super::*;

    /// `cargo test -- --ignored twitch_endpoints` (necesita red).
    #[test]
    #[ignore]
    fn twitch_endpoints() {
        let r = request("POST", "https://id.twitch.tv/oauth2/device", &[], Body::Form(form(&[("client_id", "x"), ("scopes", "chat:read")]))).unwrap();
        println!("device: {} {}", r.status, r.error_message());
        assert_eq!(r.status / 100, 4);
        let r = request("GET", "https://id.twitch.tv/oauth2/validate", &[("Authorization", "OAuth nope")], Body::None).unwrap();
        println!("validate: {} {}", r.status, r.error_message());
        assert_eq!(r.status, 401);
        let r = request("GET", "https://api.twitch.tv/helix/users", &[("Client-Id", "x")], Body::None).unwrap();
        println!("helix: {} {}", r.status, r.error_message());
        assert_eq!(r.status, 401);
        // Insignia «broadcaster» del CDN de Twitch.
        let png = download("https://static-cdn.jtvnw.net/badges/v1/5527c58c-fb7d-422d-b71b-f309dcb85cc1/2").unwrap();
        println!("badge: {} bytes", png.len());
        assert!(png.starts_with(b"\x89PNG"));
    }
}
