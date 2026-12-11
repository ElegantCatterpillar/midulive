//! Chat de Twitch por IRC sobre TLS (irc.chat.twitch.tv:6697). Un hilo por
//! conexión que lee y escribe; se reconecta solo con espera creciente.

use super::api::Client;
use crate::i18n::tr;
use anyhow::{Result, anyhow, bail};
use crossbeam_channel::{Receiver, Sender};
use std::io::{ErrorKind, Read, Write};
use std::ops::Range;
#[cfg(unix)]
use std::os::fd::AsFd;
#[cfg(not(unix))]
use std::net::TcpStream as UnixStream;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const HOST: &str = "irc.chat.twitch.tv";
const PORT: u16 = 6697;
/// Plazo de cada lectura y, entre reintentos, cada cuánto se mira la orden de parar.
const POLL: Duration = Duration::from_millis(150);
/// Con la conexión abierta el hilo duerme hasta que llegan datos, un mensaje
/// saliente o la orden de parar (las despierta `Waker`); como mucho este tiempo.
const IDLE_CHECK: Duration = Duration::from_secs(5);
/// Twitch manda PING cada ~5 min, pero una conexión medio caída (NAT, router)
/// no avisa: tras este silencio se le hace PING nosotros.
const PING_AFTER: Duration = Duration::from_secs(60);
/// Tras enviar un mensaje con la conexión callada, se comprueba antes: si
/// estaba muerta, el mensaje se habría perdido sin que nadie lo supiera.
const PING_AFTER_SEND: Duration = Duration::from_secs(10);
/// Sin respuesta al PING en este tiempo, la conexión está muerta.
const PONG_WAIT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq)]
pub enum ChatStatus {
    Connecting,
    Connected,
    Disconnected(String),
}

/// De qué avisa Twitch en el chat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeKind {
    Announcement,
    /// `renewal`: la renueva (resub).
    Subscription { renewal: bool },
    /// `bundled`: una de las suscripciones de un regalo múltiple, que ya avisa
    /// por su cuenta con el total.
    Gift { bundled: bool },
    Raid,
    Streak,
    Other,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChatMessage {
    pub id: String,
    pub login: String,
    pub display_name: String,
    pub color: Option<u32>,
    pub text: String,
    /// `/me`: se pinta en el color del usuario.
    pub action: bool,
    /// Insignias en orden: (set_id, versión), p. ej. ("subscriber", "12").
    pub badges: Vec<(String, String)>,
    /// Emotes en orden: qué parte de `text` ocupan (en bytes) y su id.
    pub emotes: Vec<(Range<usize>, String)>,
    /// Suscripción, raid, anuncio… (el texto puede estar vacío).
    pub notice: Option<(NoticeKind, String)>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ChatEvent {
    Status(ChatStatus),
    Message(ChatMessage),
    /// Avisos del sistema («modo lento»…).
    Notice(String),
    /// CLEARCHAT: mensajes de un usuario borrados (baneo o timeout); `None` = todo el chat.
    Clear(Option<String>),
    /// CLEARMSG: un mensaje concreto borrado.
    Delete(String),
    /// Nombre y color propios (GLOBALUSERSTATE/USERSTATE), para pintar lo que enviamos.
    Me { display_name: String, color: Option<u32>, badges: Vec<(String, String)> },
    /// La sesión de Twitch ya no vale: el chat deja de reintentar.
    Expired,
}

/// Conexión activa. Al soltarla se cierra.
pub struct ChatHandle {
    outgoing: Sender<String>,
    stop: Arc<AtomicBool>,
    waker: Option<UnixStream>,
}

impl ChatHandle {
    pub fn send(&self, text: String) -> bool {
        if self.outgoing.try_send(text).is_err() { return false; }
        self.wake();
        true
    }

    fn wake(&self) {
        // No bloquea: si ya hay bytes pendientes, el hilo despertará igual.
        if let Some(mut waker) = self.waker.as_ref() {
            let _ = waker.write(&[1]);
        }
    }
}

impl Drop for ChatHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.wake();
    }
}

