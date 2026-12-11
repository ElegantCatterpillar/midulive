//! Actualizaciones de la app: busca la última versión publicada en GitHub, la
//! descarga, comprueba que es nuestra y la pone en el sitio de la que está
//! abierta.
//!
//! La seguridad no depende de GitHub ni de la red: antes de instalar nada se
//! exige que la app descargada esté firmada con el Developer ID del equipo que
//! publica Midulive y notarizada por Apple (lo mismo que comprueba Gatekeeper al
//! abrir una app descargada). El SHA-256 de la release sólo detecta descargas
//! corruptas. Como la versión nueva va firmada con la misma identidad, macOS
//! conserva los permisos de pantalla, cámara, micro y Accesibilidad.
//!
//! En Windows se exige lo mismo que en `scripts/install.ps1`: que cada `.exe` y
//! `.dll` de la versión nueva lleve una firma Authenticode válida del publicador
//! fijado en [`WINDOWS_PUBLISHER`]. Mientras no lo haya, la app de Windows no se
//! actualiza sola.

use crate::i18n::tr;
use crate::twitch::http;
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Repositorio de GitHub del que salen las versiones.
pub const REPO: &str = "midudev/midulive";
#[cfg(not(windows))]
const BUNDLE_ID: &str = "dev.midu.midulive";
/// Equipo del certificado «Developer ID Application» que firma las versiones.
#[cfg(not(windows))]
const TEAM_ID: &str = "P4DNBM9D8V";
#[cfg(not(windows))]
const APP_NAME: &str = "Midulive.app";
/// La carpeta donde `scripts/install.ps1` deja la app.
#[cfg(windows)]
const APP_NAME: &str = "Midulive";
/// El programa dentro de la carpeta de la app de Windows.
#[cfg(windows)]
const EXE_NAME: &str = "midulive.exe";
/// `scripts/install.ps1` lo deja junto al programa: marca la app instalada.
#[cfg(windows)]
const UNINSTALLER: &str = "uninstall.ps1";
/// Sujeto del certificado que firma las versiones de Windows, tal como lo da
/// `(Get-AuthenticodeSignature midulive.exe).SignerCertificate.Subject`: el mismo
/// valor que `$publisher` en `scripts/install.ps1`. Vacío mientras no se firmen:
/// entonces la app de Windows no busca versiones nuevas.
#[cfg_attr(not(windows), allow(dead_code))]
const WINDOWS_PUBLISHER: &str = "";
/// La app comprimida ocupa unos 10 MB: el límite sólo evita llenar la memoria.
const MAX_DOWNLOAD: usize = 256 * 1024 * 1024;

/// Versión `X.Y.Z`, con un sufijo opcional (`-beta.1`) que va antes de la final.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    numbers: [u64; 3],
    pre: Option<String>,
}

impl Version {
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim().trim_start_matches('v');
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) => (core, Some(pre.to_string())),
            None => (text, None),
        };
        let mut parts = core.split('.').map(|n| n.parse::<u64>().ok());
        let numbers = [parts.next()??, parts.next()??, parts.next()??];
        parts.next().is_none().then_some(Self { numbers, pre })
    }

    pub fn current() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION")).expect("versión de Cargo.toml")
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Con los mismos números, la versión final va después de sus betas.
        self.numbers.cmp(&other.numbers).then_with(|| match (&self.pre, &other.pre) {
            (None, None) => std::cmp::Ordering::Equal,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(_), None) => std::cmp::Ordering::Less,
            (Some(a), Some(b)) => a.cmp(b),
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [major, minor, patch] = self.numbers;
        write!(f, "{major}.{minor}.{patch}")?;
        if let Some(pre) = &self.pre {
            write!(f, "-{pre}")?;
        }
        Ok(())
    }
}

/// Una versión publicada.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    /// Notas de la release, en Markdown.
    pub notes: String,
    /// Página de la release en GitHub.
    pub page: String,
    zip_url: String,
    sha256_url: String,
}

impl Release {
    /// Una versión de ejemplo para las pruebas de la interfaz.
    #[cfg(test)]
    pub fn sample(version: &str, notes: &str) -> Self {
        Self {
            version: Version::parse(version).expect("versión"),
            notes: notes.into(),
            page: format!("https://github.com/{REPO}/releases/tag/v{version}"),
            zip_url: String::new(),
            sha256_url: String::new(),
        }
    }
}

#[derive(serde::Deserialize)]
struct GitHubRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(serde::Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
}

/// La última versión publicada, si es más nueva que `current`.
pub fn check(current: &Version) -> Result<Option<Release>> {
    if !updates_itself() {
        return Ok(None);
    }
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let resp = http::request("GET", &url, &[("X-GitHub-Api-Version", "2022-11-28")], http::Body::None)
        .context(tr("No se pudo consultar la última versión", "Could not look up the latest version"))?;
    if !resp.ok() {
        bail!("{}", trf!("GitHub respondió {}: {}", "GitHub answered {}: {}", resp.status, resp.error_message()));
    }
    newer_release(resp.json()?, current)
}

