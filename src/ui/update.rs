//! Versiones nuevas de Midulive: se buscan al abrir la app y cada pocas horas, se
//! anuncian con un botón animado en la barra superior y, al pulsarlo, se
//! descargan, se verifican y la app se reinicia en la nueva. Nunca durante un
//! directo o una grabación: hasta que acaben, el botón espera.
//!
//! Al abrir una versión más nueva que la última que usó el perfil, enseña las
//! novedades de todas las que hay en medio.

use super::main_view::MainView;
use super::palette;
use super::twitch::lucide;
use crate::i18n::tr;
use crate::update::{self, Changes, Release, Version};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

/// Primera búsqueda tras abrir la app, para no competir con el arranque.
const FIRST_CHECK: Duration = Duration::from_secs(10);
/// Cada cuánto se vuelve a buscar con la app abierta.
const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);

#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    /// Sin versión nueva, o sin buscarla todavía.
    Idle,
    /// Hay una versión nueva: el botón la ofrece.
    Available,
    /// Descargando y verificando (fracción descargada, de 0 a 1).
    Downloading(f32),
    /// Descargada y verificada; espera a que acabe el directo para reiniciar.
    Ready(PathBuf),
    /// Ya está en su sitio: la app se cierra para abrir la nueva.
    Installing,
    /// Falló la descarga o la instalación: el botón lo reintenta.
    Failed(SharedString),
}

pub struct Updater {
    pub release: Option<Release>,
    pub phase: Phase,
    /// Búsqueda automática (Ajustes → General).
    auto: bool,
    checking: bool,
    /// La app abierta y, si no se puede reemplazar desde aquí, por qué.
    app: Option<PathBuf>,
    blocker: Option<&'static str>,
    main: WeakEntity<MainView>,
    window: Option<AnyWindowHandle>,
}

enum Download {
    Progress(f32),
    Done(anyhow::Result<PathBuf>),
}

impl Updater {
    pub fn new(auto: bool, main: WeakEntity<MainView>) -> Self {
        let app = update::running_app();
        let blocker = update::install_blocker(app.as_deref());
        Self { release: None, phase: Phase::Idle, auto, checking: false, app, blocker, main, window: None }
    }

