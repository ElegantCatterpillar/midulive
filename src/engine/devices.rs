//! Captura nativa: ScreenCaptureKit (pantalla, ventanas, audio del sistema)
//! y AVFoundation (cámaras y micrófonos).

use super::audio::{AudioInput, SAMPLE_RATE};
use super::capture::FrameSlot;
use crate::config::VideoSettings;
use objc2::MainThreadMarker;
use objc2_app_kit::NSScreen;
use objc2_core_graphics::{CGMainDisplayID, CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};
use objc2_core_media::{CMClock, CMSampleBuffer, CMTime, CMTimeFlags};
use objc2_core_video::{kCVPixelFormatType_32BGRA, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange};
use objc2_foundation::{NSNumber, NSString};
use parking_lot::Mutex;
use platform::capture::{
    CaptureSession, Permission, SampleHandler, ScreenStream, Shareable, StreamOptions, StreamTarget,
};
use platform::cm::{AudioPcm, Pcm, SampleBufferExt, host_age_secs, seconds};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

// ---------- Receptor de muestras (vídeo y audio) ----------

/// `MIDULIVE_DEBUG_CAPTURE`: traza cada muestra. Se lee una vez (consultar el
/// entorno en cada frame toma un cerrojo global y reserva memoria).
fn debug_capture() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("MIDULIVE_DEBUG_CAPTURE").is_some());
    *ON
}

/// Fallos simulados para probar la recuperación en vivo (`MIDULIVE_FAULTS`,
/// p. ej. `screen-stop=15,camera-stall=20,mic-stall=25`: segundos desde que
/// arranca cada captura). Cada fallo ocurre una sola vez por proceso.
fn fault_after(name: &str) -> Option<Duration> {
    static FAULTS: std::sync::LazyLock<Vec<(String, u64)>> = std::sync::LazyLock::new(|| {
        std::env::var("MIDULIVE_FAULTS").unwrap_or_default().split(',')
            .filter_map(|f| f.split_once('=')).filter_map(|(k, v)| Some((k.trim().to_string(), v.trim().parse().ok()?)))
            .collect()
    });
    FAULTS.iter().find(|(k, _)| k == name).map(|(_, secs)| Duration::from_secs(*secs))
}

/// La primera vez que se pregunta por el fallo `name` (si está configurado).
fn take_fault(name: &str, once: &AtomicBool) -> Option<Duration> {
    fault_after(name).filter(|_| !once.swap(true, Ordering::Relaxed))
}

/// Margen compartido para absorber variaciones en la entrega de ambas pistas.
const CAPTURE_PLAYOUT: Duration = Duration::from_millis(50);

fn capture_presentation(sample: &CMSampleBuffer, clock: Option<&CMClock>) -> Instant {
    let now = Instant::now();
    let duration = seconds(sample.duration_time());
    let duration = if (0.0..1.0).contains(&duration) { Duration::from_secs_f64(duration) } else { Duration::ZERO };
    let arrival = now.checked_sub(duration).unwrap_or(now);
    let Some(clock) = clock else { return arrival + CAPTURE_PLAYOUT };
    let age = host_age_secs(sample.pts(), clock);
    if !(-0.1..5.0).contains(&age) {
        return arrival + CAPTURE_PLAYOUT;
    }
    capture_deadline(now, age, arrival)
}

fn capture_deadline(received: Instant, age_secs: f64, earliest: Instant) -> Instant {
    let delta = Duration::from_secs_f64(age_secs.abs());
    let captured = if age_secs >= 0.0 { received.checked_sub(delta).unwrap_or(received) } else { received + delta };
    // Un dispositivo que entrega bloques muy tarde debe seguir siendo audible.
    (captured + CAPTURE_PLAYOUT).max(earliest)
}

/// Huecos de silencio que se repiten al compás del búfer del dispositivo de salida.
///
/// Con la captura abierta un rato, si una app cambia el búfer de la salida (Helium
/// lo hace al reproducir), macOS entrega el sonido del ordenador con 1-2 ms de
/// ceros en cada ciclo (512 o 1024 muestras) y suena como una interferencia.
/// Reproducido a los 19 minutos; una captura recién abierta sale limpia.
#[derive(Default)]
struct PeriodicGaps {
    /// Muestras recibidas y ceros seguidos justo antes de la actual.
    position: u64,
    silence: u64,
    /// Nivel de la última muestra con sonido.
    level: f32,
    /// Inicio del primer hueco de la serie y del último, y cuántos van.
    first: u64,
    last: u64,
    count: u32,
}

impl PeriodicGaps {
    /// Todos los tamaños de búfer habituales son múltiplos de éste.
    const CYCLE: u64 = 256;
    /// Los huecos de una serie están como mucho a esta distancia.
    const MAX_DISTANCE: u64 = 8192;
    /// Huecos que confirman el fallo: menos de medio segundo de sonido.
    const CONFIRMED: u32 = 20;

