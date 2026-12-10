//! Cliente RTMP/RTMPS mínimo, sólo publicación. Sin dependencias de ffmpeg.

use super::flv::{Amf, MediaPacket, PacketKind, amf_decode_all};
use crate::i18n::tr;
use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashMap;
use bytes::Bytes;
use std::io::{self, IoSlice, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

const OUT_CHUNK_SIZE: usize = 4096;
const CONTROL_READS_PER_POLL: usize = 16;
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_DEADLINE: Duration = Duration::from_secs(15);

// Números de transacción de los comandos con los que se empieza a publicar.
const CONNECT_TXN: f64 = 1.0;
const RELEASE_STREAM_TXN: f64 = 2.0;
const FC_PUBLISH_TXN: f64 = 3.0;
const CREATE_STREAM_TXN: f64 = 4.0;
const PUBLISH_TXN: f64 = 5.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RtmpUrl {
    pub tls: bool,
    pub host: String,
    pub port: u16,
    pub app: String,
    pub tc_url: String,
}

pub fn parse_url(server: &str) -> Result<RtmpUrl> {
    let server = server.trim();
    let (tls, rest) = if let Some(rest) = server.strip_prefix("rtmps://") {
        (true, rest)
    } else if let Some(rest) = server.strip_prefix("rtmp://") {
        (false, rest)
    } else {
        bail!("{}", tr("La URL debe empezar por rtmp:// o rtmps://", "The URL must start with rtmp:// or rtmps://"));
    };
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    if authority.is_empty() {
        bail!("{}", tr("Falta el servidor en la URL", "The URL is missing the server"));
    }
    let default_port = if tls { 443 } else { 1935 };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => {
            (host.to_string(), port.parse::<u16>().context(tr("Puerto inválido", "Invalid port"))?)
        }
        _ => (authority.to_string(), default_port),
    };
    let app = path.trim_matches('/').to_string();
    let scheme = if tls { "rtmps" } else { "rtmp" };
    let tc_url = format!("{scheme}://{host}:{port}/{app}");
    Ok(RtmpUrl { tls, host, port, app, tc_url })
}

enum Transport {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Transport {
    fn socket(&self) -> &TcpStream {
        match self {
            Transport::Plain(s) => s,
            Transport::Tls(s) => &s.sock,
        }
    }
}

impl Read for Transport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Transport::Plain(s) => s.read(buf),
            Transport::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Transport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Transport::Plain(s) => s.write(buf),
            Transport::Tls(s) => s.write(buf),
        }
    }
    /// `writev` en TCP; con TLS, rustls cifra directamente desde cada tramo.
    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        match self {
            Transport::Plain(s) => s.write_vectored(bufs),
            Transport::Tls(s) => s.write_vectored(bufs),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Transport::Plain(s) => s.flush(),
            Transport::Tls(s) => s.flush(),
        }
    }
}

/// Escribe todos los tramos (como `write_all`, con escrituras vectoriales).
/// Impone un plazo total para que una red que acepta pocos bytes cada varios
/// segundos no mantenga el hilo bloqueado indefinidamente.
fn write_all_vectored(w: &mut impl Write, mut bufs: &mut [IoSlice<'_>]) -> io::Result<()> {
    IoSlice::advance_slices(&mut bufs, 0);
    let deadline = std::time::Instant::now() + WRITE_DEADLINE;
    let mut retried = false;
    while !bufs.is_empty() {
        if retried && std::time::Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                tr("tiempo de espera agotado al enviar", "timed out while sending"),
            ));
        }
        retried = true;
        match w.write_vectored(bufs) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    tr("no se pudo escribir el mensaje entero", "could not write the whole message"),
                ));
            }
            Ok(n) => IoSlice::advance_slices(&mut bufs, n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub(crate) fn tls_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            Arc::new(
                rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth(),
            )
        })
        .clone()
}

// ---------- Lectura de chunks ----------

#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub type_id: u8,
    pub stream_id: u32,
    pub timestamp: u32,
    pub payload: Vec<u8>,
}

#[derive(Default)]
struct ChunkState {
    ts_field: u32,
    timestamp: u32,
    length: usize,
    type_id: u8,
    stream_id: u32,
    buf: Vec<u8>,
}

/// Parser incremental: se le alimentan bytes y devuelve mensajes completos.
pub struct ChunkReader {
    inbuf: Vec<u8>,
    chunk_size: usize,
    states: HashMap<u32, ChunkState>,
}

impl Default for ChunkReader {
    fn default() -> Self {
        Self { inbuf: Vec::new(), chunk_size: 128, states: HashMap::new() }
    }
}

