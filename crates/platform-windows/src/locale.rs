//! User language preferences.

use windows::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};
use windows::core::PWSTR;

/// The user's preferred UI languages, most preferred first (e.g. `es-MX`).
pub fn preferred_languages() -> Vec<String> {
    let (mut count, mut len) = (0u32, 0u32);
    // SAFETY: a null buffer asks only for the required length.
    if unsafe { GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, None, &mut len) }.is_err() || len == 0 {
        return Vec::new();
    }
    let mut buf = vec![0u16; len as usize];
    // SAFETY: `buf` holds the `len` UTF-16 units the first call asked for.
    if unsafe { GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, Some(PWSTR(buf.as_mut_ptr())), &mut len) }
        .is_err()
    {
        return Vec::new();
    }
    // A double-NUL-terminated list of NUL-separated names.
    buf.split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn lists_at_least_one_language() {
        let langs = super::preferred_languages();
        assert!(!langs.is_empty(), "{langs:?}");
        assert!(langs.iter().all(|l| l.len() >= 2));
    }
}