    /// Devuelve true cuando el patrón está confirmado.
    fn push(&mut self, samples: &[f32]) -> bool {
        for sample in samples {
            let level = sample.abs();
            let position = self.position;
            self.position += 1;
            if level < 1e-6 {
                self.silence += 1;
                continue;
            }
            let silence = std::mem::take(&mut self.silence);
            let before = std::mem::replace(&mut self.level, level);
            // Sólo cortes bruscos: el silencio de un vídeo entra y sale suavemente.
            if !(8..=512).contains(&silence) || before.max(level) < 5e-4 {
                continue;
            }
            let start = position - silence;
            let phase = (start - self.first) % Self::CYCLE;
            let aligned = phase <= 2 || phase >= Self::CYCLE - 2;
            if self.count == 0 || !aligned || start - self.last > Self::MAX_DISTANCE {
                self.first = start;
                self.count = 0;
            }
            self.last = start;
            self.count += 1;
        }
        self.count >= Self::CONFIRMED
    }
}

/// Lo que el hilo que vigila una captura de ScreenCaptureKit sabe de ella.
#[derive(Default)]
struct ScreenHealth {
    /// Última llamada (`sys::now_ns`), traiga imagen o no: con la pantalla
    /// quieta sigue llamando a cada intervalo sin imagen.
    alive: AtomicU64,
    /// Último paquete con sonido (`sys::now_ns`).
    heard: AtomicU64,
    /// El sonido llega roto (ver `PeriodicGaps`).
    torn: AtomicBool,
    gaps: Mutex<PeriodicGaps>,
}

impl ScreenHealth {
    fn check_audio(&self, sample: &CMSampleBuffer) {
        let _ = sample.audio_pcm(|pcm| {
            let Pcm::F32Planar(left, right) = pcm.data else { return };
            if left.iter().chain(right).any(|s| *s != 0.0) {
                self.heard.store(super::sys::now_ns(), Ordering::Relaxed);
            }
            if self.gaps.lock().push(left) {
                self.torn.store(true, Ordering::Relaxed);
            }
        });
    }
}

/// Destino de las muestras de una captura: el hueco de frames y/o la entrada de audio.
struct Sink {
    slot: Option<Arc<FrameSlot>>,
    audio: Option<Arc<AudioInput>>,
    /// Cuándo llegó la última muestra (`sys::now_ns`) en capturas AVFoundation.
    seen: Option<Arc<AtomicU64>>,
    /// La captura se ha cerrado: lo que entregue mientras se detiene ya no
    /// cuenta (si no, se mezclaría con la que la sustituye).
    cancelled: Arc<AtomicBool>,
    /// Fallo simulado: desde este instante el dispositivo «deja de entregar».
    stall_at: Option<Instant>,
    /// Sólo en capturas de ScreenCaptureKit.
    health: Option<Arc<ScreenHealth>>,
}

impl Sink {
    fn stalled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed) || self.stall_at.is_some_and(|at| Instant::now() >= at)
    }

    fn mark_alive(&self) {
        if let Some(health) = &self.health {
            health.alive.store(super::sys::now_ns(), Ordering::Relaxed);
        }
    }
}

impl SampleHandler for Sink {
    fn video(&self, sample: &CMSampleBuffer, clock: Option<&CMClock>) {
        let Some(slot) = &self.slot else { return };
        if self.stalled() {
            return;
        }
        self.mark_alive();
        // Los frames "idle" de ScreenCaptureKit no traen imagen: se ignoran.
        let image = sample.image();
        if debug_capture() {
            eprintln!("[captura] muestra de vídeo, con imagen: {}", image.is_some());
        }
        if let Some(image) = image {
            if let Some(seen) = &self.seen {
                seen.store(super::sys::now_ns(), Ordering::Relaxed);
            }
            slot.schedule(capture_presentation(sample, clock), image);
        }
    }

    fn audio(&self, sample: &CMSampleBuffer, clock: Option<&CMClock>) {
        if self.stalled() {
            return;
        }
        self.mark_alive();
        if let Some(input) = &self.audio {
            if let Some(seen) = &self.seen {
                seen.store(super::sys::now_ns(), Ordering::Relaxed);
            }
            if debug_capture() {
                eprintln!("[captura] muestra de audio");
            }
            if let Some(health) = &self.health {
                health.check_audio(sample);
            }
            push_audio_sample(sample, input, capture_presentation(sample, clock));
        }
    }
}

/// Avisa una sola vez si no se puede leer el audio (si no, el fallo pasaría
/// desapercibido: llegan muestras pero el vúmetro sigue a cero).
fn warn_audio_once(status: i32, needed: usize) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        log::warn!("No se pudo leer el audio capturado (CoreMedia {status}, lista de {needed} bytes)");
    }
}

/// Convierte un CMSampleBuffer PCM (float32 o int16, intercalado o planar) y lo
/// envía al mezclador.
fn push_audio_sample(sample: &CMSampleBuffer, input: &AudioInput, at: Instant) {
    let pushed = sample.audio_pcm(|AudioPcm { frames, rate, data }| {
        let same_rate = rate == SAMPLE_RATE || rate == 0;
        match data {
            Pcm::F32Planar(left, right) => {
                if same_rate {
                    input.push_planar(left, right, at);
                } else {
                    input.push_resampled(frames, rate, Some(at), |i| [left[i], right[i]]);
                }
            }
            Pcm::F32Interleaved(data, ch) => {
                if same_rate {
                    input.push_interleaved(data, ch, Some(at));
                } else {
                    let right = ch.min(2) - 1;
                    input.push_resampled(frames, rate, Some(at), |i| [data[i * ch], data[i * ch + right]]);
                }
            }
            Pcm::I16Interleaved(data, ch) => {
                if same_rate {
                    input.push_i16_interleaved(data, ch, Some(at));
                } else {
                    let right = ch.min(2) - 1;
                    input.push_resampled(frames, rate, Some(at), |i| {
                        [data[i * ch], data[i * ch + right]].map(|v| v as f32 / 32768.0)
                    });
                }
            }
        }
    });
    if let Err(error) = pushed {
        warn_audio_once(error.status, error.needed);
    }
}