impl ChunkReader {
    pub fn feed(&mut self, bytes: &[u8]) -> io::Result<Vec<Message>> {
        let mut inbuf = std::mem::take(&mut self.inbuf);
        inbuf.extend_from_slice(bytes);
        let mut messages = Vec::new();
        let mut pos = 0;
        while let Some((used, msg)) = self.parse_chunk(&inbuf[pos..])? {
            pos += used;
            if let Some(msg) = msg {
                if msg.type_id == 1 && msg.payload.len() >= 4 {
                    let size =
                        u32::from_be_bytes(msg.payload[..4].try_into().unwrap()) & 0x7FFF_FFFF;
                    self.chunk_size = (size as usize).max(1);
                }
                messages.push(msg);
            }
        }
        inbuf.drain(..pos);
        self.inbuf = inbuf;
        Ok(messages)
    }

    /// Devuelve bytes consumidos y, si el mensaje quedó completo, el mensaje.
    #[allow(clippy::type_complexity)]
    fn parse_chunk(&mut self, data: &[u8]) -> io::Result<Option<(usize, Option<Message>)>> {
        let Some(&first) = data.first() else { return Ok(None) };
        let fmt = first >> 6;
        let (csid, mut pos) = match first & 0x3F {
            0 => {
                if data.len() < 2 {
                    return Ok(None);
                }
                (64 + data[1] as u32, 2)
            }
            1 => {
                if data.len() < 3 {
                    return Ok(None);
                }
                (64 + data[1] as u32 + ((data[2] as u32) << 8), 3)
            }
            n => (n as u32, 1),
        };
        let header_len = [11usize, 7, 3, 0][fmt as usize];
        if data.len() < pos + header_len {
            return Ok(None);
        }
        let hdr = &data[pos..pos + header_len];
        pos += header_len;

        let prev = self.states.get(&csid);
        if prev.is_none() && self.states.len() >= 64 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, tr("demasiados canales RTMP", "too many RTMP channels")));
        }
        let mut ts_field = prev.map(|s| s.ts_field).unwrap_or(0);
        let mut length = prev.map(|s| s.length).unwrap_or(0);
        let mut type_id = prev.map(|s| s.type_id).unwrap_or(0);
        let mut stream_id = prev.map(|s| s.stream_id).unwrap_or(0);
        let prev_ts = prev.map(|s| s.timestamp).unwrap_or(0);
        let mut buffered = prev.map(|s| s.buf.len()).unwrap_or(0);

        if fmt <= 2 {
            ts_field = u32::from_be_bytes([0, hdr[0], hdr[1], hdr[2]]);
        }
        if fmt <= 1 {
            length = u32::from_be_bytes([0, hdr[3], hdr[4], hdr[5]]) as usize;
            type_id = hdr[6];
        }
        if fmt == 0 {
            stream_id = u32::from_le_bytes([hdr[7], hdr[8], hdr[9], hdr[10]]);
            buffered = 0;
        }
        let mut ts_value = ts_field;
        if ts_field == 0xFF_FFFF {
            if data.len() < pos + 4 {
                return Ok(None);
            }
            ts_value = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap());
            pos += 4;
        }
        if length > 4 * 1024 * 1024 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, tr("mensaje RTMP demasiado grande", "RTMP message too large")));
        }
        let timestamp = match fmt {
            0 => ts_value,
            1 | 2 => prev_ts.wrapping_add(ts_value),
            _ => prev_ts,
        };
        let remaining = length.saturating_sub(buffered);
        let take = remaining.min(self.chunk_size);
        if data.len() < pos + take {
            return Ok(None);
        }
        let payload = &data[pos..pos + take];
        pos += take;

        let state = self.states.entry(csid).or_default();
        if fmt == 0 {
            state.buf.clear();
        }
        state.ts_field = ts_field;
        state.timestamp = timestamp;
        state.length = length;
        state.type_id = type_id;
        state.stream_id = stream_id;
        state.buf.extend_from_slice(payload);
        if state.buf.len() >= length {
            let payload = std::mem::take(&mut state.buf);
            Ok(Some((pos, Some(Message { type_id, stream_id, timestamp, payload }))))
        } else {
            Ok(Some((pos, None)))
        }
    }
}

/// Cabecera de chunk tipo 0 (la del primer chunk de cada mensaje).
fn message_header(out: &mut Vec<u8>, csid: u8, type_id: u8, stream_id: u32, timestamp: u32, len: usize) {
    let extended = timestamp >= 0xFF_FFFF;
    let ts_field = if extended { 0xFF_FFFF } else { timestamp };
    out.push(csid & 0x3F);
    out.extend_from_slice(&ts_field.to_be_bytes()[1..]);
    out.extend_from_slice(&(len as u32).to_be_bytes()[1..]);
    out.push(type_id);
    out.extend_from_slice(&stream_id.to_le_bytes());
    if extended {
        out.extend_from_slice(&timestamp.to_be_bytes());
    }
}

/// Cabecera de chunk tipo 3 (continuación del mismo mensaje).
fn continuation_header(out: &mut Vec<u8>, csid: u8, timestamp: u32) {
    out.push(0xC0 | (csid & 0x3F));
    if timestamp >= 0xFF_FFFF {
        out.extend_from_slice(&timestamp.to_be_bytes());
    }
}

