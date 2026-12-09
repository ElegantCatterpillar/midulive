/// Ajustes que se incrustan al compilar (los leen `option_env!`). No van en el
/// código: cada build usa los suyos, del entorno o de `.env.local` (ignorado por git).
const BUILD_SETTINGS: [&str; 3] =
    ["MIDULIVE_TWITCH_CLIENT_ID", "MIDULIVE_YOUTUBE_CLIENT_ID", "MIDULIVE_YOUTUBE_CLIENT_SECRET"];

fn main() {
    let root = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());

    // Incrusta Info.plist en el binario para que macOS muestre los diálogos de
    // permisos (cámara, micrófono) también al ejecutar con `cargo run`, sin bundle.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        let plist = root.join("resources/Info.plist");
        println!("cargo:rerun-if-changed={}", plist.display());
        println!("cargo:rustc-link-arg-bins=-Wl,-sectcreate,__TEXT,__info_plist,{}", plist.display());
    }

    // Lo que ya viene en el entorno manda sobre `.env.local`. Si el archivo no
    // existe no se vigila (Cargo recompilaría siempre): tras crearlo, `touch build.rs`.
    for key in BUILD_SETTINGS {
        println!("cargo:rerun-if-env-changed={key}");
    }
    let env_file = root.join(".env.local");
    let Ok(text) = std::fs::read_to_string(&env_file) else { return };
    println!("cargo:rerun-if-changed={}", env_file.display());
    for line in text.lines().map(str::trim).filter(|l| !l.starts_with('#')) {
        let Some((key, value)) = line.split_once('=') else { continue };
        let (key, value) = (key.trim(), value.trim().trim_matches('"'));
        if BUILD_SETTINGS.contains(&key) && !value.is_empty() && std::env::var_os(key).is_none() {
            println!("cargo:rustc-env={key}={value}");
        }
    }
}