    /// Empieza a buscar versiones nuevas. Sólo desde la app instalada: con
    /// `cargo run` y en las pruebas no se consulta GitHub si no se pide.
    pub fn start(&mut self, window: AnyWindowHandle, cx: &mut Context<Self>) {
        self.window = Some(window);
        self.whats_new(cx);
        let Some(app) = self.app.clone() else { return };
        if let Some(error) = update::take_failure() {
            self.toast(Notification::warning(error).title(tr("No se pudo actualizar", "Couldn't update")), cx);
        }
        cx.background_spawn(async move { update::clean_leftovers(&app) }).detach();
        cx.spawn(async move |this, cx| {
            let mut wait = FIRST_CHECK;
            loop {
                cx.background_executor().timer(wait).await;
                wait = CHECK_EVERY;
                let checked = this.update(cx, |u, cx| {
                    if u.auto {
                        u.check(false, cx);
                    }
                });
                if checked.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    pub fn set_auto(&mut self, on: bool, cx: &mut Context<Self>) {
        self.auto = on;
        if on && self.release.is_none() && self.app.is_some() {
            self.check(false, cx);
        }
    }

    /// Busca una versión nueva. Con `manual` (menú «Buscar actualizaciones…»)
    /// avisa también si no la hay o si no se ha podido mirar.
    pub fn check(&mut self, manual: bool, cx: &mut Context<Self>) {
        if self.checking {
            return;
        }
        self.checking = true;
        // `MIDULIVE_UPDATE_FROM=0.1.0` hace como si fuera esa versión, para ensayar una actualización.
        let current = std::env::var("MIDULIVE_UPDATE_FROM")
            .ok()
            .and_then(|v| Version::parse(&v))
            .unwrap_or_else(Version::current);
        cx.spawn(async move |this, cx| {
            let result = on_thread(move || update::check(&current)).await;
            this.update(cx, |u, cx| u.checked(result, manual, cx)).ok();
        })
        .detach();
    }

    fn checked(&mut self, result: anyhow::Result<Option<Release>>, manual: bool, cx: &mut Context<Self>) {
        self.checking = false;
        match result {
            Ok(Some(release)) => {
                let new = self.release.as_ref() != Some(&release);
                // Una descarga en curso o terminada sigue con la versión que tenía.
                if new && matches!(self.phase, Phase::Idle | Phase::Available | Phase::Failed(_)) {
                    log::info!("Versión nueva disponible: Midulive {}", release.version);
                    self.release = Some(release);
                    self.phase = Phase::Available;
                    cx.notify();
                }
                if manual || (new && !self.is_live(cx)) {
                    let version = self.release.as_ref().map(|r| r.version.to_string()).unwrap_or_default();
                    self.toast(
                        Notification::info(trf!(
                            "Midulive {version} está disponible. Pulsa «Actualizar», arriba a la derecha.",
                            "Midulive {version} is available. Click “Update” at the top right."
                        ))
                        .title(tr("Versión nueva", "New version")),
                        cx,
                    );
                }
            }
            Ok(None) => {
                if manual {
                    self.toast(
                        Notification::success(trf!(
                            "Tienes la última versión ({}).",
                            "You're on the latest version ({}).",
                            Version::current()
                        )),
                        cx,
                    );
                }
            }
            Err(error) => {
                log::warn!("No se pudo buscar una versión nueva: {error:#}");
                if manual {
                    self.toast(Notification::warning(format!("{error:#}")).title(tr("Actualizaciones", "Updates")), cx);
                }
            }
        }
    }

    /// El botón: descarga e instala, reinicia o reintenta. Si la app no se puede
    /// reemplazar desde aquí, abre la página de la versión para bajarla a mano.
    pub fn activate(&mut self, cx: &mut Context<Self>) {
        let Some(release) = self.release.clone() else { return };
        if self.blocker.is_some() {
            cx.open_url(&release.page);
            return;
        }
        if self.is_live(cx) {
            return;
        }
        match self.phase.clone() {
            Phase::Available | Phase::Failed(_) => self.download(release, cx),
            Phase::Ready(new_app) => self.install(new_app, cx),
            Phase::Idle | Phase::Downloading(_) | Phase::Installing => {}
        }
    }

    fn download(&mut self, release: Release, cx: &mut Context<Self>) {
        let Some(app) = self.app.clone() else { return };
        self.phase = Phase::Downloading(0.);
        cx.notify();
        let (tx, rx) = async_channel::unbounded();
        let spawned = std::thread::Builder::new().name("update".into()).spawn(move || {
            let mut shown = None;
            let result = update::prepare(&release, &app, &mut |got, total| {
                let Some(total) = total.filter(|&total| total > 0) else { return };
                // Un aviso por punto porcentual, no uno por lectura.
                let percent = got * 100 / total;
                if shown != Some(percent) {
                    shown = Some(percent);
                    let _ = tx.send_blocking(Download::Progress(got as f32 / total as f32));
                }
            });
            let _ = tx.send_blocking(Download::Done(result));
        });
        if let Err(error) = spawned {
            return self.fail(anyhow::anyhow!(error), cx);
        }
        cx.spawn(async move |this, cx| {
            while let Ok(message) = rx.recv().await {
                let done = matches!(message, Download::Done(_));
                if this.update(cx, |u, cx| u.downloaded(message, cx)).is_err() || done {
                    break;
                }
            }
        })
        .detach();
    }

    fn downloaded(&mut self, message: Download, cx: &mut Context<Self>) {
        match message {
            Download::Progress(fraction) => {
                if matches!(self.phase, Phase::Downloading(_)) {
                    self.phase = Phase::Downloading(fraction);
                    cx.notify();
                }
            }
            Download::Done(Ok(new_app)) => self.install(new_app, cx),
            Download::Done(Err(error)) => self.fail(error, cx),
        }
    }

    /// Pone la versión nueva en su sitio y cierra la app, que se vuelve a abrir
    /// sola. En directo, espera a que se pulse otra vez cuando acabe.
    fn install(&mut self, new_app: PathBuf, cx: &mut Context<Self>) {
        let (Some(app), Some(release)) = (self.app.clone(), self.release.clone()) else { return };
        if self.is_live(cx) {
            self.phase = Phase::Ready(new_app);
            cx.notify();
            return;
        }
        if let Err(error) = update::install_when_closed(&new_app, &app) {
            return self.fail(error, cx);
        }
        log::info!("Midulive {} lista: se instala al cerrar la app", release.version);
        self.phase = Phase::Installing;
        cx.notify();
        cx.defer(|cx| cx.dispatch_action(&super::Quit));
    }

    fn fail(&mut self, error: anyhow::Error, cx: &mut Context<Self>) {
        log::warn!("No se pudo actualizar Midulive: {error:#}");
        if let Some(app) = self.app.clone() {
            cx.background_spawn(async move { update::clean_leftovers(&app) }).detach();
        }
        self.phase = Phase::Failed(format!("{error:#}").into());
        cx.notify();
        self.toast(
            Notification::warning(format!("{error:#}")).title(tr("No se pudo actualizar", "Couldn't update")),
            cx,
        );
    }

    /// Si el perfil se usó por última vez con una versión anterior, enseña lo
    /// que ha cambiado desde entonces (todas las versiones que se haya saltado) y
    /// anota esta. Sin red, lo intenta la próxima vez que se abra.
    fn whats_new(&mut self, cx: &mut Context<Self>) {
        let Some(main) = self.main.upgrade() else { return };
        let current = Version::current();
        let last = Version::parse(&main.read(cx).config.last_version);
        let Some(from) = last.filter(|last| *last < current) else {
            // La misma, una posterior (se volvió a una versión anterior) o ilegible.
            record_version(&main, cx);
            return;
        };
        let to = current.clone();
        cx.spawn(async move |this, cx| {
            let changes = match on_thread({
                let from = from.clone();
                move || update::changes_between(&from, &to)
            })
            .await
            {
                Ok(changes) => changes,
                Err(error) => {
                    log::warn!("No se pudieron leer las novedades desde la {from}: {error:#}");
                    return;
                }
            };
            log::info!("Novedades desde la {from}: {} versiones", changes.len());
            let changes: Rc<[Changes]> = changes.into();
            // Sin interrumpir un directo ni otro diálogo: espera a que acaben.
            loop {
                let shown = this.update(cx, |u, cx| {
                    if !changes.is_empty() && (u.is_live(cx) || !u.show_whats_new(changes.clone(), &from, cx)) {
                        return false;
                    }
                    if let Some(main) = u.main.upgrade() {
                        record_version(&main, cx);
                    }
                    true
                });
                match shown {
                    Ok(false) => cx.background_executor().timer(Duration::from_secs(3)).await,
                    _ => break,
                }
            }
        })
        .detach();
    }

    /// Abre el diálogo de novedades si no hay otro abierto.
    fn show_whats_new(&self, changes: Rc<[Changes]>, from: &Version, cx: &mut App) -> bool {
        let Some(window) = self.window else { return false };
        let from = from.clone();
        window
            .update(cx, |_, window, cx| {
                if window.has_active_dialog(cx) {
                    return false;
                }
                open_whats_new(changes, from, window, cx);
                true
            })
            .unwrap_or(false)
    }

    fn is_live(&self, cx: &App) -> bool {
        self.main.upgrade().is_some_and(|main| main.read(cx).is_live())
    }

    fn toast(&self, notification: Notification, cx: &mut App) {
        let Some(window) = self.window else { return };
        window.update(cx, |_, window, cx| window.push_notification(notification, cx)).ok();
    }
}

/// Anota en el perfil que ya se ha abierto con esta versión.
fn record_version(main: &Entity<MainView>, cx: &mut App) {
    let current = Version::current().to_string();
    main.update(cx, |m, cx| {
        if m.config.last_version != current {
            m.config.last_version = current;
            m.settings_changed(cx);
        }
    });
}

/// Diálogo de novedades: los cambios de cada versión desde `from`, la que tenía
/// el perfil, como una línea de tiempo de la más nueva a la más antigua.
pub fn open_whats_new(changes: Rc<[Changes]>, from: Version, window: &mut Window, cx: &mut App) {
    let Some(newest) = changes.first() else { return };
    let title = trf!("Ya tienes Midulive {}", "You're on Midulive {}", newest.version);
    let lead = if changes.len() > 1 {
        trf!("Esto es lo que ha cambiado desde la {from}.", "Here's what changed since {from}.")
    } else {
        tr("Esto es lo que trae.", "Here's what it brings.").to_string()
    };
    let page = newest.page.clone();
    window.open_dialog(cx, move |dialog, _, cx| {
        let theme = cx.theme();
        let page = page.clone();
        let last = changes.len() - 1;
        dialog.w(px(520.)).child(
            v_flex()
                .gap_5()
                .child(
                    v_flex()
                        .gap_1()
                        .pr_8()
                        .child(div().text_xl().font_semibold().child(title.clone()))
                        .child(div().text_sm().text_color(theme.muted_foreground).child(lead.clone())),
                )
                .child(
                    v_flex()
                        .id("whats-new-list")
                        .debug_selector(|| "whats-new".into())
                        .max_h(px(420.))
                        .overflow_y_scrollbar()
                        .pr_3()
                        .children(changes.iter().enumerate().map(|(ix, change)| version_changes(change, ix == 0, ix == last, cx))),
                )
                .child(
                    h_flex()
                        .justify_between()
                        .child(
                            Button::new("whats-new-page")
                                .ghost()
                                .small()
                                .icon(IconName::ExternalLink)
                                .label(tr("Notas en GitHub", "Notes on GitHub"))
                                .on_click(move |_, _, cx| cx.open_url(&page)),
                        )
                        .child(
                            Button::new("whats-new-close")
                                .primary()
                                .small()
                                .px_5()
                                .label(tr("Entendido", "Got it"))
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        ),
                ),
        )
    });
}

/// Un tramo de la línea de tiempo: el punto de la versión (encendido en la
/// instalada), su número y fecha, y sus cambios con el icono de su tipo.
fn version_changes(change: &Changes, installed: bool, last: bool, cx: &App) -> Div {
    let theme = cx.theme();
    let accent = palette::accent();
    // La instalada, encendida y con un halo; las anteriores, huecas.
    let dot = if installed {
        div()
            .size(px(15.))
            .rounded_full()
            .bg(accent.opacity(0.25))
            .flex()
            .items_center()
            .justify_center()
            .child(div().size(px(9.)).rounded_full().bg(accent))
    } else {
        div()
            .size(px(15.))
            .flex()
            .items_center()
            .justify_center()
            .child(div().size(px(9.)).rounded_full().border_2().border_color(theme.muted_foreground.opacity(0.6)))
    };
    let items = change.sections.iter().flat_map(|(title, items)| items.iter().map(move |item| (kind(title), item)));
    h_flex()
        .items_stretch()
        .gap_3()
        .child(
            v_flex()
                .w(px(15.))
                .flex_none()
                .items_center()
                .pt(px(3.))
                .child(dot)
                .when(!last, |el| el.child(div().flex_1().w(px(1.)).mt_1p5().bg(theme.border))),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_2()
                .when(!last, |el| el.pb_6())
                .child(
                    h_flex()
                        .gap_2()
                        .child(div().text_base().font_semibold().child(change.version.to_string()))
                        .when(installed, |el| {
                            el.child(
                                div()
                                    .px_1p5()
                                    .rounded(px(4.))
                                    .bg(accent.opacity(0.16))
                                    .text_color(accent)
                                    .text_xs()
                                    .font_medium()
                                    .child(tr("Instalada", "Installed")),
                            )
                        })
                        .when_some(change.date.as_deref().and_then(format_date), |el, date| {
                            el.child(div().text_xs().text_color(theme.muted_foreground).child(date))
                        }),
                )
                .when(change.sections.is_empty(), |el| {
                    el.child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(tr("Mejoras internas, sin cambios a la vista.", "Internal improvements, nothing visible.")),
                    )
                })
                .children(items.map(|((icon, color, label), item)| {
                    h_flex()
                        .items_start()
                        .gap_2p5()
                        .child(
                            div()
                                .id(SharedString::from(format!("kind-{}-{item}", change.version)))
                                .flex_none()
                                .size(px(20.))
                                .rounded(px(5.))
                                .bg(color.opacity(0.14))
                                .text_color(color)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(icon.xsmall())
                                .tooltip(move |window, cx| Tooltip::new(label).build(window, cx)),
                        )
                        .child(div().flex_1().min_w_0().pt(px(1.)).text_sm().child(capitalize(item)))
                })),
        )
}

/// Icono, color y nombre del tipo de cambio según el apartado de las notas.
fn kind(section: &str) -> (Icon, Hsla, &'static str) {
    match section.to_ascii_lowercase().as_str() {
        "fixes" => (super::AppIcon::Wrench.icon(), palette::ok(), tr("Corrección", "Fix")),
        "performance" => (lucide("cpu"), palette::warn(), tr("Rendimiento", "Performance")),
        _ => (super::AppIcon::Sparkles.icon(), palette::accent(), tr("Novedad", "New")),
    }
}

/// `2026-12-10` → «10 dic 2026» / «Dec 10, 2026».
fn format_date(date: &str) -> Option<String> {
    use chrono::Datelike as _;
    let date = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    let month = [
        tr("ene", "Jan"),
        tr("feb", "Feb"),
        tr("mar", "Mar"),
        tr("abr", "Apr"),
        tr("may", "May"),
        tr("jun", "Jun"),
        tr("jul", "Jul"),
        tr("ago", "Aug"),
        tr("sept", "Sep"),
        tr("oct", "Oct"),
        tr("nov", "Nov"),
        tr("dic", "Dec"),
    ][date.month0() as usize];
    let (day, year) = (date.day(), date.year());
    Some(trf!("{day} {month} {year}", "{month} {day}, {year}"))
}

/// Ejecuta `f` en un hilo propio (las peticiones HTTP bloquean) y espera su resultado.
async fn on_thread<T: Send + 'static>(f: impl FnOnce() -> anyhow::Result<T> + Send + 'static) -> anyhow::Result<T> {
    let (tx, rx) = async_channel::bounded(1);
    std::thread::Builder::new().name("update-check".into()).spawn(move || {
        let _ = tx.send_blocking(f());
    })?;
    rx.recv().await?
}

/// Las novedades de las notas de una versión (las líneas de lista), para el
/// tooltip del botón.
fn highlights(notes: &str) -> Vec<String> {
    const MAX: usize = 6;
    let items: Vec<String> = update::note_sections(notes)
        .into_iter()
        .flat_map(|(_, items)| items)
        .map(|item| format!("• {}", capitalize(&item)))
        .collect();
    if items.len() <= MAX {
        return items;
    }
    let more = items.len() - (MAX - 1);
    let mut shown = items[..MAX - 1].to_vec();
    shown.push(trf!("y {more} cambios más", "and {more} more changes"));
    shown
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

/// Botón de la barra superior, si hay una versión nueva.
pub fn button(updater: &Entity<Updater>, live: bool, cx: &App) -> Option<AnyElement> {
    let u = updater.read(cx);
    let release = u.release.as_ref()?;
    let version = release.version.to_string();
    let accent = palette::accent();
    let wait_live = tr(
        "Podrás actualizar cuando termine el directo o la grabación.",
        "You can update when the stream or recording ends.",
    );
    let (label, hint, enabled): (SharedString, SharedString, bool) = match &u.phase {
        Phase::Idle => return None,
        Phase::Available | Phase::Failed(_) if u.blocker.is_some() => (
            tr("Actualizar", "Update").into(),
            format!("{} {}", u.blocker.unwrap_or_default(), tr("Se abrirá su página para descargarla.", "Its page will open so you can download it.")).into(),
            true,
        ),
        Phase::Available if live => (tr("Actualizar", "Update").into(), wait_live.into(), false),
        Phase::Available => (
            tr("Actualizar", "Update").into(),
            tr("Descarga la versión nueva y reinicia Midulive.", "Downloads the new version and restarts Midulive.").into(),
            true,
        ),
        Phase::Downloading(fraction) => (
            format!("{} %", (fraction * 100.).floor() as u32).into(),
            trf!("Descargando Midulive {version}…", "Downloading Midulive {version}…").into(),
            false,
        ),
        Phase::Ready(_) if live => (tr("Reiniciar", "Restart").into(), wait_live.into(), false),
        Phase::Ready(_) => (
            tr("Reiniciar", "Restart").into(),
            trf!("Reinicia Midulive en la versión {version}.", "Restarts Midulive on version {version}.").into(),
            true,
        ),
        Phase::Installing => (tr("Reiniciando…", "Restarting…").into(), SharedString::default(), false),
        Phase::Failed(error) => (
            tr("Reintentar", "Retry").into(),
            trf!("No se pudo actualizar: {error}", "Couldn't update: {error}").into(),
            !live,
        ),
    };
    let progress = match u.phase {
        Phase::Downloading(fraction) => Some(fraction.clamp(0., 1.)),
        _ => None,
    };
    let failed = matches!(u.phase, Phase::Failed(_));
    let color = if failed { palette::warn() } else { accent };
    let mut tip = vec![trf!("Midulive {version}", "Midulive {version}")];
    tip.extend(highlights(&release.notes));
    if !hint.is_empty() {
        tip.push(String::new());
        tip.push(hint.to_string());
    }
    let tip: SharedString = tip.join("\n").into();
    let updater = updater.clone();
    let pill = h_flex()
        .id("update-button")
        .debug_selector(|| "update-button".into())
        .relative()
        .overflow_hidden()
        .h(px(22.))
        .px_2p5()
        .gap_1p5()
        .rounded(px(11.))
        .border_1()
        .border_color(color.opacity(0.45))
        .bg(color.opacity(0.16))
        .text_color(color)
        .text_xs()
        .font_semibold()
        .when(enabled, |el| el.cursor_pointer().hover(|s| s.bg(color.opacity(0.26))))
        .when(!enabled && progress.is_none(), |el| el.opacity(0.6))
        // La descarga rellena el botón de izquierda a derecha.
        .when_some(progress, |el, fraction| {
            el.child(div().absolute().top_0().left_0().h_full().w(relative(fraction)).bg(color.opacity(0.3)))
        })
        .child(lucide(if failed { "refresh-cw" } else { "arrow-down" }).xsmall())
        .child(div().relative().child(label))
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        // Que el clic no llegue a la barra (su doble clic maximiza la ventana).
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .when(enabled, |el| el.on_click(move |_, _, cx| updater.update(cx, |u, cx| u.activate(cx))));
    if !enabled || failed {
        return Some(pill.into_any_element());
    }
    // Al aparecer, entra y late unas cuantas veces; luego queda quieto (una
    // animación sin fin repintaría la ventana todo el rato).
    let pulses = 3.;
    Some(
        pill.with_animation(
            SharedString::from(format!("update-pulse-{version}")),
            Animation::new(Duration::from_millis(3600)).with_max_fps(60.),
            move |el, t| {
                let appear = (t * 8.).min(1.);
                let glow = (t * pulses * std::f32::consts::PI).sin().powi(2) * (1. - t);
                el.opacity(appear).shadow(vec![BoxShadow {
                    color: accent.opacity(0.55 * glow),
                    offset: point(px(0.), px(0.)),
                    blur_radius: px(10. * glow),
                    spread_radius: px(2. * glow),
                    inset: false,
                }])
            },
        )
        .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[core::prelude::v1::test]
    fn summarizes_release_notes() {
        let notes = "## New\n\n- stream to Facebook\n- redesign Settings\n\n## Fixes\n\n* fix the chat\n\n## Install\n\nUnzip it.";
        assert_eq!(highlights(notes), ["• Stream to Facebook", "• Redesign Settings", "• Fix the chat"]);
        let many: String = (1..=9).map(|n| format!("- change {n}\n")).collect();
        let shown = highlights(&many);
        assert_eq!(shown.len(), 6);
        assert_eq!(shown[4], "• Change 5");
        assert!(shown[5].contains('4'), "{}", shown[5]);
        assert!(highlights("").is_empty());
    }
}