/// Serializa un mensaje RTMP en chunks (siempre cabecera tipo 0). El cliente
/// envía con `Outgoing`, que produce los mismos bytes sin copiar el payload.
#[cfg(test)]
pub fn write_chunks(
    out: &mut Vec<u8>,
    csid: u8,
    type_id: u8,
    stream_id: u32,
    timestamp: u32,
    payload: &[u8],
    chunk_size: usize,
) {
    message_header(out, csid, type_id, stream_id, timestamp, payload.len());
    for (i, chunk) in payload.chunks(chunk_size).enumerate() {
        if i > 0 {
            continuation_header(out, csid, timestamp);
        }
        out.extend_from_slice(chunk);
    }
}

/// Mensajes pendientes de enviar, ya troceados en chunks. Las cabeceras se
/// escriben en `headers`; los payloads se envían desde los `Bytes` de cada
/// paquete (compartidos por todos los destinos) con una escritura vectorial,
/// sin copiarlos a un búfer intermedio.
#[derive(Default)]
struct Outgoing {
    headers: Vec<u8>,
    /// Tramos en orden de envío.
    parts: Vec<Part>,
    payloads: Vec<Bytes>,
    /// Bytes en cola.
    len: usize,
}

enum Part {
    /// Rango de `headers`.
    Header(std::ops::Range<usize>),
    /// Rango del payload `payloads[índice]`.
    Payload(usize, std::ops::Range<usize>),
}

impl Outgoing {
    fn push_header(&mut self, write: impl FnOnce(&mut Vec<u8>)) {
        let start = self.headers.len();
        write(&mut self.headers);
        let end = self.headers.len();
        self.len += end - start;
        match self.parts.last_mut() {
            // Cabeceras seguidas (mensajes sin payload): un solo tramo.
            Some(Part::Header(range)) if range.end == start => range.end = end,
            _ => self.parts.push(Part::Header(start..end)),
        }
    }

    /// Añade un mensaje con la misma forma que `write_chunks`.
    fn push_message(&mut self, csid: u8, type_id: u8, stream_id: u32, timestamp: u32, payload: &Bytes, chunk_size: usize) {
        self.push_header(|out| message_header(out, csid, type_id, stream_id, timestamp, payload.len()));
        if payload.is_empty() {
            return;
        }
        let index = self.payloads.len();
        self.payloads.push(payload.clone());
        let mut start = 0;
        while start < payload.len() {
            if start > 0 {
                self.push_header(|out| continuation_header(out, csid, timestamp));
            }
            let end = (start + chunk_size).min(payload.len());
            self.parts.push(Part::Payload(index, start..end));
            self.len += end - start;
            start = end;
        }
    }

    fn write_to(&self, w: &mut impl Write) -> io::Result<()> {
        let mut slices: Vec<IoSlice<'_>> = self
            .parts
            .iter()
            .map(|part| match part {
                Part::Header(range) => IoSlice::new(&self.headers[range.clone()]),
                Part::Payload(index, range) => IoSlice::new(&self.payloads[*index][range.clone()]),
            })
            .collect();
        write_all_vectored(w, &mut slices)
    }

    fn clear(&mut self) {
        self.headers.clear();
        self.parts.clear();
        self.payloads.clear();
        self.len = 0;
    }
}

// ---------- Cliente ----------

pub struct RtmpClient {
    io: Transport,
    reader: ChunkReader,
    outgoing: Outgoing,
    stream_id: u32,
    key: String,
    window: u32,
    bytes_in: u64,
    bytes_acked: u64,
    pub bytes_sent: u64,
}

