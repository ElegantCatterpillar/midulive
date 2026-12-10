//! Botones extra del ratón capturados en todo el sistema, también con la app en
//! segundo plano (en directo se está en el editor o en el navegador).
//!
//! Un event tap activo se queda con las pulsaciones de los botones asignados:
//! si sólo escuchara, el navegador también iría atrás o adelante. Crearlo exige
//! el permiso de Accesibilidad; sin él se pide una vez y se reintenta hasta que
//! se conceda, sin reiniciar la app.
//!
//! Los botones principales nunca pasan por aquí: macOS manda el izquierdo y el
//! derecho como eventos propios y sólo los demás (`buttonNumber` 2 en adelante:
//! la rueda, los laterales…) como `OtherMouse*`.

use std::cell::OnceCell;
use std::ffi::c_void;
use std::ptr::{NonNull, null_mut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use objc2_core_foundation::{CFMachPort, CFRetained, CFRunLoop, kCFRunLoopCommonModes};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventMask, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventTapProxy,
    CGEventType, CGPreflightPostEventAccess, CGRequestPostEventAccess,
};

/// Primer botón que se puede asignar (la rueda). Los anteriores son los principales.
pub const FIRST_EXTRA_BUTTON: i64 = 2;

/// Captura de los botones extra del ratón. El hilo del tap vive lo que la app:
/// sin botones asignados (ni aprendiendo) deja pasar todas las pulsaciones.
pub struct MouseButtonHook {
    /// Bit `n`: el botón `n` se captura.
    buttons: Arc<AtomicU64>,
    /// Se captura el siguiente botón extra que se pulse, sea cual sea.
    learning: Arc<AtomicBool>,
}

impl MouseButtonHook {
    /// `on_press` recibe el `buttonNumber` de macOS de cada pulsación capturada,
    /// en el hilo del tap: debe volver enseguida o macOS desactiva el tap.
    pub fn start(on_press: impl Fn(i64) + Send + 'static) -> Self {
        let buttons = Arc::new(AtomicU64::new(0));
        let learning = Arc::new(AtomicBool::new(false));
        let on_press: Box<dyn Fn(i64) + Send> = Box::new(on_press);
        let (b, l) = (buttons.clone(), learning.clone());
        let spawned = std::thread::Builder::new()
            .name("midulive-mouse".into())
            .spawn(move || run(State { buttons: b, learning: l, on_press, port: OnceCell::new() }));
        if let Err(e) = spawned {
            log::warn!("No se pudo crear el hilo del ratón: {e}");
        }
        Self { buttons, learning }
    }

    /// Botones que se capturan. Los principales y los que no caben en la
    /// máscara se ignoran.
    pub fn set_buttons(&self, buttons: impl IntoIterator<Item = i64>) {
        let mask = buttons
            .into_iter()
            .filter(|b| (FIRST_EXTRA_BUTTON..64).contains(b))
            .fold(0u64, |mask, b| mask | 1 << b);
        self.buttons.store(mask, Ordering::Relaxed);
    }

    /// Mientras aprende, cualquier botón extra se captura y se notifica.
    pub fn set_learning(&self, on: bool) {
        self.learning.store(on, Ordering::Relaxed);
    }
}

struct State {
    buttons: Arc<AtomicU64>,
    learning: Arc<AtomicBool>,
    on_press: Box<dyn Fn(i64) + Send>,
    /// El tap, para reactivarlo si macOS lo desactiva. Sólo se toca en su hilo.
    port: OnceCell<CFRetained<CFMachPort>>,
}

impl State {
    fn captures(&self, button: i64) -> bool {
        (FIRST_EXTRA_BUTTON..64).contains(&button)
            && (self.learning.load(Ordering::Relaxed) || self.buttons.load(Ordering::Relaxed) & 1 << button != 0)
    }
}

fn run(state: State) {
    // Vive lo que el proceso: el callback lo recibe como puntero.
    let state: &'static State = Box::leak(Box::new(state));
    let mask: CGEventMask = [CGEventType::OtherMouseDown, CGEventType::OtherMouseUp, CGEventType::OtherMouseDragged]
        .iter()
        .fold(0, |mask, ty| mask | 1 << ty.0);
    let mut asked = false;
    let port = loop {
        // SAFETY: `tap_callback` cumple el contrato de `CGEventTapCallBack` y
        // `state` es `'static`.
        let port = unsafe {
            CGEvent::tap_create(
                CGEventTapLocation::SessionEventTap,
                CGEventTapPlacement::HeadInsertEventTap,
                CGEventTapOptions::Default,
                mask,
                Some(tap_callback),
                state as *const State as *mut c_void,
            )
        };
        if let Some(port) = port {
            break port;
        }
        if !asked && !CGPreflightPostEventAccess() {
            log::info!("Botones del ratón: falta el permiso de Accesibilidad, se pide");
            CGRequestPostEventAccess();
        }
        asked = true;
        std::thread::sleep(Duration::from_secs(2));
    };
    log::info!("Botones del ratón: capturando");
    let Some(source) = CFMachPort::new_run_loop_source(None, Some(&port), 0) else {
        log::warn!("Botones del ratón: no se pudo crear la fuente del run loop");
        return;
    };
    let Some(run_loop) = CFRunLoop::current() else {
        return;
    };
    // SAFETY: constante de CoreFoundation, siempre inicializada.
    run_loop.add_source(Some(&source), unsafe { kCFRunLoopCommonModes });
    CGEvent::tap_enable(&port, true);
    let _ = state.port.set(port);
    CFRunLoop::run();
}

/// SAFETY: macOS la llama en el hilo de `run` con el `user_info` que se le dio
/// (un `&'static State`) y un evento válido mientras dure la llamada.
unsafe extern "C-unwind" fn tap_callback(
    _proxy: CGEventTapProxy,
    ty: CGEventType,
    event: NonNull<CGEvent>,
    user_info: *mut c_void,
) -> *mut CGEvent {
    let pass = event.as_ptr();
    crate::from_system_or(pass, || {
        // SAFETY: ver el comentario de la función.
        let state = unsafe { &*(user_info as *const State) };
        if ty == CGEventType::TapDisabledByTimeout || ty == CGEventType::TapDisabledByUserInput {
            if let Some(port) = state.port.get() {
                CGEvent::tap_enable(port, true);
            }
            return pass;
        }
        // SAFETY: ver el comentario de la función.
        let button = CGEvent::integer_value_field(Some(unsafe { event.as_ref() }), CGEventField::MouseEventButtonNumber);
        if !state.captures(button) {
            return pass;
        }
        if ty == CGEventType::OtherMouseDown {
            (state.on_press)(button);
        }
        // Ni la pulsación ni su arrastre o su soltar llegan a otras apps.
        null_mut()
    })
}

/// Midulive tiene el permiso de Accesibilidad que necesita el event tap.
pub fn has_permission() -> bool {
    CGPreflightPostEventAccess()
}

/// Panel de Accesibilidad de Ajustes del Sistema.
pub const PERMISSION_SETTINGS_URL: &str = "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";

/// Pide el permiso de Accesibilidad. macOS sólo muestra su aviso la primera
/// vez, pero así Midulive sale en la lista del panel aunque se quitara de ella.
pub fn request_permission() {
    CGRequestPostEventAccess();
}