/// Si esta app sabe instalar versiones nuevas: la de macOS siempre; la de
/// Windows sólo con un publicador con el que comprobar las firmas.
#[allow(clippy::const_is_empty)]
pub fn updates_itself() -> bool {
    cfg!(target_os = "macos") || (cfg!(windows) && !WINDOWS_PUBLISHER.is_empty())
}

/// El zip de la release para este sistema.
fn zip_name(version: &Version) -> String {
    if cfg!(windows) {
        format!("Midulive-{version}-windows-x64.zip")
    } else {
        format!("Midulive-{version}-macos-arm64.zip")
    }
}

fn newer_release(release: GitHubRelease, current: &Version) -> Result<Option<Release>> {
    let version = Version::parse(&release.tag_name)
        .ok_or_else(|| anyhow!(trf!("Versión no válida: {}", "Invalid version: {}", release.tag_name)))?;
    if release.draft || release.prerelease || version <= *current {
        return Ok(None);
    }
    let zip_name = zip_name(&version);
    let asset = |name: &str| release.assets.iter().find(|a| a.name == name).map(|a| a.browser_download_url.clone());
    let missing = || anyhow!(trf!("La versión {version} no trae {zip_name}", "Version {version} has no {zip_name}"));
    Ok(Some(Release {
        zip_url: asset(&zip_name).ok_or_else(missing)?,
        sha256_url: asset(&format!("{zip_name}.sha256")).ok_or_else(missing)?,
        notes: release.body.unwrap_or_default().trim().to_string(),
        page: release.html_url,
        version,
    }))
}

/// Lo que trae una versión, según las notas de su release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Changes {
    pub version: Version,
    /// Página de la release en GitHub.
    pub page: String,
    /// Día de publicación (`AAAA-MM-DD`).
    pub date: Option<String>,
    /// Apartados de las notas (`New`, `Fixes`…) con sus puntos.
    pub sections: Vec<(String, Vec<String>)>,
}

/// Las versiones publicadas después de `from` y hasta `to` (incluida), de la
/// más nueva a la más antigua.
pub fn changes_between(from: &Version, to: &Version) -> Result<Vec<Changes>> {
    let url = format!("https://api.github.com/repos/{REPO}/releases?per_page=100");
    let resp = http::request("GET", &url, &[("X-GitHub-Api-Version", "2022-11-28")], http::Body::None)
        .context(tr("No se pudieron leer las novedades", "Could not read what's new"))?;
    if !resp.ok() {
        bail!("{}", trf!("GitHub respondió {}: {}", "GitHub answered {}: {}", resp.status, resp.error_message()));
    }
    Ok(select_changes(resp.json()?, from, to))
}

fn select_changes(releases: Vec<GitHubRelease>, from: &Version, to: &Version) -> Vec<Changes> {
    let mut changes: Vec<Changes> = releases
        .into_iter()
        .filter(|release| !release.draft && !release.prerelease)
        .filter_map(|release| {
            let version = Version::parse(&release.tag_name)?;
            (version > *from && version <= *to).then(|| Changes {
                sections: note_sections(release.body.as_deref().unwrap_or_default()),
                date: release.published_at.and_then(|date| date.get(..10).map(str::to_string)),
                page: release.html_url,
                version,
            })
        })
        .collect();
    changes.sort_by(|a, b| b.version.cmp(&a.version));
    changes
}

/// Los puntos de las notas de una release, por apartado (`## New`, `## Fixes`…).
/// El de instalación no cuenta: no es una novedad.
pub fn note_sections(notes: &str) -> Vec<(String, Vec<String>)> {
    let mut sections: Vec<(String, Vec<String>)> = Vec::new();
    let mut title = String::new();
    for line in notes.lines().map(str::trim) {
        if let Some(heading) = line.strip_prefix("## ") {
            title = heading.trim().to_string();
            continue;
        }
        let Some(item) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) else { continue };
        if title.eq_ignore_ascii_case("install") || item.trim().is_empty() {
            continue;
        }
        match sections.last_mut() {
            Some((last, items)) if *last == title => items.push(item.trim().to_string()),
            _ => sections.push((title.clone(), vec![item.trim().to_string()])),
        }
    }
    sections
}

/// La app que está abierta (`…/Midulive.app`), o `None` si no se ejecuta desde un
/// bundle (`cargo run`).
pub fn running_app() -> Option<PathBuf> {
    installed_app(&std::env::current_exe().ok()?)
}

#[cfg(not(windows))]
fn installed_app(exe: &Path) -> Option<PathBuf> {
    let app = exe.parent()?.parent()?.parent()?;
    (app.extension()? == "app").then(|| app.to_path_buf())
}

/// En Windows, la carpeta de `midulive.exe` si la instaló `scripts/install.ps1`,
/// que deja su desinstalador al lado.
#[cfg(windows)]
fn installed_app(exe: &Path) -> Option<PathBuf> {
    let app = exe.parent()?;
    app.join(UNINSTALLER).is_file().then(|| app.to_path_buf())
}