impl RtmpClient {
    /// Conecta, hace el handshake y deja el stream en estado "publicando".
    pub fn connect(server: &str, key: &str, hevc: bool) -> Result<Self> {
        let url = parse_url(server)?;
        let key = key.trim();
        if key.is_empty() {
            bail!("{}", tr("Falta la clave de emisión", "The stream key is missing"));
        }
        let addrs: Vec<_> = (url.host.as_str(), url.port)
            .to_socket_addrs()
            .with_context(|| trf!("No se pudo resolver {}", "Could not resolve {}", url.host))?
            .collect();
        let mut sock = None;
        let mut last_err = None;
        let per_addr = if addrs.len() > 1 { Duration::from_secs(4) } else { IO_TIMEOUT };
        let connect_deadline = std::time::Instant::now() + WRITE_DEADLINE;
        for addr in addrs {
            let left = connect_deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break;
            }
            match TcpStream::connect_timeout(&addr, per_addr.min(left)) {
                Ok(s) => {
                    sock = Some(s);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let sock = sock.ok_or_else(|| {
            anyhow!(
                "{}",
                trf!(
                    "No se pudo conectar a {}:{} ({})",
                    "Could not connect to {}:{} ({})",
                    url.host,
                    url.port,
                    last_err.map(|e| e.to_string()).unwrap_or_else(|| tr("sin direcciones", "no addresses").into())
                )
            )
        })?;
        sock.set_nodelay(true).ok();
        sock.set_read_timeout(Some(IO_TIMEOUT))?;
        sock.set_write_timeout(Some(IO_TIMEOUT))?;

        let io = if url.tls {
            let name = rustls::pki_types::ServerName::try_from(url.host.clone())
                .map_err(|_| anyhow!("{}", tr("Nombre de servidor inválido para TLS", "Invalid server name for TLS")))?;
            let conn = rustls::ClientConnection::new(tls_config(), name)?;
            Transport::Tls(Box::new(rustls::StreamOwned::new(conn, sock)))
        } else {
            Transport::Plain(sock)
        };

        let mut client = RtmpClient {
            io,
            reader: ChunkReader::default(),
            outgoing: Outgoing::default(),
            stream_id: 0,
            key: key.to_string(),
            window: 2_500_000,
            bytes_in: 0,
            bytes_acked: 0,
            bytes_sent: 0,
        };
        client.handshake().context(tr("Fallo en el handshake RTMP", "RTMP handshake failed"))?;
        client.send_raw(2, 1, 0, 0, &(OUT_CHUNK_SIZE as u32).to_be_bytes())?;

        let mut props = vec![
            ("app".to_string(), Amf::str(&url.app)),
            ("type".to_string(), Amf::str("nonprivate")),
            ("flashVer".to_string(), Amf::str("FMLE/3.0 (compatible; Midulive)")),
            ("tcUrl".to_string(), Amf::str(&url.tc_url)),
        ];
        if hevc {
            props.push(("fourCcList".to_string(), Amf::StrictArray(vec![Amf::str("hvc1")])));
        }
        client.send_command(0, &[Amf::str("connect"), Amf::Number(CONNECT_TXN), Amf::Object(props)])?;
        client.wait_result(CONNECT_TXN).context(tr("El servidor rechazó la conexión", "The server rejected the connection"))?;

        let key_amf = Amf::str(key);
        client.send_command(0, &[Amf::str("releaseStream"), Amf::Number(RELEASE_STREAM_TXN), Amf::Null, key_amf.clone()])?;
        client.send_command(0, &[Amf::str("FCPublish"), Amf::Number(FC_PUBLISH_TXN), Amf::Null, key_amf.clone()])?;
        client.send_command(0, &[Amf::str("createStream"), Amf::Number(CREATE_STREAM_TXN), Amf::Null])?;
        let result =
            client.wait_result(CREATE_STREAM_TXN).context(tr("No se pudo crear el stream", "Could not create the stream"))?;
        client.stream_id = result.get(3).and_then(Amf::as_f64).unwrap_or(1.0) as u32;

        let sid = client.stream_id;
        client.send_command(sid, &[Amf::str("publish"), Amf::Number(PUBLISH_TXN), Amf::Null, key_amf, Amf::str("live")])?;
        client.wait_publish_start().context(tr(
            "El servidor rechazó la publicación (¿clave incorrecta?)",
            "The server rejected publishing (wrong key?)",
        ))?;
        Ok(client)
    }

    fn handshake(&mut self) -> Result<()> {
        let mut c0c1 = vec![0u8; 1537];
        c0c1[0] = 3;
        // Bytes pseudoaleatorios: no tienen valor criptográfico en RTMP simple.
        let mut seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9)
            | 1;
        for byte in &mut c0c1[9..] {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            *byte = seed as u8;
        }
        self.io.write_all(&c0c1)?;
        self.io.flush()?;
        let mut s0s1s2 = vec![0u8; 1 + 1536 + 1536];
        self.io.read_exact(&mut s0s1s2)?;
        if s0s1s2[0] != 3 {
            bail!("{}", trf!("Versión RTMP no soportada: {}", "Unsupported RTMP version: {}", s0s1s2[0]));
        }
        self.io.write_all(&s0s1s2[1..1537])?;
        self.io.flush()?;
        Ok(())
    }

    /// Envía un mensaje de control o un comando (detrás de lo que hubiera en cola).
    fn send_raw(&mut self, csid: u8, type_id: u8, stream_id: u32, ts: u32, payload: &[u8]) -> io::Result<usize> {
        let payload = Bytes::copy_from_slice(payload);
        self.outgoing.push_message(csid, type_id, stream_id, ts, &payload, OUT_CHUNK_SIZE);
        self.flush_pending()
    }

    pub fn flush_pending(&mut self) -> io::Result<usize> {
        let n = self.outgoing.len;
        if n > 0 {
            self.outgoing.write_to(&mut self.io)?;
            self.io.flush()?;
            self.bytes_sent += n as u64;
            self.outgoing.clear();
        }
        Ok(n)
    }

    fn send_command(&mut self, stream_id: u32, values: &[Amf]) -> io::Result<()> {
        let mut body = Vec::with_capacity(256);
        for v in values {
            v.encode(&mut body);
        }
        self.send_raw(3, 20, stream_id, 0, &body).map(|_| ())
    }

    /// Añade un mensaje completo. Varios mensajes listos pueden compartir una escritura TLS/TCP.
    pub fn queue_media(&mut self, pkt: &MediaPacket) -> usize {
        let csid = match pkt.kind {
            PacketKind::Audio => 4,
            PacketKind::Video => 6,
            PacketKind::Script => 5,
        };
        self.outgoing.push_message(csid, pkt.kind.tag_type(), self.stream_id, pkt.ts_ms, &pkt.data, OUT_CHUNK_SIZE);
        self.outgoing.len
    }

    fn read_messages_blocking(&mut self) -> Result<Vec<Message>> {
        let mut buf = [0u8; 4096];
        let n = match self.io.read(&mut buf) {
            Ok(0) => bail!("{}", tr("El servidor cerró la conexión", "The server closed the connection")),
            Ok(n) => n,
            // Mensajes claros para los dos casos habituales de clave o servidor incorrectos.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                bail!("{}", tr("El servidor cerró la conexión", "The server closed the connection"))
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                bail!("{}", tr("El servidor no respondió a tiempo", "The server did not respond in time"))
            }
            Err(e) => return Err(e.into()),
        };
        self.bytes_in += n as u64;
        let messages = self.reader.feed(&buf[..n])?;
        Ok(messages)
    }

