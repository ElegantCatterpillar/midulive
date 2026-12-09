//! Twitch Enhanced Broadcasting: Twitch decide qué calidades codificar (según
//! el equipo y los lienzos) y las recibe todas por una única conexión RTMP
//! multipista (Enhanced RTMP v2), en lugar de transcodificarlas en sus
//! servidores. Antes de emitir se pide la configuración a Twitch con un POST a
//! `GetClientConfiguration`.

use super::flv::MediaPacket;
use crate::config::{Canvas, EncoderKind, H264Profile};
use crate::i18n::tr;
use crate::twitch::http::{self, Body};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::json;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub const CONFIG_URL: &str = "https://ingest.twitch.tv/api/v3/GetClientConfiguration";

/// Estado de Enhanced Broadcasting en la emisión en curso (para la UI).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnhancedState {
    /// Pidiendo la configuración a Twitch.
    Preparing,
    /// Emitiendo estas calidades (y el aviso de Twitch, si lo hay).
    Active { summary: String, warning: Option<String> },
    /// No se pudo: Twitch recibe la emisión normal. Motivo.
    Fallback(String),
}

/// Una calidad que pide Twitch.
#[derive(Clone, Debug, PartialEq)]
pub struct TrackPlan {
    pub canvas: Canvas,
    pub width: u32,
    pub height: u32,
    pub kind: EncoderKind,
    pub profile: H264Profile,
    pub kbps: u32,
    pub keyint_sec: u32,
    /// Se codifica uno de cada `divisor` frames del lienzo (p. ej. 30 fps de un lienzo a 60).
    pub divisor: u32,
}

/// Lo que hay que codificar y adónde enviarlo.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub server: String,
    pub key: String,
    pub tracks: Vec<TrackPlan>,
    /// Aviso de Twitch que no impide emitir.
    pub warning: Option<String>,
}

impl Plan {
    pub fn total_kbps(&self) -> u32 {
        self.tracks.iter().map(|t| t.kbps).sum()
    }

