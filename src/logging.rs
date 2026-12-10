//! Registro de la app: stderr y `~/Library/Logs/Midulive/midulive.log`
//! (en Windows, `%LOCALAPPDATA%\\Midulive\\Logs\\midulive.log`).
//!
//! Abierta desde el Finder, la app no tiene terminal: sin el archivo, una
//! reconexión, un fallo del codificador o un pánico (que en release cierra la
//! app) no dejarían rastro para saber qué pasó en un directo.
//!
//! Quien registra nunca espera al disco: la línea va a una cola acotada que
//! vacía un hilo propio (si se llena, se descarta). El pánico se escribe en el
//! momento, porque el proceso termina justo después.

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

/// Al arrancar, un registro mayor que esto pasa a `midulive.old.log`.
const ROTATE_BYTES: u64 = 8 * 1024 * 1024;
const QUEUE_LINES: usize = 4096;

struct Logger {
    tx: Option<Sender<String>>,
    dropped: AtomicU64,
}

static LOGGER: OnceLock<Logger> = OnceLock::new();
static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();
/// Copia del extremo lector: el aviso de pánico escribe antes lo pendiente.
static PENDING: OnceLock<Receiver<String>> = OnceLock::new();

impl log::Log for Logger {
    fn enabled(&self, meta: &log::Metadata) -> bool {
        // Lo informativo, sólo de la app y de su capa sobre macOS (`platform`).
        meta.level() <= log::Level::Warn || ["midulive", "platform"].iter().any(|t| meta.target().starts_with(t))
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        // `eprintln!` hace un pánico si stderr es una tubería ya cerrada (p. ej.
        // lanzada desde una terminal con `| tee` que se cierra antes).
        let _ = writeln!(std::io::stderr(), "[{}] {}", record.level(), record.args());
        let Some(tx) = &self.tx else { return };
        let line = format!("{} [{}] {}\n", timestamp(), record.level(), record.args());
        if let Err(TrySendError::Full(_)) = tx.try_send(line) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn flush(&self) {}
}

fn timestamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f").to_string()
}

/// Carpeta del registro (`MIDULIVE_LOG_DIR` la cambia).
fn log_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("MIDULIVE_LOG_DIR") {
        return Some(PathBuf::from(dir));
    }
    #[cfg(windows)]
    return Some(dirs::data_local_dir()?.join("Midulive/Logs"));
    #[cfg(not(windows))]
    Some(dirs::home_dir()?.join("Library/Logs/Midulive"))
}

/// Ruta del registro, si se pudo abrir.
pub fn path() -> Option<&'static Path> {
    LOG_PATH.get().map(PathBuf::as_path)
}

fn open(dir: &Path) -> std::io::Result<(PathBuf, File)> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join("midulive.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > ROTATE_BYTES) {
        let _ = std::fs::rename(&path, dir.join("midulive.old.log"));
    }
    let file = OpenOptions::new().create(true).append(true).open(&path)?;
    Ok((path, file))
}

fn writer(rx: Receiver<String>, mut file: File) {
    let mut buf = Vec::with_capacity(16 * 1024);
    let mut written = file.metadata().map_or(0, |m| m.len());
    while let Ok(first) = rx.recv() {
        buf.clear();
        buf.extend_from_slice(first.as_bytes());
        for line in rx.try_iter().take(256) {
            buf.extend_from_slice(line.as_bytes());
        }
        if let Some(logger) = LOGGER.get() {
            let dropped = logger.dropped.swap(0, Ordering::Relaxed);
            if dropped > 0 {
                buf.extend_from_slice(format!("{} [WARN] {dropped} líneas del registro descartadas\n", timestamp()).as_bytes());
            }
        }
        // Un disco lleno no debe afectar a nada más: se sigue sin registro.
        if file.write_all(&buf).is_ok() {
            written = written.saturating_add(buf.len() as u64);
            if written > ROTATE_BYTES
                && let Some(dir) = path().and_then(Path::parent)
                && let Ok((_, rotated)) = open(dir)
            {
                file = rotated;
                written = 0;
            }
        }
    }
}

/// Instala el registro y el aviso de pánicos. Se llama una vez, al arrancar.
pub fn init() {
    let opened = log_dir().map(|dir| open(&dir));
    let tx = match opened {
        Some(Ok((path, file))) => {
            let _ = LOG_PATH.set(path);
            let (tx, rx) = bounded(QUEUE_LINES);
            let _ = PENDING.set(rx.clone());
            let spawned = std::thread::Builder::new()
                .name("midulive-log".into())
                .spawn(move || {
                    platform::process::set_thread_qos(platform::process::ThreadQos::Utility);
                    writer(rx, file)
                });
            spawned.is_ok().then_some(tx)
        }
        Some(Err(e)) => {
            eprintln!("[WARN] No se pudo abrir el registro: {e}");
            None
        }
        None => None,
    };
    let logger = LOGGER.get_or_init(|| Logger { tx, dropped: AtomicU64::new(0) });
    if log::set_logger(logger).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
    install_panic_hook();
}

/// Escribe lo que quede en la cola. Para antes de `process::exit`, que no
/// espera al hilo del registro.
pub fn flush() {
    if let Some(path) = path()
        && let Some(pending) = PENDING.get()
        && let Ok(mut file) = OpenOptions::new().append(true).open(path)
    {
        for line in pending.try_iter().take(QUEUE_LINES) {
            let _ = file.write_all(line.as_bytes());
        }
    }
}

/// Deja escrito dónde y por qué ocurrió un pánico antes de capturar la traza
/// (así queda constancia incluso si falta memoria al capturarla).
fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(path) = path()
            && let Ok(mut file) = OpenOptions::new().append(true).open(path)
        {
            let thread = std::thread::current();
            let name = thread.name().unwrap_or("sin nombre");
            if let Some(pending) = PENDING.get() {
                for line in pending.try_iter().take(QUEUE_LINES) {
                    let _ = file.write_all(line.as_bytes());
                }
            }
            let _ = writeln!(file, "{} [PANIC] hilo «{name}»: {info}", timestamp());
            let _ = file.flush();
            let backtrace = std::backtrace::Backtrace::force_capture();
            let _ = writeln!(file, "{backtrace}");
            let _ = file.sync_data();
        }
        previous(info);
    }));
}
