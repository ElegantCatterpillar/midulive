//! Información y ajustes del proceso: CPU, memoria, `sysctl`, entorno y
//! actividades de energía.

use objc2::rc::Retained;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};
use std::ffi::CString;

/// Ejecuta `work` en un hilo propio llamado `name` (con `autoreleasepool` y
/// captura de pánicos). Si el sistema no puede crear más hilos, delega en la
/// cola global de GCD para no perder el cierre de sesiones nativas ni bloquear
/// un callback en curso.
pub fn spawn_detached(name: &str, work: impl FnOnce() + Send + 'static) {
    use dispatch2::{DispatchQoS, DispatchQueue, GlobalQueueIdentifier};
    use std::sync::{Arc, Mutex};
    let clean: String = name.chars().filter(|&c| c != '\0').collect();
    let slot = Arc::new(Mutex::new(Some(work)));
    let inner = slot.clone();
    let spawned = std::thread::Builder::new().name(clean).spawn(move || {
        let work = inner.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(work) = work {
            crate::from_system(work);
        }
    });
    if let Err(e) = spawned {
        log::error!("No se pudo crear el hilo {name}: {e}; se ejecuta en la cola global");
        let work = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(work) = work {
            DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(DispatchQoS::Utility))
                .exec_async(move || crate::from_system(work));
        }
    }
}

/// Segundos de CPU (usuario + sistema) que lleva consumidos el proceso.
pub fn cpu_time_secs() -> f64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `usage` es una estructura rusage que getrusage rellena.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
        return 0.0;
    }
    // SAFETY: estructura de enteros: inicializada a cero y rellenada por el sistema.
    let usage = unsafe { usage.assume_init() };
    let secs = |tv: libc::timeval| tv.tv_sec as f64 + tv.tv_usec as f64 / 1e6;
    secs(usage.ru_utime) + secs(usage.ru_stime)
}

/// Clase de calidad de servicio (QoS) de un hilo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadQos {
    /// Plazos de cada frame o bloque de audio: núcleos de rendimiento y
    /// temporizadores sin holgura (un `sleep` despierta a su hora).
    UserInteractive,
    /// Trabajo que alguien espera (decodificar vídeo, enviar a la red).
    UserInitiated,
    /// Trabajo de fondo sin plazo estricto.
    Utility,
}

/// Fija la QoS del hilo actual. Devuelve `false` si el sistema la rechaza.
pub fn set_thread_qos(qos: ThreadQos) -> bool {
    let class = match qos {
        ThreadQos::UserInteractive => libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE,
        ThreadQos::UserInitiated => libc::qos_class_t::QOS_CLASS_USER_INITIATED,
        ThreadQos::Utility => libc::qos_class_t::QOS_CLASS_UTILITY,
    };
    // SAFETY: sólo cambia la QoS del hilo que llama; no recibe punteros.
    unsafe { libc::pthread_set_qos_class_self_np(class, 0) == 0 }
}

/// Memoria física del proceso («Memoria» del Monitor de Actividad), en bytes.
pub fn phys_footprint() -> Option<u64> {
    let mut info = std::mem::MaybeUninit::<libc::rusage_info_v2>::zeroed();
    // SAFETY: `info` tiene el tamaño de rusage_info_v2, el formato pedido.
    let rc = unsafe {
        libc::proc_pid_rusage(libc::getpid(), libc::RUSAGE_INFO_V2, info.as_mut_ptr().cast::<libc::rusage_info_t>())
    };
    // SAFETY: estructura de enteros: inicializada a cero y rellenada por el sistema.
    (rc == 0).then(|| unsafe { info.assume_init() }.ri_phys_footprint)
}

fn sysctl_raw(name: &str, buf: Option<&mut [u8]>) -> Option<usize> {
    let name = CString::new(name).ok()?;
    let (ptr, mut size) = match buf {
        Some(buf) => (buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()),
        None => (std::ptr::null_mut(), 0),
    };
    // SAFETY: nombre terminado en nulo; `ptr` es nulo (consulta de tamaño) o
    // apunta a `size` bytes escribibles.
    let rc = unsafe { libc::sysctlbyname(name.as_ptr(), ptr, &mut size, std::ptr::null_mut(), 0) };
    (rc == 0).then_some(size)
}

/// Valor de texto de `sysctl` (`machdep.cpu.brand_string`…).
pub fn sysctl_string(name: &str) -> Option<String> {
    let size = sysctl_raw(name, None)?;
    let mut buf = vec![0u8; size];
    let size = sysctl_raw(name, Some(&mut buf))?;
    buf.truncate(buf.iter().position(|&b| b == 0).unwrap_or(size.min(buf.len())));
    String::from_utf8(buf).ok()
}

/// Valor numérico de `sysctl` (de 4 u 8 bytes).
pub fn sysctl_u64(name: &str) -> Option<u64> {
    let mut value = [0u8; 8];
    match sysctl_raw(name, Some(&mut value))? {
        8 => Some(u64::from_ne_bytes(value)),
        4 => Some(u32::from_ne_bytes(value[..4].try_into().ok()?) as u64),
        _ => None,
    }
}

/// Si sigue en marcha el proceso `pid` (también si es de otro usuario).
pub fn is_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else { return false };
    if pid <= 0 {
        return false;
    }
    // SAFETY: la señal 0 no se envía: kill sólo comprueba si el proceso existe
    // y si se le podría mandar una. `pid` es positivo, así que no apunta a un grupo.
    let found = unsafe { libc::kill(pid, 0) } == 0;
    found || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Actividad de `NSProcessInfo`: dura lo que el valor.
pub struct Activity(Retained<ProtocolObject<dyn NSObjectProtocol>>);

impl Activity {
    pub fn begin(options: NSActivityOptions, reason: &NSString) -> Self {
        objc2::rc::autoreleasepool(|_| Self(NSProcessInfo::processInfo().beginActivityWithOptions_reason(options, reason)))
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        // SAFETY: es el token que devolvió beginActivityWithOptions:reason:, y se termina una vez.
        objc2::rc::autoreleasepool(|_| unsafe { NSProcessInfo::processInfo().endActivity(&self.0) });
    }
}