/// Por qué no se puede instalar encima de `app`; `None` si se puede. En esos
/// casos sólo queda descargarla a mano desde la página de la release.
pub fn install_blocker(app: Option<&Path>) -> Option<&'static str> {
    let Some(app) = app else {
        return Some(tr("Midulive no se está ejecutando desde su app.", "Midulive isn't running from its app."));
    };
    // macOS abre las apps que no se han movido de la carpeta de la descarga
    // desde una copia temporal de sólo lectura.
    if app.components().any(|c| c.as_os_str() == "AppTranslocation") {
        return Some(tr(
            "Mueve Midulive a la carpeta Aplicaciones para poder actualizarla desde la app.",
            "Move Midulive to the Applications folder to update it from the app.",
        ));
    }
    let parent = app.parent().unwrap_or(Path::new("/"));
    if !::platform::fs::is_writable(parent) || !::platform::fs::is_writable(app) {
        return Some(tr(
            "Tu usuario no tiene permiso para cambiar la app en su carpeta.",
            "Your user isn't allowed to change the app in its folder.",
        ));
    }
    None
}

/// Carpeta donde se prepara la versión nueva: tiene que estar en el mismo
/// volumen que la app para poder intercambiarlas de una vez.
fn staging_dir(app: &Path) -> PathBuf {
    let parent = app.parent().unwrap_or(Path::new("/"));
    #[cfg(unix)]
    let device = |path: &Path| {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).map(|m| m.dev()).ok()
    };
    // Sin forma de comparar volúmenes, se prepara junto a la app.
    #[cfg(not(unix))]
    let device = |_: &Path| None::<u64>;
    if let Some(cache) = dirs::cache_dir().map(|dir| dir.join("Midulive/Update")) {
        let _ = std::fs::create_dir_all(&cache);
        if device(&cache).is_some() && device(&cache) == device(parent) {
            return cache;
        }
    }
    parent.join(".Midulive-update")
}

/// Descarga `release`, comprueba que es íntegra, nuestra y notarizada, y la deja
/// lista junto a `app` para [`install`]. `progress(recibido, total)` informa de
/// la descarga.
pub fn prepare(release: &Release, app: &Path, progress: &mut dyn FnMut(usize, Option<usize>)) -> Result<PathBuf> {
    let zip = http::download_with_progress(&release.zip_url, MAX_DOWNLOAD, progress)?;
    let expected = http::download(&release.sha256_url)?;
    let expected = String::from_utf8_lossy(&expected);
    let expected = expected.split_whitespace().next().unwrap_or_default();
    ensure!(
        expected.eq_ignore_ascii_case(&sha256_hex(&zip)),
        "{}",
        tr("La descarga no coincide con su SHA-256", "The download doesn't match its SHA-256")
    );

    let stage = staging_dir(app);
    clean(&stage);
    std::fs::create_dir_all(&stage)?;
    let zip_path = stage.join("Midulive.zip");
    std::fs::write(&zip_path, &zip)?;
    let new_app = unzip(&zip_path, &stage)?;
    verify(&new_app, &release.version)?;
    Ok(new_app)
}

/// Descomprime la app de `zip_path` dentro de `stage` y dice dónde quedó.
#[cfg(not(windows))]
fn unzip(zip_path: &Path, stage: &Path) -> Result<PathBuf> {
    let unzipped = stage.join("app");
    run(Command::new("/usr/bin/ditto").args(["-x", "-k"]).arg(zip_path).arg(&unzipped))
        .context(tr("No se pudo descomprimir la versión nueva", "Could not unzip the new version"))?;
    let _ = std::fs::remove_file(zip_path);
    let entries: Vec<_> = std::fs::read_dir(&unzipped)?.filter_map(|e| e.ok()).map(|e| e.file_name()).collect();
    ensure!(
        entries == [APP_NAME],
        "{}",
        tr("El zip no contiene sólo Midulive.app", "The zip doesn't contain only Midulive.app")
    );
    Ok(unzipped.join(APP_NAME))
}

/// En Windows el zip trae los archivos de la app sueltos.
#[cfg(windows)]
fn unzip(zip_path: &Path, stage: &Path) -> Result<PathBuf> {
    let new_app = stage.join(APP_NAME);
    std::fs::create_dir_all(&new_app)?;
    // El tar de Windows (bsdtar) lee zip y no escribe fuera de la carpeta de destino.
    run(Command::new(system32("tar.exe")).arg("-xf").arg(zip_path).arg("-C").arg(&new_app))
        .context(tr("No se pudo descomprimir la versión nueva", "Could not unzip the new version"))?;
    let _ = std::fs::remove_file(zip_path);
    ensure!(
        new_app.join(EXE_NAME).is_file(),
        "{}",
        tr("El zip no contiene midulive.exe", "The zip doesn't contain midulive.exe")
    );
    Ok(new_app)
}

