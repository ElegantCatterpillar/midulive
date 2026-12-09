//! Idioma de la interfaz: español o inglés.
//!
//! Cada texto visible lleva sus dos versiones junto al código que lo usa:
//! `tr("Escenas", "Scenes")` para textos fijos y
//! `trf!("{n} espectadores", "{n} viewers")` para textos con formato. Así no
//! puede faltar una traducción y el compilador comprueba los dos formatos.
//!
//! El idioma es global: al cambiarlo en Ajustes se repintan las ventanas y
//! todos los textos salen ya en el nuevo. Los registros (log) no se traducen.

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};

/// Idioma elegido en Ajustes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Language {
    /// El del sistema: español si es el primero de los preferidos entre español
    /// e inglés; si no hay ninguno de los dos, inglés.
    #[default]
    System,
    Spanish,
    English,
}

impl Language {
    pub const ALL: [Language; 3] = [Language::System, Language::Spanish, Language::English];

    /// Nombre para el selector de Ajustes (cada idioma, en su propio idioma).
    pub fn label(self) -> &'static str {
        match self {
            Language::System => tr("Idioma del sistema", "System language"),
            Language::Spanish => "Español",
            Language::English => "English",
        }
    }
}

/// `true` mientras la interfaz va en inglés. Empieza en español, el idioma de
/// los tests: sólo la app, al arrancar o desde Ajustes, lo cambia.
static ENGLISH: AtomicBool = AtomicBool::new(false);

/// Aplica el idioma elegido (resolviendo el del sistema).
pub fn apply(language: Language) {
    let english = match language {
        Language::Spanish => false,
        Language::English => true,
        Language::System => system_prefers_english(),
    };
    ENGLISH.store(english, Ordering::Relaxed);
}

pub fn is_english() -> bool {
    ENGLISH.load(Ordering::Relaxed)
}

/// El texto en el idioma actual.
pub fn tr(es: &'static str, en: &'static str) -> &'static str {
    pick(is_english(), es, en)
}

fn pick<T>(english: bool, es: T, en: T) -> T {
    if english { en } else { es }
}

/// `format!` en el idioma actual: `trf!("{n} fuentes", "{n} sources")`. Admite
/// los mismos argumentos que `format!` (se pasan a las dos versiones).
#[macro_export]
macro_rules! trf {
    ($es:literal, $en:literal $(, $($args:tt)+)?) => {
        if $crate::i18n::is_english() {
            format!($en $(, $($args)+)?)
        } else {
            format!($es $(, $($args)+)?)
        }
    };
}

/// Primer idioma preferido del sistema entre español e inglés. Si no hay
/// ninguno de los dos, inglés.
#[cfg(windows)]
fn system_prefers_english() -> bool {
    let codes = platform::locale::preferred_languages();
    prefers_english(codes.iter().map(String::as_str))
}

#[cfg(target_os = "macos")]
fn system_prefers_english() -> bool {
    objc2::rc::autoreleasepool(|_| {
        let languages = objc2_foundation::NSLocale::preferredLanguages();
        let codes: Vec<String> = languages.iter().map(|l| l.to_string()).collect();
        prefers_english(codes.iter().map(String::as_str))
    })
}

fn prefers_english<'a>(codes: impl IntoIterator<Item = &'a str>) -> bool {
    for code in codes {
        let base = code.split(['-', '_']).next().unwrap_or_default().to_ascii_lowercase();
        match base.as_str() {
            "es" => return false,
            "en" => return true,
            _ => {}
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_preferred_of_spanish_or_english_wins() {
        assert!(!prefers_english(["es-ES", "en-US"]));
        assert!(prefers_english(["en-GB", "es-ES"]));
        assert!(!prefers_english(["ca-ES", "es-419"]), "el catalán no cuenta; luego, español");
        assert!(prefers_english(["fr-FR", "de-DE"]), "sin español ni inglés, inglés");
        assert!(prefers_english(std::iter::empty()));
    }

    #[test]
    fn picks_the_version_of_each_language() {
        assert_eq!(pick(false, "Escenas", "Scenes"), "Escenas");
        assert_eq!(pick(true, "Escenas", "Scenes"), "Scenes");
    }

    #[test]
    fn tests_run_in_spanish() {
        assert_eq!(tr("Escenas", "Scenes"), "Escenas");
        let n = 3;
        assert_eq!(trf!("{n} fuentes", "{n} sources"), "3 fuentes");
        assert_eq!(trf!("{} de {}", "{} of {}", 1, n), "1 de 3");
    }
}