    fn handle_control(&mut self, msg: &Message) -> Result<Option<Vec<Amf>>> {
        match msg.type_id {
            5 if msg.payload.len() >= 4 => {
                self.window = u32::from_be_bytes(msg.payload[..4].try_into().unwrap()).max(1);
            }
            6 => {
                let window = self.window.to_be_bytes();
                self.send_raw(2, 5, 0, 0, &window)?;
            }
            4 if msg.payload.len() >= 6 && msg.payload[..2] == [0, 6] => {
                // Ping → Pong.
                let mut pong = vec![0, 7];
                pong.extend_from_slice(&msg.payload[2..6]);
                self.send_raw(2, 4, 0, 0, &pong)?;
            }
            20 => return Ok(Some(amf_decode_all(&msg.payload))),
            17 if !msg.payload.is_empty() => return Ok(Some(amf_decode_all(&msg.payload[1..]))),
            _ => {}
        }
        Ok(None)
    }

    // Un mensaje puede ocupar varias ventanas. El servidor puede esperar el ACK
    // antes de completar el mensaje, incluso si sólo hemos recibido un fragmento.
    fn acknowledge_received(&mut self) -> io::Result<()> {
        if self.bytes_in - self.bytes_acked >= u64::from(self.window) {
            let ack = (self.bytes_in as u32).to_be_bytes();
            self.send_raw(2, 3, 0, 0, &ack)?;
            self.bytes_acked = self.bytes_in;
        }
        Ok(())
    }

    fn wait_result(&mut self, txn: f64) -> Result<Vec<Amf>> {
        self.wait_command(|cmd| {
            let name = cmd.first().and_then(Amf::as_str);
            let matches_txn = cmd.get(1).and_then(Amf::as_f64) == Some(txn);
            if matches_txn && name == Some("_error") {
                bail!("{}", describe_status(cmd));
            }
            Ok(matches_txn && name == Some("_result"))
        })
    }

    fn wait_publish_start(&mut self) -> Result<()> {
        self.wait_command(|cmd| Ok(status_code(cmd) == Some("NetStream.Publish.Start")))?;
        Ok(())
    }

    fn wait_command(&mut self, matches: impl Fn(&[Amf]) -> Result<bool>) -> Result<Vec<Amf>> {
        let deadline = std::time::Instant::now() + IO_TIMEOUT * 2;
        loop {
            if std::time::Instant::now() >= deadline {
                bail!("{}", tr("El servidor no respondió a tiempo", "The server did not respond in time"));
            }
            let mut found = None;
            for msg in self.read_messages_blocking()? {
                if let Some(cmd) = self.handle_control(&msg)? {
                    let matched = matches(&cmd)?;
                    if is_legacy_call_error(&cmd) {
                        log::warn!("RTMP: error en releaseStream/FCPublish ignorado ({})", describe_status(&cmd));
                        continue;
                    }
                    check_fatal_status(&cmd)?;
                    if matched {
                        found = Some(cmd);
                    }
                }
            }
            self.acknowledge_received()?;
            // Un ping o cambio de ventana puede venir detrás de la respuesta
            // esperada en la misma lectura TCP/TLS.
            if let Some(cmd) = found {
                return Ok(cmd);
            }
        }
    }