#[cfg(windows)]
fn system32(program: &str) -> PathBuf {
    let root = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    root.join("System32").join(program)
}

/// Comprueba que `app` es Midulive `version`, firmada por nuestro equipo y
/// notarizada por Apple.
#[cfg(not(windows))]
fn verify(app: &Path, version: &Version) -> Result<()> {
    let plist = app.join("Contents/Info.plist");
    let found = output(Command::new("/usr/bin/plutil").args(["-extract", "CFBundleShortVersionString", "raw", "-o", "-"]).arg(plist))?;
    ensure!(
        Version::parse(&found).as_ref() == Some(version),
        "{}",
        trf!("La app descargada es la versión {}, no la {version}", "The downloaded app is version {}, not {version}", found.trim())
    );
    let requirement = format!(
        "=anchor apple generic and identifier \"{BUNDLE_ID}\" \
         and certificate 1[field.1.2.840.113635.100.6.2.6] exists \
         and certificate leaf[field.1.2.840.113635.100.6.1.13] exists \
         and certificate leaf[subject.OU] = \"{TEAM_ID}\""
    );
    run(Command::new("/usr/bin/codesign").args(["--verify", "--deep", "--strict", "-R", &requirement]).arg(app))
        .context(tr("La app descargada no está firmada por Midulive", "The downloaded app isn't signed by Midulive"))?;
    run(Command::new("/usr/sbin/spctl").args(["--assess", "--type", "execute"]).arg(app))
        .context(tr("Apple no ha notarizado la app descargada", "Apple hasn't notarized the downloaded app"))?;
    Ok(())
}

/// Comprueba que `app` es Midulive `version` y que cada programa que trae va
/// firmado, con firma válida, por [`WINDOWS_PUBLISHER`].
#[cfg(windows)]
fn verify(app: &Path, version: &Version) -> Result<()> {
    check_signatures(&signature_report(app)?, WINDOWS_PUBLISHER, version)
}

/// Lo que dice Windows de `app`, comprobado igual que en `scripts/install.ps1`:
/// una línea `version<TAB>X.Y.Z` con la de `midulive.exe` y una
/// `file<TAB>nombre<TAB>estado<TAB>sujeto` por cada `.exe` y `.dll`.
#[cfg(windows)]
fn signature_report(app: &Path) -> Result<String> {
    // midulive.exe va aparte para que la lista nunca quede vacía.
    const SCRIPT: &str = r#"
        $ErrorActionPreference = 'Stop'
        [Console]::OutputEncoding = [Text.Encoding]::UTF8
        $dir = $env:MIDULIVE_VERIFY_DIR
        $exe = Get-Item -LiteralPath (Join-Path $dir 'midulive.exe')
        "version`t$($exe.VersionInfo.ProductVersion)"
        $others = @(Get-ChildItem -LiteralPath $dir -Recurse -File -Force | Where-Object { $_.Extension -in '.exe', '.dll' })
        foreach ($program in @($exe) + $others) {
            $signature = Get-AuthenticodeSignature -LiteralPath $program.FullName
            "file`t$($program.Name)`t$($signature.Status)`t$($signature.SignerCertificate.Subject)"
        }
    "#;
    output(
        Command::new(system32(r"WindowsPowerShell\v1.0\powershell.exe"))
            .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", SCRIPT])
            .env("MIDULIVE_VERIFY_DIR", app)
            // Abierta desde PowerShell 7, la app hereda sus rutas de módulos y
            // Windows PowerShell no puede cargar el que trae Get-AuthenticodeSignature.
            .env_remove("PSModulePath"),
    )
    .context(tr("No se pudo comprobar la firma de la versión nueva", "Could not check the new version's signature"))
}

/// Acepta el informe de [`signature_report`] sólo si es de `version` y todos los
/// programas llevan una firma válida de `publisher`.
#[cfg_attr(not(windows), allow(dead_code))]
fn check_signatures(report: &str, publisher: &str, version: &Version) -> Result<()> {
    ensure!(
        !publisher.is_empty(),
        "{}",
        tr("No hay publicador con el que comprobar la firma", "There's no publisher to check the signature against")
    );
    let mut found = None;
    let mut programs = 0;
    for line in report.lines().map(|line| line.trim_end_matches('\r')).filter(|line| !line.is_empty()) {
        match line.split('\t').collect::<Vec<_>>().as_slice() {
            ["version", text] => found = Some(text.trim().to_string()),
            ["file", name, status, subject] => {
                ensure!(
                    *status == "Valid" && *subject == publisher,
                    "{}",
                    trf!("{} no está firmado por {} ({})", "{} isn't signed by {} ({})", name, publisher, status)
                );
                programs += 1;
            }
            _ => bail!(
                "{}",
                trf!(
                    "Respuesta inesperada al comprobar la firma: {}",
                    "Unexpected answer checking the signature: {}",
                    line
                )
            ),
        }
    }
    ensure!(programs > 0, "{}", tr("La versión nueva no trae programas", "The new version has no programs"));
    let found = found.unwrap_or_default();
    ensure!(
        Version::parse(&found).as_ref() == Some(version),
        "{}",
        trf!(
            "La app descargada es la versión {}, no la {version}",
            "The downloaded app is version {}, not {version}",
            found
        )
    );
    Ok(())
}