// ---------- Permisos ----------

pub fn screen_permission() -> bool {
    CGPreflightScreenCaptureAccess()
}

/// Muestra el diálogo del sistema (sólo la primera vez).
pub fn request_screen_permission() -> bool {
    CGRequestScreenCaptureAccess()
}

/// Ejecuta `then(true)` cuando hay permiso de cámara/micrófono (pidiéndolo si hace falta).
fn with_av_permission(video: bool, then: impl Fn(bool) + Send + 'static) {
    match platform::capture::permission(video) {
        Permission::Authorized => then(true),
        Permission::NotDetermined => {
            log::info!(
                "Solicitando permiso de {} (responde al diálogo de macOS)",
                if video { "cámara" } else { "micrófono" }
            );
            platform::capture::request_permission(video, then);
        }
        Permission::Denied => then(false),
    }
}

// ---------- Enumeración ----------

#[derive(Clone, Debug, PartialEq)]
pub struct DisplayInfo {
    pub id: u32,
    /// Vacío si macOS no lo da.
    pub uuid: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WindowInfo {
    pub id: u32,
    pub title: String,
    pub app: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShareableContent {
    pub displays: Vec<DisplayInfo>,
    pub windows: Vec<WindowInfo>,
}

/// Lista pantallas y ventanas capturables. Bloquea como mucho ~3 s; llamar fuera del hilo de UI.
pub fn list_shareable() -> ShareableContent {
    let (tx, rx) = crossbeam_channel::bounded(1);
    platform::capture::fetch_shareable(true, move |content| {
        let mut out = ShareableContent::default();
        if let Some(content) = content {
            for display in content.displays() {
                out.displays.push(DisplayInfo {
                    id: display.id,
                    uuid: platform::cg::display_uuid(display.id),
                    width: display.width,
                    height: display.height,
                });
            }
            let own_pid = std::process::id() as i32;
            for window in content.windows() {
                let Some((app, pid)) = window.app else { continue };
                if window.layer != 0
                    || window.title.is_empty()
                    || window.width < 120.0
                    || window.height < 80.0
                    || pid == own_pid
                {
                    continue;
                }
                out.windows.push(WindowInfo {
                    id: window.id,
                    title: window.title,
                    app,
                    width: window.width as u32,
                    height: window.height as u32,
                });
            }
        }
        let _ = tx.try_send(out);
    });
    rx.recv_timeout(Duration::from_secs(3)).unwrap_or_default()
}

/// Nombre que macOS da a cada pantalla («Pantalla integrada», «DELL U2723QE»…) por
/// `CGDirectDisplayID`. AppKit sólo se consulta en el hilo principal; fuera de él, vacío.
pub fn display_names() -> HashMap<u32, String> {
    let Some(mtm) = MainThreadMarker::new() else { return HashMap::new() };
    objc2::rc::autoreleasepool(|_| {
        let key = NSString::from_str("NSScreenNumber");
        NSScreen::screens(mtm)
            .iter()
            .filter_map(|screen| {
                let number = screen.deviceDescription().objectForKey(&key)?.downcast::<NSNumber>().ok()?;
                Some((number.unsignedIntValue(), screen.localizedName().to_string()))
            })
            .collect()
    })
}

/// Pantalla principal (la de la barra de menús).
pub fn main_display_id() -> u32 {
    CGMainDisplayID()
}

fn to_info(device: platform::capture::Device) -> DeviceInfo {
    DeviceInfo { id: device.id, name: device.name }
}

pub fn list_cameras() -> Vec<DeviceInfo> {
    platform::capture::list_devices(true).into_iter().map(to_info).collect()
}

pub fn list_microphones() -> Vec<DeviceInfo> {
    platform::capture::list_devices(false).into_iter().map(to_info).collect()
}

/// Micrófono que usa el sistema por defecto (el de Ajustes del Sistema → Sonido).
pub fn default_microphone() -> Option<DeviceInfo> {
    platform::capture::default_device(false).map(to_info)
}

/// Nombre aproximado de un dispositivo que no está conectado, sacado de su uniqueID
/// (los USB de CoreAudio son «AppleUSBAudioEngine:Fabricante:Producto:Serie:Canales»).
pub fn name_from_unique_id(id: &str) -> Option<String> {
    let mut parts = id.split(':');
    if parts.next()? != "AppleUSBAudioEngine" {
        return None;
    }
    let product = parts.nth(1)?.trim();
    (!product.is_empty()).then(|| product.to_string())
}

// ---------- Captura de pantalla / ventana / audio del sistema ----------

/// Ajustes → General → «Ocultar las notificaciones». Es de todo el proceso
/// (sólo hay un motor) y las capturas en marcha lo siguen al momento.
static HIDE_NOTIFICATIONS: AtomicBool = AtomicBool::new(true);

/// Oculta (o deja de ocultar) los avisos de macOS en las capturas de pantalla y
/// del audio del sistema, también en las que ya están en marcha.
pub fn set_hide_notifications(on: bool) {
    HIDE_NOTIFICATIONS.store(on, Ordering::Relaxed);
}

/// Cada cuántas vueltas de la vigilancia (de 100 ms) se mira si el Centro de
/// notificaciones se ha reiniciado.
const NOTIFICATION_CENTER_CHECK: u32 = 20;

#[derive(Clone, Debug)]
pub enum ScreenTarget {
    Display { display: super::capture::DisplayRef, cursor: bool },
    Window(u32),
    /// Sólo audio del sistema (vídeo mínimo descartado).
    SystemAudio,
}

impl ScreenTarget {
    /// `None` si la pantalla no está conectada.
    fn stream_target(&self, content: &Shareable) -> Option<StreamTarget> {
        Some(match self {
            ScreenTarget::Display { display, cursor } => {
                let ids = content.displays().into_iter().map(|d| d.id);
                StreamTarget::Display { id: display.resolve(ids, platform::cg::display_uuid)?, cursor: *cursor }
            }
            ScreenTarget::Window(id) => StreamTarget::Window(*id),
            ScreenTarget::SystemAudio => StreamTarget::SystemAudio,
        })
    }
}

fn build_stream(
    content: &Shareable,
    target: &ScreenTarget,
    slot: Option<Arc<FrameSlot>>,
    audio: Option<Arc<AudioInput>>,
    canvas: (f64, f64),
    (interval, max_fps): (CMTime, u32),
    cancelled: Arc<AtomicBool>,
    health: Arc<ScreenHealth>,
    stall_at: Option<Instant>,
    hide_notifications: bool,
) -> Option<ScreenStream> {
    let audio_only = matches!(target, ScreenTarget::SystemAudio);
    let options = StreamOptions {
        canvas,
        interval,
        max_fps,
        // BGRA 4:4:4 evita un doble submuestreo 4:2:0 (pantalla → NV12 → compositor → NV12)
        // que difumina el texto y los bordes de color de las ventanas.
        pixel_format: if audio_only {
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        } else {
            kCVPixelFormatType_32BGRA
        },
        audio_rate: audio.is_some().then_some(SAMPLE_RATE),
        // Nunca otra pantalla en lugar de la elegida: podría enseñar en directo
        // lo que no se quiere enseñar. Si no está, se espera a que vuelva.
        exact_display: true,
        hide_notifications,
    };
    let slot = if audio_only { None } else { slot };
    let sink = Arc::new(Sink { slot, audio, seen: None, cancelled, stall_at, health: Some(health) });
    ScreenStream::build(content, &target.stream_target(content)?, options, sink)
}

/// Intervalo entre frames de una captura de vídeo: el del lienzo o, mientras
/// nadie usa los frames (ventana oculta y sin emisión ni grabación), 1 por
/// segundo. Así no se capturan 30-60 frames por segundo para nada, y al volver
/// a usarse hay una imagen reciente desde el primer momento.
fn frame_interval(fps: u32, active: bool) -> CMTime {
    let (value, timescale) = if active { (1, fps.max(1) as i32) } else { (1, 1) };
    CMTime { value, timescale, flags: CMTimeFlags::Valid, epoch: 0 }
}

/// Sin ninguna llamada de ScreenCaptureKit (ni siquiera sin imagen) durante
/// este tiempo, mientras se usan sus frames, la captura está colgada.
const SCREEN_SILENCE: Duration = Duration::from_secs(3);

/// Como mucho una reapertura por sonido roto cada minuto, por si no lo arregla.
const TORN_REOPEN_INTERVAL: Duration = Duration::from_secs(60);

/// La captura del sonido del ordenador se renueva a partir de esta edad, antes de
/// que pueda estropearse, si lleva `RENEW_SILENCE` sin sonar nada: no se nota.
const RENEW_AGE: Duration = Duration::from_secs(600);
const RENEW_SILENCE: Duration = Duration::from_secs(5);

pub struct ScreenCapture {
    running: Arc<Mutex<Option<ScreenStream>>>,
    cancelled: Arc<AtomicBool>,
}

impl ScreenCapture {
    /// `active`: si alguien usa los frames; sin él (sólo audio) no se regula.
    pub fn start(
        target: ScreenTarget,
        slot: Option<Arc<FrameSlot>>,
        audio: Option<Arc<AudioInput>>,
        video: &VideoSettings,
        active: Option<Arc<AtomicBool>>,
    ) -> Self {
        let running = Arc::new(Mutex::new(None));
        let cancelled = Arc::new(AtomicBool::new(false));
        let (running2, cancelled2) = (running.clone(), cancelled.clone());
        let (canvas_w, canvas_h, fps) = (video.width as f64, video.height as f64, video.fps.max(1));
        // Si el origen aún no existe (pantallas dormidas, ventana cerrada…) se reintenta
        // cada pocos segundos hasta que aparezca o se cancele la captura. Si el
        // sistema la detiene en marcha (monitor desconectado, reposo, `replayd`
        // reiniciado), se vuelve a abrir igual: si no, la imagen se quedaría
        // congelada y el audio del sistema mudo el resto del directo.
        let spawned = std::thread::Builder::new()
            .name("midulive-capture".into())
            .spawn(move || {
                let mut warned = false;
                let mut asked = false;
                let mut reopening = false;
                // Reaperturas seguidas sin que la captura aguante: cada vez se espera más.
                let mut failed_reopens = 0u32;
                while !cancelled2.load(Ordering::Relaxed) {
                    if !screen_permission() {
                        // Sin permiso no hay nada que capturar: se pide una vez y se espera.
                        if !asked {
                            asked = true;
                            request_screen_permission();
                            log::warn!("Falta el permiso de grabación de pantalla para {target:?}");
                        }
                        std::thread::sleep(Duration::from_millis(500));
                        continue;
                    }
                    let (tx, rx) = crossbeam_channel::bounded(1);
                    let (target2, slot2, audio2, cancelled3) = (target.clone(), slot.clone(), audio.clone(), cancelled2.clone());
                    let mut was_active = active.as_ref().is_none_or(|a| a.load(Ordering::Relaxed));
                    let interval = frame_interval(fps, was_active);
                    let health = Arc::new(ScreenHealth::default());
                    let health2 = health.clone();
                    static SCREEN_STALL: AtomicBool = AtomicBool::new(false);
                    let stall_at = active.is_some().then(|| take_fault("screen-stall", &SCREEN_STALL)).flatten()
                        .map(|after| Instant::now() + after);
                    // Una ventana sola no enseña los avisos: sólo se ocultan al capturar
                    // la pantalla entera o el audio del sistema. Los procesos se miran
                    // antes de pedir el contenido: si se reinicia entre medias, se nota.
                    let hide = !matches!(target, ScreenTarget::Window(_)) && HIDE_NOTIFICATIONS.load(Ordering::Relaxed);
                    let notification_pids = if hide { platform::capture::notification_center_pids() } else { Vec::new() };
                    platform::capture::fetch_shareable(!hide, move |content| {
                        let stream = content.and_then(|content| {
                            build_stream(content, &target2, slot2.clone(), audio2.clone(), (canvas_w, canvas_h), (interval, fps), cancelled3.clone(), health2.clone(), stall_at, hide)
                        });
                        let _ = tx.try_send(stream);
                    });
                    if let Ok(Some(stream)) = rx.recv_timeout(Duration::from_secs(5)) {
                        stream.start();
                        health.alive.store(super::sys::now_ns(), Ordering::Relaxed);
                        {
                            let mut guard = running2.lock();
                            if cancelled2.load(Ordering::Relaxed) {
                                stream.stop();
                                return;
                            }
                            *guard = Some(stream);
                        }
                        if reopening {
                            log::info!("Captura de {target:?} reabierta");
                        }
                        warned = false;
                        // Sigue a los consumidores (a los fps del lienzo mientras se usan
                        // los frames y a 1 fps mientras no) y vigila que siga en marcha.
                        let mut user_stopped = false;
                        // Hay que rehacer el filtro de los avisos: se reabre sin esperar.
                        let mut refilter = false;
                        let mut ticks = 0u32;
                        let started_at = Instant::now();
                        static SCREEN_STOP: AtomicBool = AtomicBool::new(false);
                        let simulated_stop = active.is_some().then(|| take_fault("screen-stop", &SCREEN_STOP)).flatten();
                        while !cancelled2.load(Ordering::Relaxed) {
                            std::thread::sleep(Duration::from_millis(100));
                            ticks = ticks.wrapping_add(1);
                            let simulated = simulated_stop.is_some_and(|after| started_at.elapsed() >= after);
                            if simulated && simulated_stop.is_some() {
                                log::warn!("Fallo simulado: el sistema detiene la captura de {target:?}");
                            }
                            let stop = running2.lock().as_ref().and_then(ScreenStream::stopped_by_system)
                                .or(simulated.then_some(-3805));
                            if let Some(code) = stop {
                                if code == platform::capture::USER_STOPPED {
                                    // Lo ha parado el usuario: se respeta (se puede recargar la fuente).
                                    if !user_stopped {
                                        user_stopped = true;
                                        log::warn!("Captura de {target:?} detenida por el usuario");
                                    }
                                    continue;
                                }
                                log::warn!("La captura de {target:?} se detuvo ({code}); se vuelve a abrir");
                                if let Some(stream) = running2.lock().take() {
                                    stream.stop();
                                }
                                break;
                            }
                            // Colgada sin avisar (p. ej. `replayd` atascado): la imagen se
                            // quedaría congelada en el directo. Sólo mientras se usan los
                            // frames; parada a propósito por el usuario, no cuenta.
                            let silent_ns = super::sys::now_ns().saturating_sub(health.alive.load(Ordering::Relaxed));
                            if was_active && !user_stopped && silent_ns > SCREEN_SILENCE.as_nanos() as u64 {
                                if failed_reopens == 0 || failed_reopens.is_power_of_two() {
                                    log::warn!(
                                        "La captura de {target:?} no entrega nada desde hace {:.1} s; se vuelve a abrir",
                                        silent_ns as f64 / 1e9,
                                    );
                                }
                                if let Some(stream) = running2.lock().take() {
                                    stream.stop();
                                }
                                break;
                            }
                            // Reabrirla la vuelve a acompasar con el dispositivo: un
                            // segundo sin ese sonido en vez de oírse mal el resto del directo.
                            if !user_stopped && health.torn.load(Ordering::Relaxed) && started_at.elapsed() > TORN_REOPEN_INTERVAL {
                                log::warn!("El sonido del ordenador llega con cortes; se vuelve a abrir {target:?}");
                                if let Some(stream) = running2.lock().take() {
                                    stream.stop();
                                }
                                break;
                            }
                            if !user_stopped && matches!(target, ScreenTarget::SystemAudio) && started_at.elapsed() > RENEW_AGE {
                                let quiet_ns = super::sys::now_ns().saturating_sub(health.heard.load(Ordering::Relaxed));
                                if quiet_ns > RENEW_SILENCE.as_nanos() as u64 {
                                    if let Some(stream) = running2.lock().take() {
                                        stream.stop();
                                    }
                                    break;
                                }
                            }
                            // Se ha cambiado la opción de ocultar los avisos o se ha reiniciado
                            // el Centro de notificaciones (el filtro va por proceso).
                            if !user_stopped && !matches!(target, ScreenTarget::Window(_)) {
                                let wanted = HIDE_NOTIFICATIONS.load(Ordering::Relaxed);
                                let restarted = wanted
                                    && ticks.is_multiple_of(NOTIFICATION_CENTER_CHECK)
                                    && platform::capture::notification_center_pids() != notification_pids;
                                if wanted != hide || restarted {
                                    log::info!("Se rehace el filtro de los avisos de {target:?} (ocultos: {wanted})");
                                    if let Some(stream) = running2.lock().take() {
                                        stream.stop();
                                    }
                                    refilter = true;
                                    break;
                                }
                            }
                            let Some(active) = &active else { continue };
                            let now_active = active.load(Ordering::Relaxed);
                            if now_active == was_active {
                                continue;
                            }
                            was_active = now_active;
                            // Al acelerar, la cuenta empieza con el intervalo nuevo.
                            health.alive.fetch_max(super::sys::now_ns(), Ordering::Relaxed);
                            if let Some(running) = running2.lock().as_ref() {
                                running.set_frame_interval(frame_interval(fps, now_active));
                            }
                        }
                        if cancelled2.load(Ordering::Relaxed) {
                            return;
                        }
                        reopening = true;
                        if refilter {
                            continue;
                        }
                        failed_reopens = if started_at.elapsed() > Duration::from_secs(30) { 0 } else { failed_reopens + 1 };
                        let wait = Duration::from_millis(500 << failed_reopens.min(5)).min(Duration::from_secs(10));
                        let until = Instant::now() + wait;
                        while Instant::now() < until && !cancelled2.load(Ordering::Relaxed) {
                            std::thread::sleep(Duration::from_millis(100));
                        }
                        continue;
                    }
                    if !warned {
                        warned = true;
                        log::warn!("Origen de captura no disponible todavía ({target:?}); se reintentará");
                    }
                    for _ in 0..30 {
                        if cancelled2.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            });
        if let Err(e) = spawned {
            log::error!("No se pudo iniciar el hilo de captura: {e}");
        }
        Self { running, cancelled }
    }
}

impl Drop for ScreenCapture {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Some(running) = self.running.lock().take() {
            running.stop();
        }
    }
}

// ---------- Cámara y micrófono ----------

pub struct AvCapture {
    running: Arc<Mutex<Option<Arc<CaptureSession>>>>,
    cancelled: Arc<AtomicBool>,
    /// Última muestra recibida (`sys::now_ns`).
    seen: Arc<AtomicU64>,
    /// Cuándo terminó el intento de abrirla, saliera bien o no (0: aún no).
    settled: Arc<AtomicU64>,
    /// Cámara parada a propósito porque nadie usa sus frames.
    paused: Arc<AtomicBool>,
    /// Serializa los arranques y paradas de la sesión (ver `CAMERA_IDLE_STOP`).
    switching: Arc<Mutex<()>>,
    /// uniqueID pedido; None = predeterminado del sistema.
    wanted: Option<String>,
    video: bool,
}

impl AvCapture {
    /// `active`: si alguien usa los frames (ver `CAMERA_IDLE_STOP`).
    /// `canvas`: alto y fps del lienzo (ver `platform::capture::CaptureSession::build`).
    pub fn camera(device_id: &str, slot: Arc<FrameSlot>, canvas: (u32, u32), active: Arc<AtomicBool>) -> Self {
        let device = Some(device_id.to_string()).filter(|s| !s.is_empty());
        Self::start(true, Some(canvas), device, Some(slot), None, Some(active))
    }

    pub fn microphone(device_id: Option<&str>, input: Arc<AudioInput>) -> Self {
        Self::start(false, None, device_id.map(str::to_string), None, Some(input), None)
    }

    fn start(
        video: bool,
        canvas: Option<(u32, u32)>,
        device_id: Option<String>,
        slot: Option<Arc<FrameSlot>>,
        audio: Option<Arc<AudioInput>>,
        active: Option<Arc<AtomicBool>>,
    ) -> Self {
        let running = Arc::new(Mutex::new(None));
        let cancelled = Arc::new(AtomicBool::new(false));
        let switching = Arc::new(Mutex::new(()));
        let seen = Arc::new(AtomicU64::new(0));
        let settled = Arc::new(AtomicU64::new(0));
        let paused = Arc::new(AtomicBool::new(false));
        let (running2, cancelled2, switching2) = (running.clone(), cancelled.clone(), switching.clone());
        let (seen2, settled2, paused2) = (seen.clone(), settled.clone(), paused.clone());
        let wanted = device_id.clone();
        with_av_permission(video, move |granted| {
            if !granted {
                log::warn!("Permiso de {} denegado", if video { "cámara" } else { "micrófono" });
                return;
            }
            let (running, cancelled, switching) = (running2.clone(), cancelled2.clone(), switching2.clone());
            let (seen, settled, paused) = (seen2.clone(), settled2.clone(), paused2.clone());
            let (device_id, slot, audio, active) = (device_id.clone(), slot.clone(), audio.clone(), active.clone());
            // startRunning bloquea: fuera del hilo que llama.
            platform::process::spawn_detached("midulive-av-capture", move || {
                if cancelled.load(Ordering::Relaxed) {
                    return;
                }
                // Este hilo vive lo que la captura: sin pool, lo que AVFoundation
                // autolibera al configurar, arrancar o parar no se liberaría hasta el final.
                static CAMERA_STALL: AtomicBool = AtomicBool::new(false);
                static MIC_STALL: AtomicBool = AtomicBool::new(false);
                let stall = if video { take_fault("camera-stall", &CAMERA_STALL) } else { take_fault("mic-stall", &MIC_STALL) };
                let stall_at = stall.map(|after| Instant::now() + after);
                let sink = Arc::new(Sink { slot, audio, seen: Some(seen.clone()), cancelled: cancelled.clone(), stall_at, health: None });
                let session = objc2::rc::autoreleasepool(|_| {
                    CaptureSession::build(
                        video,
                        canvas,
                        device_id.as_deref(),
                        kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                        SAMPLE_RATE,
                        sink,
                        debug_capture(),
                    )
                });
                let Some(session) = session.map(Arc::new) else {
                    log::warn!("No se pudo preparar la captura de {}", if video { "cámara" } else { "micrófono" });
                    settled.store(super::sys::now_ns(), Ordering::Relaxed);
                    return;
                };
                session.start();
                // Margen para la primera muestra desde aquí.
                seen.store(super::sys::now_ns(), Ordering::Relaxed);
                settled.store(super::sys::now_ns(), Ordering::Relaxed);
                log::info!(
                    "Captura de {} iniciada (running={})",
                    if video { "cámara" } else { "micrófono" },
                    session.is_running()
                );
                {
                    let mut guard = running.lock();
                    if cancelled.load(Ordering::Relaxed) {
                        session.stop();
                        return;
                    }
                    *guard = Some(session);
                }
                // Sigue a los consumidores: tras `CAMERA_IDLE_STOP` sin ellos se para
                // la sesión y, en cuanto vuelven, se reanuda.
                let Some(active) = active else { return };
                let (mut idle_since, mut stopped) = (None::<std::time::Instant>, false);
                while !cancelled.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(100));
                    let in_use = active.load(Ordering::Relaxed);
                    if in_use {
                        idle_since = None;
                    }
                    let since = *idle_since.get_or_insert_with(std::time::Instant::now);
                    let stop = !in_use && !stopped && since.elapsed() >= CAMERA_IDLE_STOP;
                    if !(stop || (in_use && stopped)) {
                        continue;
                    }
                    // Fuera del cerrojo de `running`: arrancar o parar bloquea un rato.
                    let Some(session) = running.lock().clone() else { break };
                    let _switching = switching.lock();
                    if cancelled.load(Ordering::Relaxed) {
                        break;
                    }
                    if stop {
                        paused.store(true, Ordering::Relaxed);
                        session.stop();
                    } else {
                        session.start();
                        seen.store(super::sys::now_ns(), Ordering::Relaxed);
                        paused.store(false, Ordering::Relaxed);
                    }
                    stopped = stop;
                    log::info!("Cámara {}", if stop { "detenida: nadie usa sus frames" } else { "reanudada" });
                }
            });
        });
        Self { running, cancelled, seen, settled, paused, switching, wanted, video }
    }

    /// Hay que reabrir la captura: no se pudo abrir y ya hay un dispositivo,
    /// el abierto se desconectó, se paró o dejó de entregar muestras, el pedido
    /// no estaba al arrancar (se usó el predeterminado) y ya está conectado, o
    /// cambió el predeterminado del sistema. Con `follow_default` a `false` (en
    /// directo) no se cambia al nuevo predeterminado mientras el abierto
    /// funcione: unos AirPods que se conectan no se quedan con el micro.
    pub fn needs_restart(&self, follow_default: bool) -> bool {
        let now = super::sys::now_ns();
        let guard = self.running.lock();
        let Some(running) = guard.as_ref() else {
            // Aún arrancando o sin permiso: nada que reabrir. Si falló, se reintenta
            // (cada pocos segundos) cuando haya algún dispositivo que abrir.
            let settled = self.settled.load(Ordering::Relaxed);
            let wanted = platform::capture::connected_device_id(self.video, self.wanted.as_deref()).is_some();
            // Sin la cámara elegida no se abre otra: sólo cuenta que vuelva la suya.
            let fallback = !(self.video && self.wanted.is_some())
                && platform::capture::connected_device_id(self.video, None).is_some();
            return settled != 0 && now.saturating_sub(settled) >= REOPEN_AFTER.as_nanos() as u64 && (wanted || fallback);
        };
        if !running.device_connected() {
            return true;
        }
        if !self.paused.load(Ordering::Relaxed) {
            let silent = now.saturating_sub(self.seen.load(Ordering::Relaxed));
            if !running.is_running() || silent >= STALLED_AFTER.as_nanos() as u64 {
                return true;
            }
        }
        let opened = running.device_id();
        let switch = platform::capture::connected_device_id(self.video, self.wanted.as_deref()).is_some_and(|id| id != opened);
        switch && (self.wanted.is_some() || follow_default)
    }

    pub fn is_camera(&self) -> bool {
        self.video
    }
}

/// Tras un intento fallido de abrir la cámara o el micro, cuándo se reintenta.
const REOPEN_AFTER: Duration = Duration::from_secs(3);
/// Sin muestras durante este tiempo, la captura se da por colgada y se reabre.
const STALLED_AFTER: Duration = Duration::from_secs(3);

impl Drop for AvCapture {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Some(running) = self.running.lock().take() {
            // stopRunning bloquea; se hace en segundo plano (tras una posible
            // reanudación en curso, para que no quede encendida).
            let switching = self.switching.clone();
            platform::process::spawn_detached("midulive-av-stop", move || {
                let _switching = switching.lock();
                running.stop();
            });
        }
    }
}