/// Extremo del hilo del chat: se vuelve legible con cada `ChatHandle::wake`.
struct Waker(Option<UnixStream>);

impl Waker {
    // Windows has no socketpair: the chat thread polls instead of waking.
    #[cfg_attr(windows, allow(dead_code))]
    fn drain(&self) {
        let mut buf = [0u8; 64];
        while let Some(mut stream) = self.0.as_ref()
            && matches!(stream.read(&mut buf), Ok(n) if n > 0)
        {}
    }
}

pub fn connect(client: Arc<Client>, login: String, events: async_channel::Sender<ChatEvent>) -> ChatHandle {
    let (outgoing, rx) = crossbeam_channel::bounded(32);
    let stop = Arc::new(AtomicBool::new(false));
    // Sin el par de sockets, el hilo se despierta cada `POLL` (como antes).
    let pair = wake_pair()
        .and_then(|(a, b)| {
            a.set_nonblocking(true)?;
            b.set_nonblocking(true)?;
            Ok((a, b))
        })
        .map_err(|e| log::warn!("Chat de Twitch: sin despertador ({e})"))
        .ok();
    let (waker, wake_rx) = match pair {
        Some((a, b)) => (Some(a), Waker(Some(b))),
        None => (None, Waker(None)),
    };
    let handle = ChatHandle { outgoing, stop: stop.clone(), waker };
    let channel = login.to_lowercase();
    let report = events.clone();
    let spawned = std::thread::Builder::new()
        .name("twitch-chat".into())
        .spawn(move || {
            let mut backoff = Duration::from_secs(1);
            while !stop.load(Ordering::Relaxed) {
                let _ = events.send_blocking(ChatEvent::Status(ChatStatus::Connecting));
                let started = Instant::now();
                match session(&client, &channel, &rx, &events, &stop, &wake_rx) {
                    // RECONNECT del servidor o parada pedida.
                    Ok(()) => backoff = Duration::from_secs(1),
                    Err(e) => {
                        if stop.load(Ordering::Relaxed) || events.is_closed() {
                            break;
                        }
                        if super::api::needs_login(&e) {
                            let _ = events.send_blocking(ChatEvent::Expired);
                            break;
                        }
                        log::warn!("Chat de Twitch: {e:#}");
                        let _ = events.send_blocking(ChatEvent::Status(ChatStatus::Disconnected(format!("{e:#}"))));
                        if started.elapsed() > Duration::from_secs(60) {
                            backoff = Duration::from_secs(1);
                        }
                        let until = Instant::now() + backoff;
                        while Instant::now() < until && !stop.load(Ordering::Relaxed) {
                            std::thread::sleep(POLL);
                        }
                        backoff = (backoff * 2).min(Duration::from_secs(30));
                    }
                }
            }
        });
    if let Err(e) = spawned {
        log::error!("Chat de Twitch: no se pudo crear su hilo: {e}");
        let _ = report.try_send(ChatEvent::Status(ChatStatus::Disconnected(trf!("sin hilo para el chat: {e}", "could not start the chat thread: {e}"))));
    }
    handle
}