/// Argumento con el que la app se lanza a sí misma para terminar de instalar.
pub const FINISH_FLAG: &str = "--finish-update";
/// Tiempo máximo que se espera a que se cierre la app para instalar.
const WAIT_FOR_EXIT: Duration = Duration::from_secs(120);

/// Deja programada la instalación de `new_app` (de [`prepare`]): en cuanto se
/// cierre este proceso, otro ([`finish`]) la pone en el sitio de `app` y la abre.
///
/// No se cambia la app mientras está abierta: macOS compara su firma con lo que
/// hay en disco y, si ya no coinciden, le quita los permisos (pantalla, cámara,
/// micro) sin preguntar.
///
/// En Windows la termina una copia del `midulive.exe` nuevo, ya comprobado, que
/// queda fuera de las dos carpetas: la de un programa abierto no se puede mover.
pub fn install_when_closed(new_app: &Path, app: &Path) -> Result<()> {
    #[cfg(not(windows))]
    let exe = std::env::current_exe()?;
    #[cfg(windows)]
    let exe = {
        let finisher = new_app.with_file_name("midulive-update.exe");
        std::fs::copy(new_app.join(EXE_NAME), &finisher)?;
        finisher
    };
    let mut command = Command::new(&exe);
    command
        .arg(FINISH_FLAG)
        .arg(std::process::id().to_string())
        .arg(new_app)
        .arg(app)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Su propio grupo: no le llega lo que se mande al de la app.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    // Sin consola, y fuera de la carpeta de la app (el acceso directo la abre
    // desde ahí), que si no, no se podría mover.
    #[cfg(windows)]
    {
        std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0000_0008 /* DETACHED_PROCESS */);
        command.current_dir(exe.parent().unwrap_or(new_app));
    }
    command
        .spawn()
        .context(tr("No se pudo programar la instalación", "Could not schedule the installation"))?;
    Ok(())
}