/// Tiempo seguido sin nadie que use los frames (ventana oculta y sin emisión
/// ni grabación) tras el que se detiene la cámara. Cambiar de app un momento no
/// la toca; con la app mucho rato en segundo plano deja de consumir (y se apaga
/// su piloto). Al volver a usarse se reanuda sola.
const CAMERA_IDLE_STOP: Duration = Duration::from_secs(30);

#[cfg(test)]
mod tests {
    use super::*;

    /// Voz sintética con `gap` muestras a cero cada `cycle`.
    fn torn_audio(cycle: usize, gap: usize, seconds: f32) -> Vec<f32> {
        (0..(SAMPLE_RATE as f32 * seconds) as usize)
            .map(|i| if i % cycle < gap { 0.0 } else { (i as f32 * 0.031).sin() * 0.04 + 0.001 })
            .collect()
    }

    #[test]
    fn periodic_gaps_in_the_computer_audio_are_detected() {
        // Lo medido en directo: ≈52 muestras de silencio cada 512 o cada 1024.
        for cycle in [512, 1024] {
            let mut gaps = PeriodicGaps::default();
            let found = torn_audio(cycle, 52, 1.0).chunks(960).any(|packet| gaps.push(packet));
            assert!(found, "ciclo de {cycle}");
        }
    }