fn session(
    client: &Client,
    channel: &str,
    outgoing: &Receiver<String>,
    events: &async_channel::Sender<ChatEvent>,
    stop: &AtomicBool,
    waker: &Waker,
) -> Result<()> {
    let (token, generation) = client.access_token();
    let mut stream = super::http::tls_connect(HOST, PORT, Duration::from_secs(10))?;
    let login = format!(
        "CAP REQ :twitch.tv/tags twitch.tv/commands\r\nPASS oauth:{token}\r\nNICK {channel}\r\nJOIN #{channel}\r\n"
    );
    stream.write_all(login.as_bytes())?;
    stream.flush()?;
    // Con despertador sólo se lee cuando el socket tiene datos; el plazo acota la
    // espera por un registro TLS a medias (y, sin despertador, el sondeo).
    stream.sock.set_read_timeout(Some(POLL))?;

    let mut pending = Vec::<u8>::new();
    let mut buf = [0u8; 16 * 1024];
    let mut last_data = Instant::now();
    let mut ping_sent: Option<Instant> = None;
    loop {
        if stop.load(Ordering::Relaxed) || events.is_closed() {
            let _ = stream.write_all(b"QUIT\r\n");
            return Ok(());
        }
        let mut sent = false;
        for text in outgoing.try_iter() {
            let line = format!("PRIVMSG #{channel} :{}\r\n", outgoing_text(&text));
            stream.write_all(line.as_bytes())?;
            stream.flush()?;
            sent = true;
        }
        match ping_sent {
            Some(at) if at.elapsed() >= PONG_WAIT => bail!("{}", tr("El chat dejó de responder", "The chat stopped responding")),
            Some(_) => {}
            None if last_data.elapsed() >= PING_AFTER || (sent && last_data.elapsed() >= PING_AFTER_SEND) => {
                stream.write_all(b"PING :midulive\r\n")?;
                stream.flush()?;
                ping_sent = Some(Instant::now());
            }
            None => {}
        }
        if let Some(wake) = &waker.0 {
            // Lo que rustls ya tiene descifrado se lee sin esperar al socket.
            let buffered = stream
                .conn
                .process_new_packets()
                .map_err(|e| anyhow!(e).context(tr("Conexión del chat perdida", "Chat connection lost")))?
                .plaintext_bytes_to_read()
                > 0;
            let left = match ping_sent {
                Some(at) => PONG_WAIT.saturating_sub(at.elapsed()),
                None => PING_AFTER.saturating_sub(last_data.elapsed()),
            };
            if !buffered && !socket_ready(&stream.sock, wake, waker, left.min(IDLE_CHECK)) {
                // Plazo agotado o despertador: se vuelve a mirar la parada, los envíos y el PING.
                continue;
            }
        }
        match stream.read(&mut buf) {
            Ok(0) => bail!("{}", tr("El servidor de chat cerró la conexión", "The chat server closed the connection")),
            Ok(n) => {
                last_data = Instant::now();
                ping_sent = None;
                pending.extend_from_slice(&buf[..n]);
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {
                continue;
            }
            Err(e) => return Err(anyhow!(e).context(tr("Conexión del chat perdida", "Chat connection lost"))),
        }
        let mut consumed = 0;
        let mut action_result = Ok(());
        let mut reconnect = false;
        while let Some(rel) = pending[consumed..].windows(2).position(|w| w == b"\r\n") {
            let line = String::from_utf8_lossy(&pending[consumed..consumed + rel]);
            consumed += rel + 2;
            let Some(msg) = parse(&line) else { continue };
            match msg.command.as_str() {
                "PING" => {
                    let pong = format!("PONG :{}\r\n", msg.trailing.as_deref().unwrap_or("tmi.twitch.tv"));
                    if let Err(e) = stream.write_all(pong.as_bytes()).and_then(|()| stream.flush()) {
                        action_result = Err(e.into());
                        break;
                    }
                }
                "RECONNECT" => {
                    reconnect = true;
                    break;
                }
                "NOTICE" if msg.params.first().is_some_and(|p| p == "*") => {
                    // «Login authentication failed» / «Improperly formatted auth»: token caducado.
                    let text = msg.trailing.unwrap_or_default();
                    if text.to_lowercase().contains("auth") {
                        action_result = client
                            .refresh(generation)
                            .and_then(|()| {
                                Err(anyhow!(tr(
                                    "Autenticación del chat rechazada; se reintenta con un token nuevo",
                                    "Chat authentication rejected; retrying with a new token",
                                )))
                            });
                        break;
                    }
                    let _ = events.send_blocking(ChatEvent::Notice(text));
                }
                _ => {
                    if let Some(event) = to_event(&msg, channel) {
                        let _ = events.send_blocking(event);
                    }
                }
            }
        }
        if consumed > 0 {
            pending.drain(..consumed);
        }
        action_result?;
        if reconnect {
            return Ok(());
        }
        if pending.len() > 64 * 1024 {
            bail!("{}", tr("Línea IRC demasiado larga", "IRC line too long"));
        }
    }
}

/// Par de sockets del despertador. En Windows no hay `socketpair`: el hilo
/// vuelve al sondeo cada `POLL`.
#[cfg(unix)]
fn wake_pair() -> std::io::Result<(UnixStream, UnixStream)> {
    UnixStream::pair()
}

#[cfg(not(unix))]
fn wake_pair() -> std::io::Result<(UnixStream, UnixStream)> {
    Err(std::io::Error::new(ErrorKind::Unsupported, "no socketpair on this platform"))
}

#[cfg(not(unix))]
fn socket_ready<S>(_sock: &S, _wake: &UnixStream, _waker: &Waker, _timeout: Duration) -> bool {
    true
}

/// Espera a que `sock` tenga datos (o se cierre), a que se despierte el hilo o
/// a que pase `timeout`. `true` sólo si hay algo que leer del socket.
#[cfg(unix)]
fn socket_ready(sock: &impl AsFd, wake: &UnixStream, waker: &Waker, timeout: Duration) -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let mut fds = [PollFd::new(sock, PollFlags::IN), PollFd::new(wake, PollFlags::IN)];
    // Se redondea hacia arriba al milisegundo (como antes): nunca antes de tiempo.
    let millis = timeout.as_millis().min(i32::MAX as u128 - 1) as i64 + 1;
    let timeout = Timespec { tv_sec: millis / 1000, tv_nsec: (millis % 1000) * 1_000_000 };
    let ready = poll(&mut fds, Some(&timeout)).unwrap_or(0);
    let (sock_events, wake_events) = (fds[0].revents(), fds[1].revents());
    if !wake_events.is_empty() {
        waker.drain();
    }
    ready > 0 && !sock_events.is_empty()
}