/// `midulive --finish-update <pid> <app nueva> <app>`: espera a que se cierre la
/// app `pid`, intercambia las dos de una vez y abre la nueva. Si algo falla,
/// abre la de antes y lo deja anotado para que lo cuente al abrirse.
pub fn finish(args: &[String]) -> i32 {
    let at = args.iter().position(|a| a == FINISH_FLAG).unwrap_or(0);
    let (Some(pid), Some(new_app), Some(app)) =
        (args.get(at + 1).and_then(|p| p.parse::<u32>().ok()), args.get(at + 2), args.get(at + 3))
    else {
        log::error!("{FINISH_FLAG}: argumentos no válidos: {args:?}");
        return 2;
    };
    let (new_app, app) = (Path::new(new_app), Path::new(app));
    // Sólo se trabaja dentro de la carpeta de actualizaciones de esa app.
    let stage = staging_dir(app);
    if !new_app.starts_with(&stage) || new_app.file_name() != Some(APP_NAME.as_ref()) {
        log::error!("{FINISH_FLAG}: {} no está en {}", new_app.display(), stage.display());
        return 2;
    }
    let deadline = std::time::Instant::now() + WAIT_FOR_EXIT;
    while ::platform::process::is_alive(pid) {
        if std::time::Instant::now() > deadline {
            log::warn!("Midulive no se ha cerrado: la actualización se descarta");
            clean(&stage);
            return 1;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    match swap_when_free(new_app, app) {
        Ok(()) => {
            log::info!("Versión nueva instalada en {}", app.display());
            // Que Finder y el Dock vean la versión nueva aunque la carpeta conserve su fecha.
            #[cfg(not(windows))]
            let _ = Command::new("/usr/bin/touch").arg(app).status();
            #[cfg(windows)]
            keep_install_record(new_app, app);
        }
        Err(error) => {
            log::error!("No se pudo reemplazar {}: {error}", app.display());
            if let Some(marker) = failure_marker() {
                let _ = std::fs::write(marker, trf!("No se pudo reemplazar la app: {error}", "Could not replace the app: {error}"));
            }
        }
    }
    // Tras el intercambio, en la carpeta de la actualización queda la versión anterior.
    clean(&stage);
    reopen(app)
}

/// Intercambia las dos apps. En Windows, el antivirus o el indexador pueden
/// tener abierto un archivo de la carpeta justo después de cerrarse la app.
fn swap_when_free(new_app: &Path, app: &Path) -> std::io::Result<()> {
    let tries = if cfg!(windows) { 20 } else { 1 };
    let mut result = ::platform::fs::swap(new_app, app);
    for _ in 1..tries {
        if result.is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
        result = ::platform::fs::swap(new_app, app);
    }
    result
}

/// Lo que `scripts/install.ps1` dejó junto a la app y no viene en el zip: el
/// desinstalador, que tras el intercambio quedó con la versión anterior, y la
/// versión que enseña Configuración > Aplicaciones.
#[cfg(windows)]
fn keep_install_record(previous: &Path, app: &Path) {
    if let Err(error) = std::fs::copy(previous.join(UNINSTALLER), app.join(UNINSTALLER)) {
        log::warn!("No se pudo conservar el desinstalador: {error}");
    }
    let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\Midulive";
    if run(Command::new(system32("reg.exe")).args(["query", key])).is_ok() {
        // Este proceso es el programa nuevo.
        let version = Version::current().to_string();
        let _ = run(Command::new(system32("reg.exe")).args(["add", key, "/v", "DisplayVersion", "/d", &version, "/f"]));
    }
}

/// Abre la app instalada; hereda las variables de entorno de este proceso, así
/// que conserva el perfil y la carpeta de registro.
#[cfg(windows)]
fn reopen(app: &Path) -> i32 {
    match Command::new(app.join(EXE_NAME)).current_dir(app).spawn() {
        Ok(_) => 0,
        Err(error) => {
            log::error!("No se pudo abrir {}: {error}", app.display());
            1
        }
    }
}

/// Abre la app con el mismo perfil y la misma carpeta de registro.
#[cfg(not(windows))]
fn reopen(app: &Path) -> i32 {
    let mut open = Command::new("/usr/bin/open");
    for key in ["MIDULIVE_CONFIG_DIR", "MIDULIVE_LOG_DIR"] {
        if let Some(value) = std::env::var_os(key) {
            let mut pair = std::ffi::OsString::from(format!("{key}="));
            pair.push(value);
            open.arg("--env").arg(pair);
        }
    }
    match open.arg(app).status() {
        Ok(status) if status.success() => 0,
        other => {
            log::error!("No se pudo abrir {}: {other:?}", app.display());
            1
        }
    }
}

fn failure_marker() -> Option<PathBuf> {
    Some(dirs::cache_dir()?.join("Midulive/update-failed.txt"))
}

/// Por qué falló la última instalación, si falló (sólo se cuenta una vez).
pub fn take_failure() -> Option<String> {
    let marker = failure_marker()?;
    let text = std::fs::read_to_string(&marker).ok()?;
    let _ = std::fs::remove_file(&marker);
    Some(text)
}

/// Borra lo que quedara de una actualización a medias. La carpeta sólo se usa
/// mientras se prepara una versión nueva.
pub fn clean_leftovers(app: &Path) {
    clean(&staging_dir(app));
}

fn clean(stage: &Path) {
    if stage.exists() {
        let _ = std::fs::remove_dir_all(stage);
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// Ejecuta una herramienta del sistema; si falla, el error lleva lo que dijo.
fn output(command: &mut Command) -> Result<String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let out = command.stdin(Stdio::null()).output().with_context(|| program.clone())?;
    if !out.status.success() {
        bail!("{program}: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn run(command: &mut Command) -> Result<()> {
    output(command).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    #[test]
    fn compares_versions() {
        assert!(v("0.3.0") > v("0.2.9"));
        assert!(v("v0.10.0") > v("0.9.1"));
        assert!(v("1.0.0") > v("1.0.0-beta.2"));
        assert!(v("1.0.0-beta.2") > v("1.0.0-beta.1"));
        assert_eq!(v("v1.2.3"), v("1.2.3"));
        assert_eq!(v("1.2.3-rc.1").to_string(), "1.2.3-rc.1");
        for bad in ["", "1.2", "1.2.3.4", "a.b.c", "first-live-stream"] {
            assert!(Version::parse(bad).is_none(), "{bad}");
        }
        assert_eq!(Version::current().to_string(), env!("CARGO_PKG_VERSION"));
    }

    fn github(tag: &str, assets: &[&str]) -> GitHubRelease {
        GitHubRelease {
            tag_name: tag.into(),
            html_url: format!("https://github.com/{REPO}/releases/tag/{tag}"),
            body: Some("## New\n\n- something\n".into()),
            draft: false,
            prerelease: false,
            published_at: Some(format!("2026-12-1{}T20:00:00Z", tag.len() % 10)),
            assets: assets
                .iter()
                .map(|name| GitHubAsset { name: name.to_string(), browser_download_url: format!("https://example.com/{name}") })
                .collect(),
        }
    }

    #[test]
    fn picks_newer_releases_with_their_zip() {
        let name = zip_name(&v("0.4.0"));
        let sum = format!("{name}.sha256");
        let zip = [name.as_str(), sum.as_str()];
        let release = newer_release(github("v0.4.0", &zip), &v("0.3.0")).unwrap().unwrap();
        assert_eq!(release.version, v("0.4.0"));
        assert_eq!(release.zip_url, format!("https://example.com/{name}"));
        assert_eq!(release.sha256_url, format!("https://example.com/{sum}"));
        let other = ["Midulive-0.4.0-linux-x64.zip", "Midulive-0.4.0-linux-x64.zip.sha256"];
        assert!(newer_release(github("v0.4.0", &other), &v("0.3.0")).is_err(), "sin el zip de este sistema");
        assert_eq!(release.notes, "## New\n\n- something");
        assert!(newer_release(github("v0.4.0", &zip), &v("0.4.0")).unwrap().is_none(), "la misma");
        assert!(newer_release(github("v0.4.0", &zip), &v("0.5.0")).unwrap().is_none(), "una anterior");
        assert!(newer_release(github("v0.4.0", &zip[..1]), &v("0.3.0")).is_err(), "sin su SHA-256");
        let mut pre = github("v0.4.0", &zip);
        pre.prerelease = true;
        assert!(newer_release(pre, &v("0.3.0")).unwrap().is_none(), "las betas no se ofrecen");
    }

    #[test]
    fn parses_the_github_answer() {
        let json = r#"{"tag_name":"v0.3.0","html_url":"https://github.com/midudev/midulive/releases/tag/v0.3.0",
            "draft":false,"prerelease":false,"body":null,"assets":[
            {"name":"ZIP","browser_download_url":"https://x/z"},
            {"name":"ZIP.sha256","browser_download_url":"https://x/s"}]}"#;
        let json = json.replace("ZIP", &zip_name(&v("0.3.0")));
        let release: GitHubRelease = serde_json::from_str(&json).unwrap();
        assert_eq!(newer_release(release, &v("0.2.0")).unwrap().unwrap().notes, "");
    }

    #[test]
    fn reads_release_notes_by_section() {
        let notes = "## New\n\n- stream to Facebook\n- redesign Settings\n\n## Fixes\n\n* fix the chat\n\n\
                     ## Install\n\n- not a change\n```sh\nbrew install\n```";
        assert_eq!(
            note_sections(notes),
            [
                ("New".to_string(), vec!["stream to Facebook".to_string(), "redesign Settings".to_string()]),
                ("Fixes".to_string(), vec!["fix the chat".to_string()]),
            ]
        );
        assert!(note_sections("Sin lista").is_empty());
    }

    #[test]
    fn collects_the_versions_in_between() {
        let releases = ["v0.1.0", "v0.4.0", "v0.2.0", "v0.3.0", "v0.5.0", "first-live-stream"].map(|tag| github(tag, &[]));
        let versions = |from: &str, to: &str| {
            select_changes(releases.iter().map(|r| github(&r.tag_name, &[])).collect(), &v(from), &v(to))
                .into_iter()
                .map(|c| c.version.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(versions("0.1.0", "0.4.0"), ["0.4.0", "0.3.0", "0.2.0"], "de la más nueva a la más antigua");
        assert_eq!(versions("0.3.0", "0.4.0"), ["0.4.0"]);
        assert!(versions("0.4.0", "0.4.0").is_empty());
        let changes = select_changes(vec![github("v0.4.0", &[])], &v("0.3.0"), &v("0.4.0"));
        assert_eq!(changes[0].date.as_deref(), Some("2026-12-16"));
        assert_eq!(changes[0].sections, [("New".to_string(), vec!["something".to_string()])]);
    }

    #[test]
    fn knows_where_it_cannot_install() {
        assert!(install_blocker(None).is_some());
        let translocated = Path::new("/private/var/folders/x/AppTranslocation/ABC/d/Midulive.app");
        assert!(install_blocker(Some(translocated)).is_some());
        assert!(install_blocker(Some(Path::new("/System/Applications/Midulive.app"))).is_some());
        let dir = std::env::temp_dir().join(format!("midulive-blocker-{}", std::process::id()));
        let app = dir.join(APP_NAME);
        std::fs::create_dir_all(&app).unwrap();
        assert_eq!(install_blocker(Some(&app)), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hashes() {
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn accepts_only_programs_signed_by_the_publisher() {
        let publisher = "CN=Midulive, O=Midulive, C=ES";
        let report = |lines: &[&str]| lines.join("\r\n") + "\r\n";
        let good = report(&[
            "version\t0.5.0",
            &format!("file\tmidulive.exe\tValid\t{publisher}"),
            &format!("file\tmidulive.exe\tValid\t{publisher}"),
        ]);
        assert!(check_signatures(&good, publisher, &v("0.5.0")).is_ok());
        assert!(check_signatures(&good, "", &v("0.5.0")).is_err(), "sin publicador no se acepta nada");
        assert!(check_signatures(&good, "CN=Otro", &v("0.5.0")).is_err(), "de otro publicador");
        assert!(check_signatures(&good, publisher, &v("0.6.0")).is_err(), "otra versión");
        let unsigned = report(&["version\t0.5.0", "file\tmidulive.exe\tNotSigned\t"]);
        assert!(check_signatures(&unsigned, publisher, &v("0.5.0")).is_err(), "sin firmar");
        let tampered = report(&["version\t0.5.0", &format!("file\tmidulive.exe\tHashMismatch\t{publisher}")]);
        assert!(check_signatures(&tampered, publisher, &v("0.5.0")).is_err(), "alterado tras firmarlo");
        let extra_dll = report(&[
            "version\t0.5.0",
            &format!("file\tmidulive.exe\tValid\t{publisher}"),
            "file\tevil.dll\tNotSigned\t",
        ]);
        assert!(check_signatures(&extra_dll, publisher, &v("0.5.0")).is_err(), "una DLL sin firmar al lado");
        assert!(check_signatures("version\t0.5.0\r\n", publisher, &v("0.5.0")).is_err(), "sin programas");
        let no_version = report(&[&format!("file\tmidulive.exe\tValid\t{publisher}")]);
        assert!(check_signatures(&no_version, publisher, &v("0.5.0")).is_err(), "sin versión");
        let garbage = good.clone() + "file\tmidulive.exe\tValid\n";
        assert!(check_signatures(&garbage, publisher, &v("0.5.0")).is_err(), "líneas que no se entienden");
    }

    #[cfg(windows)]
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("midulive-update-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(windows)]
    #[test]
    fn only_updates_the_app_that_install_ps1_installed() {
        let app = scratch("installed");
        let exe = app.join(EXE_NAME);
        std::fs::write(&exe, "").unwrap();
        assert_eq!(installed_app(&exe), None, "cargo run o una copia suelta");
        std::fs::write(app.join(UNINSTALLER), "").unwrap();
        assert_eq!(installed_app(&exe), Some(app.clone()));
        assert_eq!(updates_itself(), !WINDOWS_PUBLISHER.is_empty(), "sin publicador fijado no busca versiones");
        std::fs::remove_dir_all(&app).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_reports_an_unsigned_program() {
        let app = scratch("verify");
        std::fs::copy(std::env::current_exe().unwrap(), app.join(EXE_NAME)).unwrap();
        let report = signature_report(&app).unwrap();
        // `verify` compares this exact version, so the exe has to carry it as is (not 0.4.0.0, not empty).
        assert!(report.lines().any(|line| line == format!("version\t{}", Version::current())), "{report}");
        assert!(report.lines().any(|line| line.starts_with("file\tmidulive.exe\tNotSigned\t")), "{report}");
        assert!(check_signatures(&report, "CN=Midulive", &Version::current()).is_err());
        assert!(verify(&app, &Version::current()).is_err());
        std::fs::remove_dir_all(&app).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_unzips_the_app_files() {
        let stage = scratch("unzip");
        let files = stage.join("files");
        std::fs::create_dir_all(&files).unwrap();
        std::fs::write(files.join(EXE_NAME), "exe").unwrap();
        std::fs::write(files.join("LICENSE"), "license").unwrap();
        let zip = stage.join("Midulive.zip");
        run(Command::new(system32("tar.exe"))
            .arg("-a")
            .arg("-cf")
            .arg(&zip)
            .arg("-C")
            .arg(&files)
            .args([EXE_NAME, "LICENSE"]))
        .unwrap();
        let new_app = unzip(&zip, &stage).unwrap();
        assert_eq!(new_app, stage.join(APP_NAME));
        assert_eq!(std::fs::read_to_string(new_app.join(EXE_NAME)).unwrap(), "exe");
        assert!(!zip.exists(), "el zip se borra");
        std::fs::write(files.join("other.txt"), "x").unwrap();
        run(Command::new(system32("tar.exe")).arg("-a").arg("-cf").arg(&zip).arg("-C").arg(&files).arg("other.txt"))
            .unwrap();
        std::fs::remove_dir_all(&new_app).unwrap();
        assert!(unzip(&zip, &stage).is_err(), "un zip sin midulive.exe");
        std::fs::remove_dir_all(&stage).unwrap();
    }
}

#[cfg(test)]
mod network_tests {
    use super::*;

    /// Descarga y verifica la última versión publicada, como antes de instalarla.
    /// `cargo test -- --ignored downloads_and_verifies_the_latest_release` (necesita red).
    #[test]
    #[ignore]
    fn downloads_and_verifies_the_latest_release() {
        let release = check(&v0()).unwrap().expect("hay versiones publicadas");
        let dir = std::env::temp_dir().join(format!("midulive-update-test-{}", std::process::id()));
        let app = dir.join(APP_NAME);
        std::fs::create_dir_all(&app).unwrap();
        let mut last = (0, None);
        let new_app = prepare(&release, &app, &mut |got, total| last = (got, total)).unwrap();
        println!("{} → {} ({last:?})", release.version, new_app.display());
        assert_eq!(Some(last.0), last.1, "el progreso llega al total");
        // Una app alterada ya no pasa la verificación.
        std::fs::write(new_app.join("Contents/Resources/extra.txt"), "x").unwrap();
        assert!(verify(&new_app, &release.version).is_err());
        clean_leftovers(&app);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn v0() -> Version {
        Version::parse("0.0.0").unwrap()
    }
}