    pub fn summary(&self) -> String {
        self.tracks
            .iter()
            .map(|t| format!("{}p {}", t.width.min(t.height), if t.kind.is_hevc() { "HEVC" } else { "H.264" }))
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

/// Lienzo que se ofrece a Twitch: tamaño y fps.
#[derive(Clone, Copy, Debug)]
pub struct CanvasInfo {
    pub canvas: Canvas,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

/// Pide la configuración a Twitch (bloquea: llamar fuera del hilo de la UI).
pub fn request(key: &str, canvases: &[CanvasInfo]) -> Result<Plan> {
    let body = post_body(key, canvases);
    let response = http::request("POST", CONFIG_URL, &[], Body::Json(&body))
        .context(tr("No se pudo pedir la configuración a Twitch", "Could not request the configuration from Twitch"))?;
    if !response.ok() {
        bail!(
            "{}",
            trf!("Twitch respondió {}: {}", "Twitch responded {}: {}", response.status, response.error_message())
        );
    }
    let config: Config = response.json()?;
    plan(config, key, canvases)
}

fn post_body(key: &str, canvases: &[CanvasInfo]) -> serde_json::Value {
    let cpu = sysctl_string("machdep.cpu.brand_string").unwrap_or_else(|| "Apple Silicon".into());
    let total = sysctl_u64("hw.memsize").unwrap_or(0);
    let free = sysctl_u64("vm.page_free_count").unwrap_or(0).saturating_mul(sysctl_u64("hw.pagesize").unwrap_or(16384));
    #[cfg(windows)]
    let (os_version_string, release) = (String::from("Windows"), "windows");
    #[cfg(target_os = "macos")]
    let (os_version_string, release) = objc2::rc::autoreleasepool(|_| {
        let info = objc2_foundation::NSProcessInfo::processInfo();
        let version = info.operatingSystemVersion();
        let release = match version.majorVersion {
            14 => "Sonoma",
            15 => "Sequoia",
            26 => "Tahoe",
            _ => "unknown",
        };
        (info.operatingSystemVersionString().to_string(), release)
    });
    json!({
        "service": "IVS",
        "schema_version": "2025-01-25",
        "authentication": key,
        "client": {
            "name": "midulive",
            "version": env!("CARGO_PKG_VERSION"),
            "supported_codecs": ["h264", "h265"],
        },
        "capabilities": {
            "cpu": {
                "physical_cores": sysctl_u64("hw.physicalcpu").unwrap_or(1),
                "logical_cores": sysctl_u64("hw.logicalcpu").unwrap_or(1),
                "speed": null,
                "name": cpu,
            },
            "memory": { "total": total, "free": free },
            "gaming_features": null,
            "system": {
                "version": os_version_string,
                "name": "macOS",
                "build": 0,
                "release": release,
                "revision": "",
                "bits": 64,
                "arm": cfg!(target_arch = "aarch64"),
                "armEmulation": false,
            },
            // Apple Silicon: la GPU es la del SoC (vendor_id 0x106b es Apple).
            "gpu": [{
                "model": cpu,
                "vendor_id": 0x106b,
                "device_id": 0,
                "dedicated_video_memory": 0,
                "shared_system_memory": 0,
                "driver_version": null,
            }],
        },
        "preferences": {
            "maximum_aggregate_bitrate": null,
            "maximum_video_tracks": null,
            "vod_track_audio": false,
            "composition_gpu_index": 0,
            "audio_samples_per_sec": 48000,
            "audio_channels": 2,
            "audio_max_buffering_ms": 1000,
            "audio_fixed_buffering": false,
            "canvases": canvases.iter().map(|c| json!({
                "width": c.width,
                "height": c.height,
                "canvas_width": c.width,
                "canvas_height": c.height,
                "framerate": { "numerator": c.fps, "denominator": 1 },
            })).collect::<Vec<_>>(),
        },
    })
}

// ---------- Respuesta ----------

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
struct Config {
    meta: Meta,
    status: Option<Status>,
    ingest_endpoints: Vec<Endpoint>,
    encoder_configurations: Vec<EncoderConfiguration>,
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
struct Meta {
    config_id: String,
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
struct Status {
    result: String,
    html_en_us: Option<String>,
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
struct Endpoint {
    protocol: String,
    url_template: String,
    authentication: Option<String>,
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
struct EncoderConfiguration {
    #[serde(rename = "type")]
    kind: String,
    width: u32,
    height: u32,
    framerate: Option<Framerate>,
    canvas_index: usize,
    settings: Settings,
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
struct Framerate {
    numerator: u32,
    denominator: u32,
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
struct Settings {
    bitrate: u32,
    keyint_sec: u32,
    profile: String,
}

/// Texto plano de los mensajes HTML de Twitch.
fn strip_html(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn plan(config: Config, user_key: &str, canvases: &[CanvasInfo]) -> Result<Plan> {
    let message = config.status.as_ref().and_then(|s| s.html_en_us.as_deref()).map(strip_html);
    let result = config.status.as_ref().map(|s| s.result.as_str()).unwrap_or("success");
    match result {
        "error" => bail!(
            "{}",
            message.unwrap_or_else(|| tr(
                "Twitch no permite Enhanced Broadcasting ahora",
                "Twitch does not allow Enhanced Broadcasting right now"
            )
            .into())
        ),
        "warning" if config.encoder_configurations.is_empty() => {
            bail!("{}", message.unwrap_or_else(|| tr("Twitch no ha devuelto calidades", "Twitch returned no qualities").into()))
        }
        _ => {}
    }
    if config.encoder_configurations.is_empty() {
        bail!("{}", tr("Twitch no ha devuelto calidades que codificar", "Twitch returned no qualities to encode"));
    }
    // RTMPS si lo ofrece (Midulive cifra igual que con la ingesta normal).
    let endpoint = ["RTMPS", "RTMP"]
        .iter()
        .find_map(|p| config.ingest_endpoints.iter().find(|e| e.protocol.eq_ignore_ascii_case(p)))
        .context(tr("Twitch no ha devuelto servidor de ingesta", "Twitch returned no ingest server"))?;
    let server = endpoint.url_template.split("/{stream_key}").next().unwrap_or_default().trim_end_matches('/');
    super::rtmp::parse_url(server)?;
    let key = endpoint.authentication.as_deref().filter(|a| !a.is_empty()).unwrap_or(user_key);
    let key = with_config_id(key, user_key, &config.meta.config_id);

    let mut tracks = Vec::with_capacity(config.encoder_configurations.len());
    for e in &config.encoder_configurations {
        let Some(canvas) = canvases.get(e.canvas_index) else {
            bail!(
                "{}",
                trf!(
                    "Twitch pidió un lienzo que no existe ({})",
                    "Twitch asked for a canvas that does not exist ({})",
                    e.canvas_index
                )
            );
        };
        let kind = encoder_kind(&e.kind).with_context(|| trf!("Codificador no soportado: {}", "Unsupported encoder: {}", e.kind))?;
        let fps = e
            .framerate
            .as_ref()
            .filter(|f| f.numerator > 0 && f.denominator > 0)
            .map_or(canvas.fps, |f| f.numerator / f.denominator);
        if fps == 0 || canvas.fps % fps != 0 {
            bail!(
                "{}",
                trf!(
                    "Twitch pidió {fps} fps con el lienzo a {} fps",
                    "Twitch asked for {fps} fps with the canvas at {} fps",
                    canvas.fps
                )
            );
        }
        if e.width == 0 || e.height == 0 || e.settings.bitrate == 0 {
            bail!("{}", tr("Configuración de calidad incompleta", "Incomplete quality configuration"));
        }
        tracks.push(TrackPlan {
            canvas: canvas.canvas,
            width: e.width,
            height: e.height,
            kind,
            profile: match e.settings.profile.as_str() {
                "baseline" => H264Profile::Baseline,
                "main" => H264Profile::Main,
                _ => H264Profile::High,
            },
            kbps: e.settings.bitrate,
            keyint_sec: e.settings.keyint_sec.clamp(1, 10),
            divisor: canvas.fps / fps,
        });
    }
    if tracks.len() > u8::MAX as usize {
        bail!("{}", tr("Demasiadas calidades", "Too many qualities"));
    }
    let warning = (result == "warning").then_some(message).flatten();
    Ok(Plan { server: server.to_string(), key, tracks, warning })
}

/// Tipo de codificador que pide Twitch → el de VideoToolbox equivalente. Sólo los de
/// VideoToolbox (o el códec a secas): un x264 no se puede cumplir por hardware.
fn encoder_kind(requested: &str) -> Option<EncoderKind> {
    let t = requested.to_ascii_lowercase();
    let codec = match t.strip_prefix("com.apple.videotoolbox.videoencoder.") {
        Some(rest) => rest.rsplit('.').next().unwrap_or_default(),
        None => t.as_str(),
    };
    match codec {
        "hevc" | "h265" => Some(EncoderKind::HevcHardware),
        "avc" | "h264" => Some(EncoderKind::H264Hardware),
        _ => None,
    }
}

/// La clave con su consulta original (p. ej. `bandwidthtest`) y `clientConfigId`.
fn with_config_id(key: &str, user_key: &str, config_id: &str) -> String {
    let (base, own_query) = key.split_once('?').unwrap_or((key, ""));
    let mut params: Vec<&str> = own_query.split('&').filter(|p| !p.is_empty()).collect();
    if let Some((_, user_query)) = user_key.split_once('?') {
        for p in user_query.split('&').filter(|p| !p.is_empty()) {
            if !params.contains(&p) {
                params.push(p);
            }
        }
    }
    let id_param = format!("clientConfigId={config_id}");
    if !config_id.is_empty() {
        params.push(&id_param);
    }
    if params.is_empty() { base.to_string() } else { format!("{base}?{}", params.join("&")) }
}

fn sysctl_string(name: &str) -> Option<String> {
    platform::process::sysctl_string(name)
}

fn sysctl_u64(name: &str) -> Option<u64> {
    platform::process::sysctl_u64(name)
}

// ---------- Intercalado ----------

/// Cuánto se espera de entrada a una pista atrasada antes de enviar sin ella.
const MAX_WAIT: Duration = Duration::from_millis(250);
/// Hasta dónde crece esa espera si una pista llega tarde una y otra vez (un
/// Media Engine muy cargado): unos cientos de ms más de latencia en Twitch
/// son mejor que una calidad congelada pidiendo keyframes que también llegan tarde.
const MAX_WAIT_CAP: Duration = Duration::from_secs(1);
const WAIT_DECAY_AFTER: Duration = Duration::from_secs(60);

/// Ordena por tiempo los paquetes de varias pistas, que cada codificador
/// entrega en su propio hilo: la conexión multipista los espera en orden de tiempo.
/// Cada pista llega ya en orden: basta con esperar a tener un paquete de
/// todas y sacar el más antiguo.
pub struct Interleaver {
    queues: Vec<VecDeque<(Instant, MediaPacket)>>,
    last_media: Option<u32>,
    /// Espera actual a una pista atrasada (crece si alguna llega tarde y vuelve
    /// poco a poco a `MAX_WAIT` cuando lleva un minuto estable).
    wait: Duration,
    last_late: Option<Instant>,
}

impl Interleaver {
    pub fn new(tracks: usize) -> Self {
        Self {
            queues: (0..=tracks.max(1)).map(|_| VecDeque::new()).collect(),
            last_media: None,
            wait: MAX_WAIT,
            last_late: None,
        }
    }

    /// Añade un paquete y devuelve los que ya pueden salir, en orden.
    #[cfg(test)]
    pub fn push(&mut self, pkt: MediaPacket, now: Instant, late_video: impl FnMut(u8)) -> Vec<MediaPacket> {
        let mut ready = Vec::new();
        self.push_with(pkt, now, late_video, |pkt| ready.push(pkt));
        ready
    }

    /// Añade un paquete y pasa a `emit`, en orden, los que ya pueden salir
    /// (sin reservar una lista por paquete).
    pub fn push_with(&mut self, pkt: MediaPacket, now: Instant, mut late_video: impl FnMut(u8), mut emit: impl FnMut(MediaPacket)) {
        let audio = self.queues.len() - 1;
        let track = if pkt.kind == super::flv::PacketKind::Audio {
            audio
        } else {
            let t = pkt.track as usize;
            if t >= audio {
                return;
            }
            t
        };
        if self.wait > MAX_WAIT && self.last_late.is_some_and(|t| now.saturating_duration_since(t) >= WAIT_DECAY_AFTER) {
            self.wait = (self.wait / 2).max(MAX_WAIT);
            self.last_late = (self.wait > MAX_WAIT).then_some(now);
        }
        self.queues[track].push_back((now, pkt));
        loop {
            let all = self.queues.iter().all(|q| !q.is_empty());
            let stale = self
                .queues
                .iter()
                .filter_map(|q| q.front())
                .any(|(t, _)| now.saturating_duration_since(*t) >= self.wait);
            if !all && !stale {
                break;
            }
            let Some(next) = self
                .queues
                .iter()
                .enumerate()
                .filter_map(|(i, q)| q.front().map(|(_, p)| (p.ts_ms, !p.header, i)))
                .min_by(|(a, ha, i), (b, hb, j)| ((*a).wrapping_sub(*b) as i32).cmp(&0).then(ha.cmp(hb)).then(i.cmp(j)))
                .map(|(_, _, i)| i)
            else {
                break;
            };
            let Some((_, pkt)) = self.queues[next].pop_front() else { break };
            if !pkt.header {
                if self.last_media.is_some_and(|last| (pkt.ts_ms.wrapping_sub(last) as i32) < 0) {
                    // Tras el tiempo máximo de espera, esta muestra pertenece al pasado.
                    if pkt.kind == super::flv::PacketKind::Video {
                        late_video(pkt.track);
                        self.last_late = Some(now);
                        if self.wait < MAX_WAIT_CAP {
                            self.wait = (self.wait * 2).min(MAX_WAIT_CAP);
                            log::warn!("Twitch: la pista {} llega tarde; se espera hasta {} ms", pkt.track, self.wait.as_millis());
                        }
                    }
                    continue;
                }
                self.last_media = Some(pkt.ts_ms);
            }
            emit(pkt);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::flv::PacketKind;

    fn canvases() -> Vec<CanvasInfo> {
        vec![
            CanvasInfo { canvas: Canvas::Main, width: 1920, height: 1080, fps: 60 },
            CanvasInfo { canvas: Canvas::Vertical, width: 1080, height: 1920, fps: 60 },
        ]
    }

    /// Respuesta real de Twitch (Dual Format) con la clave cambiada.
    const DUAL: &str = r#"{
        "meta": {"schema_version": "2025-01-25", "service": "IVS", "config_id": "abc-123"},
        "ingest_endpoints": [
            {"protocol": "RTMP", "url_template": "rtmp://ingest.global-contribute.live-video.net/app/{stream_key}", "authentication": "live_server"},
            {"protocol": "RTMPS", "url_template": "rtmps://ingest.global-contribute.live-video.net/app/{stream_key}", "authentication": "live_server"}
        ],
        "encoder_configurations": [
            {"type": "com.apple.videotoolbox.videoencoder.ave.avc", "width": 1920, "height": 1080, "canvas_index": 0,
             "framerate": {"numerator": 60, "denominator": 1},
             "settings": {"bitrate": 7500, "bframes": false, "keyint_sec": 2, "profile": "main", "rate_control": "CBR"}},
            {"type": "com.apple.videotoolbox.videoencoder.ave.hevc", "width": 1080, "height": 1920, "canvas_index": 1,
             "framerate": {"numerator": 30, "denominator": 1},
             "settings": {"bitrate": 5000, "bframes": false, "keyint_sec": 2, "profile": "main", "rate_control": "CBR"}}
        ],
        "audio_configurations": {"live": [{"codec": "aac", "track_id": 0, "channels": 2, "settings": {"bitrate": 160}}], "vod": []}
    }"#;

    #[test]
    fn interpreta_la_respuesta_de_twitch() {
        let config: Config = serde_json::from_str(DUAL).unwrap();
        let plan = plan(config, "live_user?bandwidthtest=true", &canvases()).unwrap();
        assert_eq!(plan.server, "rtmps://ingest.global-contribute.live-video.net/app");
        assert_eq!(plan.key, "live_server?bandwidthtest=true&clientConfigId=abc-123");
        assert_eq!(plan.tracks.len(), 2);
        assert_eq!(plan.tracks[0].kind, EncoderKind::H264Hardware);
        assert_eq!((plan.tracks[0].canvas, plan.tracks[0].divisor), (Canvas::Main, 1));
        assert_eq!(plan.tracks[1].kind, EncoderKind::HevcHardware);
        assert_eq!((plan.tracks[1].canvas, plan.tracks[1].divisor), (Canvas::Vertical, 2));
        assert_eq!(plan.total_kbps(), 12_500);
        assert_eq!(plan.summary(), "1080p H.264 · 1080p HEVC");
    }

    #[test]
    fn errores_de_twitch() {
        let config: Config = serde_json::from_str(
            r#"{"status": {"result": "error", "html_en_us": "<p>Your <b>GPU</b> is not supported.</p>"}}"#,
        )
        .unwrap();
        let err = plan(config, "k", &canvases()).unwrap_err();
        assert_eq!(err.to_string(), "Your GPU is not supported.");
        let config: Config = serde_json::from_str(r#"{"status": {"result": "warning"}}"#).unwrap();
        assert!(plan(config, "k", &canvases()).is_err());
        let mut config: Config = serde_json::from_str(DUAL).unwrap();
        config.encoder_configurations[0].kind = "obs_x264".into();
        assert!(plan(config, "k", &canvases()).is_err(), "sólo codificadores por hardware de VideoToolbox");
    }

    #[test]
    fn clave_sin_consulta() {
        assert_eq!(with_config_id("live_x", "live_x", "id"), "live_x?clientConfigId=id");
        assert_eq!(with_config_id("live_x", "live_x", ""), "live_x");
    }

    #[test]
    fn el_cuerpo_lleva_los_lienzos() {
        let body = post_body("k", &canvases());
        assert_eq!(body["client"]["name"], "midulive");
        assert_eq!(body["preferences"]["canvases"][1]["height"], 1920);
        assert!(body["capabilities"]["memory"]["total"].as_u64().unwrap() > 0);
    }

    fn video(track: u8, ts_ms: u32) -> MediaPacket {
        MediaPacket { kind: PacketKind::Video, ts_ms, data: vec![track].into(), keyframe: false, header: false, track }
    }

    #[test]
    fn intercala_por_tiempo() {
        let mut il = Interleaver::new(2);
        let t0 = Instant::now();
        // Un AAC posterior permite ordenar ambas calidades de vídeo.
        assert!(il.push(super::super::flv::audio_frame(&[], 90), t0, |_| unreachable!()).is_empty());
        // La pista 1 va por delante: espera a la 0.
        assert!(il.push(video(1, 0), t0, |_| unreachable!()).is_empty());
        assert!(il.push(video(1, 33), t0, |_| unreachable!()).is_empty());
        let pairs = |v: Vec<MediaPacket>| v.iter().map(|p| (p.track, p.ts_ms)).collect::<Vec<_>>();
        // Sin el siguiente de la 0 no se sabe si llegará algo anterior a (1, 0).
        assert_eq!(pairs(il.push(video(0, 0), t0, |_| unreachable!())), [(0, 0)]);
        assert_eq!(pairs(il.push(video(0, 33), t0, |_| unreachable!())), [(1, 0), (0, 33)]);
        // Si la pista 0 se para, la 1 no se queda bloqueada para siempre.
        let ready = il.push(video(1, 66), t0 + MAX_WAIT, |_| unreachable!());
        assert_eq!(pairs(ready.clone()), [(1, 33), (1, 66), (0, 90)]);
        assert_eq!(ready.last().unwrap().kind, PacketKind::Audio);
        // La pista 0 vuelve tarde: su imagen antigua no puede hacer retroceder el directo.
        let later = t0 + MAX_WAIT * 2;
        assert!(il.push(video(0, 40), later, |_| unreachable!()).is_empty());
        let mut late = Vec::new();
        assert!(il.push(video(1, 120), later + MAX_WAIT, |track| late.push(track)).is_empty());
        assert_eq!(late, [0]);
    }

    #[test]
    fn una_pista_que_llega_tarde_amplia_la_espera() {
        let mut il = Interleaver::new(2);
        let t0 = Instant::now();
        let audio = |ts| super::super::flv::audio_frame(&[], ts);
        assert!(il.push(video(1, 0), t0, |_| unreachable!()).is_empty());
        assert!(il.push(audio(10), t0, |_| unreachable!()).is_empty());
        // La pista 0 no llega: a los 250 ms se sigue sin ella.
        assert!(!il.push(audio(20), t0 + MAX_WAIT, |_| unreachable!()).is_empty());
        // Su frame atrasado ya no puede salir: se descarta y la espera se dobla.
        let mut late = Vec::new();
        il.push(video(0, 0), t0 + MAX_WAIT, |t| late.push(t));
        il.push(video(1, 33), t0 + MAX_WAIT, |t| late.push(t));
        assert_eq!(late, [0]);
        assert_eq!(il.wait, MAX_WAIT * 2);
        // Ahora se espera más a esa pista antes de enviar sin ella: el frame de
        // la pista 1 lleva 400 ms en cola (más que los 250 de antes) y sigue esperando...
        let t1 = t0 + MAX_WAIT + Duration::from_millis(400);
        assert!(il.push(audio(40), t1, |_| unreachable!()).is_empty());
        // ...y si la pista 0 llega dentro de ese margen, sale en orden sin perder nada.
        let ready = il.push(video(0, 33), t1, |_| unreachable!());
        assert!(ready.iter().any(|p| p.track == 0 && p.ts_ms == 33));
        // Nunca pasa de 1 s.
        for _ in 0..10 {
            il.wait = (il.wait * 2).min(MAX_WAIT_CAP);
        }
        assert_eq!(il.wait, MAX_WAIT_CAP);
    }
}