/// Texto a enviar: una sola línea de hasta 500 caracteres; `/me` se convierte en ACTION.
fn outgoing_text(text: &str) -> String {
    let line: String = text.chars().map(|c| if c == '\r' || c == '\n' { ' ' } else { c }).take(500).collect();
    match line.strip_prefix("/me ") {
        Some(action) => format!("\u{1}ACTION {action}\u{1}"),
        None => line,
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct IrcMessage {
    pub tags: Vec<(String, String)>,
    /// Nick del prefijo (`nick!user@host`).
    pub nick: Option<String>,
    pub command: String,
    pub params: Vec<String>,
    pub trailing: Option<String>,
}

impl IrcMessage {
    pub fn tag(&self, name: &str) -> Option<&str> {
        self.tags.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str()).filter(|v| !v.is_empty())
    }
}

fn unescape_tag(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some(':') => out.push(';'),
            Some('r') => out.push('\r'),
            Some('n') => out.push('\n'),
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

pub fn parse(line: &str) -> Option<IrcMessage> {
    let mut rest = line.trim_end_matches(['\r', '\n']);
    let mut msg = IrcMessage::default();
    if let Some(tags) = rest.strip_prefix('@') {
        let (tags, tail) = tags.split_once(' ')?;
        msg.tags = tags
            .split(';')
            .map(|kv| match kv.split_once('=') {
                Some((k, v)) => (k.to_string(), unescape_tag(v)),
                None => (kv.to_string(), String::new()),
            })
            .collect();
        rest = tail.trim_start();
    }
    if let Some(prefix) = rest.strip_prefix(':') {
        let (prefix, tail) = prefix.split_once(' ')?;
        msg.nick = Some(prefix.split('!').next().unwrap_or(prefix).to_string());
        rest = tail.trim_start();
    }
    let (head, trailing) = match rest.split_once(" :") {
        Some((head, trailing)) => (head, Some(trailing.to_string())),
        None => (rest, None),
    };
    let mut parts = head.split_whitespace();
    msg.command = parts.next()?.to_string();
    msg.params = parts.map(str::to_string).collect();
    msg.trailing = trailing;
    Some(msg)
}

fn parse_color(tag: Option<&str>) -> Option<u32> {
    u32::from_str_radix(tag?.strip_prefix('#')?, 16).ok()
}

fn badges(tag: Option<&str>) -> Vec<(String, String)> {
    tag.unwrap_or_default()
        .split(',')
        .filter_map(|b| b.split_once('/'))
        .map(|(set, version)| (set.to_string(), version.to_string()))
        .collect()
}

/// `25:0-4,12-16/1902:6-10`: posiciones en caracteres, con el final incluido.
fn emotes(tag: Option<&str>, text: &str) -> Vec<(Range<usize>, String)> {
    let Some(tag) = tag else { return Vec::new() };
    let mut offsets: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    offsets.push(text.len());
    let mut found: Vec<_> = tag
        .split('/')
        .filter_map(|emote| emote.split_once(':'))
        .flat_map(|(id, places)| places.split(',').map(move |place| (id, place)))
        .filter_map(|(id, place)| {
            let (first, last) = place.split_once('-')?;
            let (first, last) = (first.parse::<usize>().ok()?, last.parse::<usize>().ok()?);
            let range = *offsets.get(first)?..*offsets.get(last.checked_add(1)?)?;
            (!range.is_empty()).then(|| (range, id.to_string()))
        })
        .collect();
    found.sort_by_key(|(range, _)| range.start);
    found
}

/// Qué cuenta un USERNOTICE, sin el nombre de su autor.
fn notice(msg: &IrcMessage) -> (NoticeKind, String) {
    let param = |name: &str| msg.tag(&format!("msg-param-{name}"));
    let count = |name: &str| param(name).and_then(|n| n.parse::<u32>().ok()).unwrap_or(0);
    match msg.tag("msg-id").unwrap_or_default() {
        "announcement" => (NoticeKind::Announcement, tr("Anuncio", "Announcement").into()),
        id @ ("sub" | "resub") => {
            let plan = match param("sub-plan") {
                Some("Prime") => tr("Suscripción con Prime", "Prime subscription"),
                Some("2000") => tr("Suscripción de nivel 2", "Tier 2 subscription"),
                Some("3000") => tr("Suscripción de nivel 3", "Tier 3 subscription"),
                _ => tr("Suscripción", "Subscription"),
            };
            let months = count("cumulative-months");
            let text = if months > 1 { trf!("{plan} · {months} meses", "{plan} · {months} months") } else { plan.into() };
            (NoticeKind::Subscription { renewal: id == "resub" }, text)
        }
        "subgift" => {
            let to = param("recipient-display-name").or_else(|| param("recipient-user-name"));
            let bundled = param("community-gift-id").is_some();
            let text = match to {
                Some(to) => trf!("Regala una suscripción a {to}", "Gifts a subscription to {to}"),
                None => tr("Regala una suscripción", "Gifts a subscription").into(),
            };
            (NoticeKind::Gift { bundled }, text)
        }
        "submysterygift" => {
            let text = match count("mass-gift-count") {
                1 => tr("Regala 1 suscripción", "Gifts 1 subscription").into(),
                n => trf!("Regala {n} suscripciones", "Gifts {n} subscriptions"),
            };
            (NoticeKind::Gift { bundled: false }, text)
        }
        "raid" => {
            let text = match count("viewerCount") {
                1 => tr("Raid con 1 espectador", "Raid with 1 viewer").into(),
                n => trf!("Raid con {n} espectadores", "Raid with {n} viewers"),
            };
            (NoticeKind::Raid, text)
        }
        "viewermilestone" if param("category") == Some("watch-streak") => {
            let text = match count("value") {
                1 => tr("Racha de 1 directo", "1-stream watch streak").into(),
                n => trf!("Racha de {n} directos", "{n}-stream watch streak"),
            };
            (NoticeKind::Streak, text)
        }
        // El resto, como lo cuenta Twitch (en inglés).
        _ => (NoticeKind::Other, msg.tag("system-msg").unwrap_or(tr("Aviso", "Notice")).to_string()),
    }
}

fn to_event(msg: &IrcMessage, channel: &str) -> Option<ChatEvent> {
    let display_name = |msg: &IrcMessage| {
        msg.tag("display-name").map(str::to_string).or_else(|| msg.nick.clone()).unwrap_or_default()
    };
    match msg.command.as_str() {
        "JOIN" if msg.nick.as_deref() == Some(channel) => Some(ChatEvent::Status(ChatStatus::Connected)),
        "PRIVMSG" => {
            let raw = msg.trailing.clone().unwrap_or_default();
            let (text, action) = match raw.strip_prefix("\u{1}ACTION ") {
                Some(rest) => (rest.trim_end_matches('\u{1}').to_string(), true),
                None => (raw, false),
            };
            Some(ChatEvent::Message(ChatMessage {
                id: msg.tag("id").unwrap_or_default().to_string(),
                login: msg.nick.clone().unwrap_or_default(),
                display_name: display_name(msg),
                color: parse_color(msg.tag("color")),
                emotes: emotes(msg.tag("emotes"), &text),
                text,
                action,
                badges: badges(msg.tag("badges")),
                notice: None,
            }))
        }
        // Suscripciones, regalos, raids, anuncios…
        "USERNOTICE" => {
            let text = msg.trailing.clone().unwrap_or_default();
            Some(ChatEvent::Message(ChatMessage {
                id: msg.tag("id").unwrap_or_default().to_string(),
                login: msg.tag("login").unwrap_or_default().to_string(),
                display_name: display_name(msg),
                color: parse_color(msg.tag("color")),
                emotes: emotes(msg.tag("emotes"), &text),
                text,
                action: false,
                badges: badges(msg.tag("badges")),
                notice: Some(notice(msg)),
            }))
        }
        "NOTICE" => msg.trailing.clone().map(ChatEvent::Notice),
        "CLEARCHAT" => Some(ChatEvent::Clear(msg.trailing.clone())),
        "CLEARMSG" => msg.tag("target-msg-id").map(|id| ChatEvent::Delete(id.to_string())),
        "GLOBALUSERSTATE" | "USERSTATE" => Some(ChatEvent::Me {
            display_name: msg.tag("display-name").unwrap_or(channel).to_string(),
            color: parse_color(msg.tag("color")),
            badges: badges(msg.tag("badges")),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn idle_connection_sleeps_until_data_or_wake() {
        let (mut server, sock) = UnixStream::pair().unwrap();
        let (wake_tx, wake_rx) = UnixStream::pair().unwrap();
        wake_tx.set_nonblocking(true).unwrap();
        wake_rx.set_nonblocking(true).unwrap();
        let (outgoing, _rx) = crossbeam_channel::bounded(2);
        let handle = ChatHandle { outgoing, stop: Arc::default(), waker: Some(wake_tx) };
        let waker = Waker(Some(wake_rx));
        let wake = waker.0.as_ref().unwrap();

        // Sin nada: agota el plazo.
        let start = Instant::now();
        assert!(!socket_ready(&sock, wake, &waker, Duration::from_millis(60)));
        assert!(start.elapsed() >= Duration::from_millis(50));

        // Un envío (o soltar el handle) despierta al momento y se vacía el despertador.
        assert!(handle.send("hola".into()));
        assert!(handle.send("adiós".into()));
        assert!(!handle.send("lleno".into()));
        let start = Instant::now();
        assert!(!socket_ready(&sock, wake, &waker, Duration::from_secs(5)));
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(!socket_ready(&sock, wake, &waker, Duration::from_millis(10)), "el despertador quedó sin vaciar");

        // Datos del servidor.
        server.write_all(b"PING :tmi.twitch.tv\r\n").unwrap();
        assert!(socket_ready(&sock, wake, &waker, Duration::from_secs(5)));
        drop(handle);
        assert!(socket_ready(&sock, wake, &waker, Duration::from_secs(5)));
    }

    #[test]
    fn locates_emotes_in_bytes() {
        let text = "¡Qué Kappa! 🚀 Kappa LUL";
        let found = emotes(Some("25:5-9,14-18/425618:20-22"), text);
        let names: Vec<_> = found.iter().map(|(r, id)| (&text[r.clone()], id.as_str())).collect();
        assert_eq!(names, [("Kappa", "25"), ("Kappa", "25"), ("LUL", "425618")]);
        // Posiciones imposibles: se ignoran.
        assert!(emotes(Some("25:90-95/1:5-2/2:x-y/3"), text).is_empty());
    }

    #[test]
    fn parses_privmsg_with_tags() {
        let line = "@badge-info=;badges=broadcaster/1,premium/1;color=#FF4500;display-name=Midu\\sDev;id=abc-1 \
                    :midudev!midudev@midudev.tmi.twitch.tv PRIVMSG #midudev :hola: qué tal";
        let msg = parse(line).unwrap();
        assert_eq!(msg.command, "PRIVMSG");
        assert_eq!(msg.params, ["#midudev"]);
        assert_eq!(msg.trailing.as_deref(), Some("hola: qué tal"));
        let Some(ChatEvent::Message(m)) = to_event(&msg, "midudev") else { panic!() };
        assert_eq!(m.display_name, "Midu Dev");
        assert_eq!(m.color, Some(0xFF4500));
        assert_eq!(m.badges, [("broadcaster".into(), "1".into()), ("premium".into(), "1".into())]);
        assert_eq!(m.id, "abc-1");
        assert!(!m.action);
    }

    #[test]
    fn parses_action_and_ping() {
        let msg = parse(":viewer!viewer@viewer.tmi.twitch.tv PRIVMSG #midudev :\u{1}ACTION saluda\u{1}").unwrap();
        let Some(ChatEvent::Message(m)) = to_event(&msg, "midudev") else { panic!() };
        assert_eq!((m.display_name.as_str(), m.text.as_str(), m.action), ("viewer", "saluda", true));
        let ping = parse("PING :tmi.twitch.tv").unwrap();
        assert_eq!((ping.command.as_str(), ping.trailing.as_deref()), ("PING", Some("tmi.twitch.tv")));
    }

    #[test]
    fn moderation_events() {
        let clear = parse("@room-id=1 :tmi.twitch.tv CLEARCHAT #midudev :troll").unwrap();
        assert_eq!(to_event(&clear, "midudev"), Some(ChatEvent::Clear(Some("troll".into()))));
        let all = parse(":tmi.twitch.tv CLEARCHAT #midudev").unwrap();
        assert_eq!(to_event(&all, "midudev"), Some(ChatEvent::Clear(None)));
        let del = parse("@login=troll;target-msg-id=xyz :tmi.twitch.tv CLEARMSG #midudev :spam").unwrap();
        assert_eq!(to_event(&del, "midudev"), Some(ChatEvent::Delete("xyz".into())));
        let join = parse(":midudev!midudev@midudev.tmi.twitch.tv JOIN #midudev").unwrap();
        assert_eq!(to_event(&join, "midudev"), Some(ChatEvent::Status(ChatStatus::Connected)));
    }

    #[test]
    fn usernotice() {
        let event = |tags: &str, text: &str| {
            let line = format!("@display-name=Fan;login=fan;{tags} :tmi.twitch.tv USERNOTICE #midudev{text}");
            let Some(ChatEvent::Message(m)) = to_event(&parse(&line).unwrap(), "midudev") else { panic!("{line}") };
            assert_eq!((m.login.as_str(), m.display_name.as_str()), ("fan", "Fan"));
            let (kind, notice) = m.notice.unwrap();
            (kind, notice, m.text)
        };
        let expect = |kind, notice: &str, text: &str| (kind, notice.to_string(), text.to_string());
        assert_eq!(
            event("msg-id=resub;msg-param-cumulative-months=5;msg-param-sub-plan=Prime;system-msg=Fan\\ssubscribed", " :gracias!"),
            expect(NoticeKind::Subscription { renewal: true }, "Suscripción con Prime · 5 meses", "gracias!")
        );
        assert_eq!(
            event("msg-id=sub;msg-param-cumulative-months=1;msg-param-sub-plan=1000", ""),
            expect(NoticeKind::Subscription { renewal: false }, "Suscripción", "")
        );
        assert_eq!(event("msg-id=announcement", " :mira midu.dev"), expect(NoticeKind::Announcement, "Anuncio", "mira midu.dev"));
        assert_eq!(event("msg-id=raid;msg-param-viewerCount=120", ""), expect(NoticeKind::Raid, "Raid con 120 espectadores", ""));
        let gift = NoticeKind::Gift { bundled: false };
        assert_eq!(
            event("msg-id=submysterygift;msg-param-mass-gift-count=1;msg-param-community-gift-id=42", ""),
            expect(gift, "Regala 1 suscripción", "")
        );
        assert_eq!(event("msg-id=subgift;msg-param-recipient-display-name=Ana", ""), expect(gift, "Regala una suscripción a Ana", ""));
        // Las de un regalo múltiple llevan su id: el total ya ha avisado.
        assert_eq!(
            event("msg-id=subgift;msg-param-recipient-display-name=Ana;msg-param-community-gift-id=42", ""),
            expect(NoticeKind::Gift { bundled: true }, "Regala una suscripción a Ana", "")
        );
        assert_eq!(event("msg-id=otro;system-msg=Algo\\snuevo", ""), expect(NoticeKind::Other, "Algo nuevo", ""));
    }

    #[test]
    fn outgoing() {
        assert_eq!(outgoing_text("hola\r\nmundo"), "hola  mundo");
        assert_eq!(outgoing_text("/me saluda"), "\u{1}ACTION saluda\u{1}");
    }
}

#[cfg(test)]
mod network_tests {
    use super::*;

    /// `cargo test -- --ignored anonymous_irc` (necesita red): login anónimo de sólo lectura.
    #[test]
    #[ignore]
    fn anonymous_irc() {
        let mut stream = crate::twitch::http::tls_connect(HOST, PORT, Duration::from_secs(10)).unwrap();
        stream
            .write_all(b"CAP REQ :twitch.tv/tags twitch.tv/commands\r\nPASS SCHMOOPIIE\r\nNICK justinfan48213\r\nJOIN #twitch\r\n")
            .unwrap();
        stream.sock.set_read_timeout(Some(POLL)).unwrap();
        let (mut pending, mut buf, mut timeouts, mut joined) = (Vec::new(), [0u8; 4096], 0, false);
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(8) && !joined {
            match stream.read(&mut buf) {
                Ok(n) => pending.extend_from_slice(&buf[..n]),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => timeouts += 1,
                Err(e) => panic!("{e}"),
            }
            while let Some(end) = pending.windows(2).position(|w| w == b"\r\n") {
                let line = String::from_utf8_lossy(&pending[..end]).into_owned();
                pending.drain(..end + 2);
                println!("< {line}");
                let msg = parse(&line).unwrap();
                joined |= msg.command == "ROOMSTATE";
            }
        }
        println!("timeouts: {timeouts}");
        assert!(joined);
    }
}