    /// Drena sin bloquear lo que envíe el servidor (acks, pings, errores).
    pub fn poll_incoming(&mut self) -> Result<()> {
        self.io.socket().set_nonblocking(true)?;
        let mut buf = [0u8; 4096];
        let mut pending = Vec::new();
        let mut result = Ok(());
        // Cede al envío de audio y vídeo aunque sigan entrando controles.
        for _ in 0..CONTROL_READS_PER_POLL {
            match self.io.read(&mut buf) {
                Ok(0) => {
                    result = Err(anyhow!("{}", tr("El servidor cerró la conexión", "The server closed the connection")));
                    break;
                }
                Ok(n) => {
                    self.bytes_in += n as u64;
                    match self.reader.feed(&buf[..n]) {
                        Ok(msgs) => pending.extend(msgs),
                        Err(e) => {
                            result = Err(e.into());
                            break;
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    result = Err(anyhow!("{}", tr("El servidor cerró la conexión", "The server closed the connection")));
                    break;
                }
                Err(e) => {
                    result = Err(e.into());
                    break;
                }
            }
        }
        self.io.socket().set_nonblocking(false)?;
        // Si el servidor envió un error de estado seguido de FIN, se informa del
        // motivo real antes del cierre del socket (sin intentar responder por él).
        for msg in &pending {
            match msg.type_id {
                20 => check_fatal_status(&amf_decode_all(&msg.payload))?,
                17 if !msg.payload.is_empty() => check_fatal_status(&amf_decode_all(&msg.payload[1..]))?,
                _ => {}
            }
        }
        result?;
        for msg in pending {
            if let Some(cmd) = self.handle_control(&msg)? {
                check_fatal_status(&cmd)?;
            }
        }
        self.acknowledge_received()?;
        Ok(())
    }

    /// Cierre ordenado (mejor esfuerzo).
    pub fn close(mut self) {
        let key = Amf::str(&self.key);
        let sid = self.stream_id;
        let _ = self.io.socket().set_write_timeout(Some(Duration::from_secs(2)));
        let sent = self
            .flush_pending()
            .and_then(|_| self.send_command(sid, &[Amf::str("FCUnpublish"), Amf::Number(6.0), Amf::Null, key]))
            .and_then(|_| {
                self.send_command(sid, &[Amf::str("deleteStream"), Amf::Number(7.0), Amf::Null, Amf::Number(sid as f64)])
            });
        if sent.is_err() {
            return;
        }
        if let Transport::Tls(tls) = &mut self.io {
            tls.conn.send_close_notify();
            if tls.flush().is_err() {
                return;
            }
        }
        // Un cierre completo con ACKs de RTMP pendientes de lectura puede
        // provocar un RST y truncar los últimos datos ya escritos en TCP.
        // El FIN va detrás de los datos; drena la respuesta sin retener el hilo
        // indefinidamente si el servidor mantiene abierto su lado.
        let mut socket = self.io.socket();
        if socket.shutdown(std::net::Shutdown::Write).is_ok() {
            let until = std::time::Instant::now() + Duration::from_secs(2);
            let mut buf = [0; 4096];
            while let Some(left) = until.checked_duration_since(std::time::Instant::now()) {
                if left.is_zero() || socket.set_read_timeout(Some(left)).is_err() {
                    break;
                }
                match socket.read(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        }
    }
}

fn status_info(cmd: &[Amf]) -> Option<&Amf> {
    let name = cmd.first().and_then(Amf::as_str)?;
    if name != "onStatus" && name != "_error" {
        return None;
    }
    cmd.iter().skip(2).find(|v| matches!(v, Amf::Object(_) | Amf::EcmaArray(_)))
}

fn status_code(cmd: &[Amf]) -> Option<&str> {
    status_info(cmd)?.get("code")?.as_str()
}

fn describe_status(cmd: &[Amf]) -> String {
    let info = status_info(cmd);
    let code = info.and_then(|i| i.get("code")).and_then(Amf::as_str).unwrap_or("error");
    let desc = info.and_then(|i| i.get("description")).and_then(Amf::as_str).unwrap_or("");
    if desc.is_empty() { code.to_string() } else { format!("{code}: {desc}") }
}

/// `_error` en respuesta a releaseStream o FCPublish: son comandos heredados de
/// Flash Media Server que muchos servidores no implementan y que no hacen falta
/// para publicar; lo que cuenta es la respuesta a createStream y publish.
fn is_legacy_call_error(cmd: &[Amf]) -> bool {
    cmd.first().and_then(Amf::as_str) == Some("_error")
        && cmd.get(1).and_then(Amf::as_f64).is_some_and(|txn| txn == RELEASE_STREAM_TXN || txn == FC_PUBLISH_TXN)
}

fn check_fatal_status(cmd: &[Amf]) -> Result<()> {
    let name = cmd.first().and_then(Amf::as_str).unwrap_or("");
    if name == "close" {
        bail!("{}", tr("El servidor cerró el stream", "The server closed the stream"));
    }
    let Some(info) = status_info(cmd) else { return Ok(()) };
    let level = info.get("level").and_then(Amf::as_str).unwrap_or("");
    let code = info.get("code").and_then(Amf::as_str).unwrap_or("");
    let fatal = level == "error"
        || ["BadName", "Failed", "Rejected", "Denied", "Closed", "InvalidApp"]
            .iter()
            .any(|needle| code.contains(needle));
    if fatal {
        bail!("{}", describe_status(cmd));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loopback_client() -> (RtmpClient, TcpStream) {
        use std::net::TcpListener;
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (socket, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let client = RtmpClient {
            io: Transport::Plain(socket), reader: ChunkReader::default(), outgoing: Outgoing::default(),
            stream_id: 1, key: String::new(), window: u32::MAX, bytes_in: 0, bytes_acked: 0, bytes_sent: 0,
        };
        (client, peer)
    }

    /// Acepta como mucho `max` bytes por llamada, repartidos entre los tramos.
    struct Trickle {
        wire: Vec<u8>,
        max: usize,
    }

    impl Write for Trickle {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let n = buf.len().min(self.max);
            self.wire.extend_from_slice(&buf[..n]);
            Ok(n)
        }
        fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
            let mut left = self.max;
            for buf in bufs {
                let n = buf.len().min(left);
                self.wire.extend_from_slice(&buf[..n]);
                left -= n;
                if left == 0 {
                    break;
                }
            }
            Ok(self.max - left)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn queued_messages_match_write_chunks_through_partial_vectored_writes() {
        let big: Vec<u8> = (0..3 * OUT_CHUNK_SIZE + 17).map(|i| i as u8).collect();
        let messages: [(u8, u8, u32, Vec<u8>); 5] = [
            (6, 9, 40, big.clone()),
            (4, 8, 41, vec![0xAF, 1, 2, 3]),
            (5, 18, 0, Vec::new()),
            (6, 9, 0x0100_0000, big[..OUT_CHUNK_SIZE + 1].to_vec()),
            (3, 20, 7, vec![9; OUT_CHUNK_SIZE]),
        ];
        let mut expected = Vec::new();
        let mut queue = Outgoing::default();
        for (csid, type_id, ts, payload) in &messages {
            write_chunks(&mut expected, *csid, *type_id, 1, *ts, payload, OUT_CHUNK_SIZE);
            queue.push_message(*csid, *type_id, 1, *ts, &Bytes::from(payload.clone()), OUT_CHUNK_SIZE);
        }
        assert_eq!(queue.len, expected.len());
        for max in [1, 7, 4097, usize::MAX] {
            let mut out = Trickle { wire: Vec::new(), max };
            queue.write_to(&mut out).unwrap();
            assert_eq!(out.wire, expected, "{max} bytes por escritura");
        }
    }

    #[test]
    fn close_delivers_queued_media_before_unpublishing() {
        let (mut client, mut peer) = loopback_client();
        let frame = super::super::flv::audio_frame(&[1, 2, 3], 123);
        client.queue_media(&frame);
        let close = std::thread::spawn(move || client.close());
        // Aún puede llegar tráfico del servidor mientras recibe nuestro FIN.
        peer.write_all(&[0; 128]).unwrap();
        let mut wire = Vec::new();
        peer.read_to_end(&mut wire).unwrap();
        drop(peer);
        close.join().unwrap();
        let messages = ChunkReader::default().feed(&wire).unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!((messages[0].type_id, messages[0].timestamp), (8, 123));
        assert_eq!(messages[0].payload, frame.data);
        for (msg, name) in messages[1..].iter().zip(["FCUnpublish", "deleteStream"]) {
            assert_eq!(amf_decode_all(&msg.payload)[0].as_str(), Some(name));
        }
    }

    #[test]
    fn coalesced_ping_and_partial_message_get_responses() {
        let (mut client, mut peer) = loopback_client();
        let mut body = Vec::new();
        for v in [Amf::str("_result"), Amf::Number(1.0)] {
            v.encode(&mut body);
        }
        let mut wire = Vec::new();
        write_chunks(&mut wire, 3, 20, 0, 0, &body, 128);
        write_chunks(&mut wire, 2, 4, 0, 0, &[0, 6, 1, 2, 3, 4], 128);
        write_chunks(&mut wire, 2, 5, 0, 0, &32u32.to_be_bytes(), 128);
        peer.write_all(&wire).unwrap();
        client.wait_result(1.0).unwrap();
        let mut expected = Vec::new();
        write_chunks(&mut expected, 2, 4, 0, 0, &[0, 7, 1, 2, 3, 4], 128);
        write_chunks(&mut expected, 2, 3, 0, 0, &(wire.len() as u32).to_be_bytes(), 128);
        let mut received = vec![0; expected.len()];
        peer.read_exact(&mut received).unwrap();
        assert_eq!(received, expected);

        let mut fragment = Vec::new();
        write_chunks(&mut fragment, 4, 18, 0, 0, &[0; 256], 128);
        peer.write_all(&fragment[..64]).unwrap();
        // poll_incoming no bloquea: espera primero a que TCP entregue el fragmento.
        client.io.socket().peek(&mut [0]).unwrap();
        client.poll_incoming().unwrap();
        expected.clear();
        write_chunks(&mut expected, 2, 3, 0, 0, &(wire.len() as u32 + 64).to_be_bytes(), 128);
        received.resize(expected.len(), 0);
        peer.read_exact(&mut received).unwrap();
        assert_eq!(received, expected);
    }

    #[test]
    fn legacy_publish_call_errors_do_not_abort_the_connection() {
        let (mut client, mut peer) = loopback_client();
        let mut wire = Vec::new();
        let failed = Amf::Object(vec![
            ("level".to_string(), Amf::str("error")),
            ("code".to_string(), Amf::str("NetConnection.Call.Failed")),
        ]);
        for txn in [RELEASE_STREAM_TXN, FC_PUBLISH_TXN] {
            let mut body = Vec::new();
            for v in [Amf::str("_error"), Amf::Number(txn), Amf::Null, failed.clone()] {
                v.encode(&mut body);
            }
            write_chunks(&mut wire, 3, 20, 0, 0, &body, 128);
        }
        let mut body = Vec::new();
        for v in [Amf::str("_result"), Amf::Number(CREATE_STREAM_TXN), Amf::Null, Amf::Number(1.0)] {
            v.encode(&mut body);
        }
        write_chunks(&mut wire, 3, 20, 0, 0, &body, 128);
        peer.write_all(&wire).unwrap();
        let result = client.wait_result(CREATE_STREAM_TXN).unwrap();
        assert_eq!(result.get(3).and_then(Amf::as_f64), Some(1.0));
    }

    #[test]
    fn other_call_errors_still_abort_the_connection() {
        let (mut client, mut peer) = loopback_client();
        let mut body = Vec::new();
        let failed = Amf::Object(vec![
            ("level".to_string(), Amf::str("error")),
            ("code".to_string(), Amf::str("NetConnection.Call.Failed")),
        ]);
        for v in [Amf::str("_error"), Amf::Number(PUBLISH_TXN), Amf::Null, failed] {
            v.encode(&mut body);
        }
        let mut wire = Vec::new();
        write_chunks(&mut wire, 3, 20, 0, 0, &body, 128);
        peer.write_all(&wire).unwrap();
        assert!(client.wait_publish_start().is_err());
    }

    #[test]
    fn parses_urls() {
        let u = parse_url("rtmps://a.rtmps.youtube.com:443/live2").unwrap();
        assert_eq!((u.tls, u.host.as_str(), u.port, u.app.as_str()), (true, "a.rtmps.youtube.com", 443, "live2"));
        let u = parse_url("rtmp://live.twitch.tv/app/").unwrap();
        assert_eq!((u.tls, u.port, u.app.as_str()), (false, 1935, "app"));
        assert_eq!(u.tc_url, "rtmp://live.twitch.tv:1935/app");
        let u = parse_url("rtmp://127.0.0.1:1936/live/extra").unwrap();
        assert_eq!(u.app, "live/extra");
        assert!(parse_url("http://example.com/x").is_err());
        assert!(parse_url("rtmp:///app").is_err());
    }

    fn roundtrip(ts: u32, len: usize, out_chunk: usize, feed_step: usize) {
        let payload: Vec<u8> = (0..len).map(|i| (i * 7) as u8).collect();
        let mut wire = Vec::new();
        // El emisor anuncia su tamaño de chunk y luego envía el mensaje.
        write_chunks(&mut wire, 2, 1, 0, 0, &(out_chunk as u32).to_be_bytes(), 128);
        write_chunks(&mut wire, 6, 9, 1, ts, &payload, out_chunk);
        let mut reader = ChunkReader::default();
        let mut got = Vec::new();
        for piece in wire.chunks(feed_step) {
            got.extend(reader.feed(piece).unwrap());
        }
        assert_eq!(got.len(), 2);
        assert_eq!(got[1], Message { type_id: 9, stream_id: 1, timestamp: ts, payload });
    }

    #[test]
    fn chunk_roundtrip() {
        roundtrip(40, 10_000, 4096, 1);
        roundtrip(40, 10_000, 4096, 777);
        roundtrip(0, 0, 4096, 5);
        roundtrip(5, 4096, 4096, 4096);
    }

    #[test]
    fn chunk_roundtrip_extended_timestamp() {
        // > 4,6 horas de emisión: timestamps extendidos en todos los chunks.
        roundtrip(0x0100_0000 + 123, 9_000, 4096, 13);
        roundtrip(0xFF_FFFF, 300, 128, 3);
    }

    #[test]
    fn detects_fatal_status() {
        let cmd = vec![
            Amf::str("onStatus"),
            Amf::Number(0.0),
            Amf::Null,
            Amf::Object(vec![
                ("level".into(), Amf::str("error")),
                ("code".into(), Amf::str("NetStream.Publish.BadName")),
                ("description".into(), Amf::str("bad key")),
            ]),
        ];
        let err = check_fatal_status(&cmd).unwrap_err().to_string();
        assert!(err.contains("BadName") && err.contains("bad key"));
        let ok = vec![
            Amf::str("onStatus"),
            Amf::Number(0.0),
            Amf::Null,
            Amf::Object(vec![
                ("level".into(), Amf::str("status")),
                ("code".into(), Amf::str("NetStream.Publish.Start")),
            ]),
        ];
        assert!(check_fatal_status(&ok).is_ok());
        assert_eq!(status_code(&ok), Some("NetStream.Publish.Start"));
    }
}
