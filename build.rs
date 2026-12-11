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

    // En Windows, el icono y el nombre del programa van como recursos dentro del .exe.
    // Solo con el toolchain MSVC: el .res de rc.exe no lo enlaza el de GNU.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            windows_resources(&root);
        } else {
            println!("cargo:warning=the icon and version resources need the MSVC toolchain: the .exe has no icon");
        }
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

/// Compila con `rc.exe` (Windows SDK) el icono, que GPUI carga como recurso 1 para la
/// ventana, y la versión que muestran el Explorador y el Administrador de tareas.
/// Sin SDK, el .exe sale sin ellos y con un aviso.
fn windows_resources(root: &std::path::Path) {
    let icon = root.join("resources/AppIcon.ico");
    println!("cargo:rerun-if-changed={}", icon.display());
    println!("cargo:rerun-if-env-changed=RC");
    let Some(rc) = find_rc() else {
        println!("cargo:warning=rc.exe not found (install the Windows SDK or set RC): the .exe has no icon");
        return;
    };
    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let mut numbers: Vec<&str> = version.split(['.', '-', '+']).take(3).collect();
    numbers.resize(3, "0");
    let numeric = format!("{},0", numbers.join(","));
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let script = out.join("midulive.rc");
    let res = out.join("midulive.res");
    std::fs::write(
        &script,
        format!(
            r#"1 ICON "{icon}"
1 VERSIONINFO
FILEVERSION {numeric}
PRODUCTVERSION {numeric}
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "FileDescription", "Midulive"
      VALUE "ProductName", "Midulive"
      VALUE "FileVersion", "{version}"
      VALUE "ProductVersion", "{version}"
      VALUE "OriginalFilename", "midulive.exe"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#,
            icon = icon.display().to_string().replace('\\', "\\\\"),
        ),
    )
    .unwrap();
    let status = std::process::Command::new(&rc)
        .args(["/nologo", "/fo"])
        .arg(&res)
        .arg(&script)
        .status()
        .unwrap_or_else(|e| panic!("could not run {}: {e}", rc.display()));
    assert!(status.success(), "rc.exe could not compile {}", script.display());
    println!("cargo:rustc-link-arg-bins={}", res.display());
}

/// `rc.exe`: la variable RC, el PATH o el Windows SDK más reciente.
fn find_rc() -> Option<std::path::PathBuf> {
    if let Some(rc) = std::env::var_os("RC") {
        return Some(rc.into());
    }
    let on_path = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .map(|dir| dir.join("rc.exe"))
        .find(|rc| rc.is_file());
    if on_path.is_some() {
        return on_path;
    }
    let kits = std::path::PathBuf::from(std::env::var_os("ProgramFiles(x86)")?).join("Windows Kits/10/bin");
    let mut versions: Vec<_> = std::fs::read_dir(kits).ok()?.flatten().map(|e| e.path()).collect();
    versions.sort();
    versions.into_iter().rev().map(|v| v.join("x64/rc.exe")).find(|rc| rc.is_file())
}
