//! Extra mouse buttons captured system wide.
//!
//! Not implemented on Windows yet: the hook accepts its configuration and never
//! reports a press. A low-level mouse hook (`WH_MOUSE_LL`) will replace it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// First button that can be assigned (the wheel). The earlier ones are the primary buttons.
pub const FIRST_EXTRA_BUTTON: i64 = 2;

/// Capture of the extra mouse buttons.
pub struct MouseButtonHook {
    buttons: Arc<AtomicU64>,
    learning: Arc<AtomicBool>,
}

impl MouseButtonHook {
    pub fn start(_on_press: impl Fn(i64) + Send + 'static) -> Self {
        Self { buttons: Arc::default(), learning: Arc::default() }
    }

    pub fn set_buttons(&self, buttons: impl IntoIterator<Item = i64>) {
        let mask = buttons
            .into_iter()
            .filter(|b| (FIRST_EXTRA_BUTTON..64).contains(b))
            .fold(0u64, |mask, b| mask | 1 << b);
        self.buttons.store(mask, Ordering::Relaxed);
    }

    pub fn set_learning(&self, on: bool) {
        self.learning.store(on, Ordering::Relaxed);
    }
}

/// Windows needs no accessibility permission for a mouse hook.
pub fn has_permission() -> bool {
    true
}

/// Settings page shown next to the permission notice. The notice never shows on
/// Windows because `has_permission` is always true.
pub const PERMISSION_SETTINGS_URL: &str = "ms-settings:mousetouchpad";

/// Nothing to request: Windows has no permission for a mouse hook.
pub fn request_permission() {}