    #[test]
    fn normal_audio_is_not_mistaken_for_periodic_gaps() {
        let clean = torn_audio(512, 0, 5.0);
        // Pausas largas y una onda de pulsos (185 Hz) que no sigue ningún búfer.
        let pauses = torn_audio(24_000, 9_600, 5.0);
        let pulses = torn_audio(259, 120, 5.0);
        let silence = vec![0.0; 48_000];
        for (name, audio) in [("limpio", clean), ("pausas", pauses), ("pulsos", pulses), ("silencio", silence)] {
            let mut gaps = PeriodicGaps::default();
            assert!(!audio.chunks(960).any(|packet| gaps.push(packet)), "{name}");
        }
    }

    #[test]
    fn simultaneous_capture_uses_one_deadline_despite_different_callback_latency() {
        let capture = Instant::now();
        for lag_ms in [2, 17, 38] {
            let lag = Duration::from_millis(lag_ms);
            let arrived = capture + lag;
            assert_eq!(capture_deadline(arrived, lag.as_secs_f64(), arrived), capture + CAPTURE_PLAYOUT);
        }
        let late = capture + Duration::from_millis(150);
        let first_sample = late - Duration::from_millis(21);
        assert_eq!(capture_deadline(late, 0.15, first_sample), first_sample);
    }

    #[test]
    fn names_disconnected_usb_devices() {
        let id = "AppleUSBAudioEngine:Focusrite:Vocaster One USB:V1AB12C3456D7E:1,2";
        assert_eq!(name_from_unique_id(id).as_deref(), Some("Vocaster One USB"));
        assert_eq!(name_from_unique_id("BuiltInMicrophoneDevice"), None);
        assert_eq!(name_from_unique_id("AppleUSBAudioEngine:Focusrite"), None);
    }

}
