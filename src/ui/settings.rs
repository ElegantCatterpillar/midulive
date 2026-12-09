//! Ventana de ajustes: destinos de emisión, codificador, vídeo, audio y grabación.

use super::main_view::{MainView, on};
use super::palette;
use crate::i18n::tr;
use crate::config::{
    AUDIO_BITRATES, Canvas, Destination, EncoderKind, FRAME_RATES, H264Profile, MouseAction, Platform, RESOLUTIONS,
    RateControl,
    RecordCodec, RecordQuality, VERTICAL_RESOLUTIONS, YouTubeClient,
};
use crate::engine::devices::{self, DeviceInfo};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

struct DestInputs {
    id: u64,
    name: Entity<InputState>,
    server: Entity<InputState>,
    key: Entity<InputState>,
}

pub struct SettingsView {
    main: Entity<MainView>,
    tab: usize,
    dests: Vec<DestInputs>,
    bitrate: Entity<InputState>,
    vertical_bitrate: Entity<InputState>,
    record_dir: Entity<InputState>,
    /// Cliente OAuth de YouTube: Client ID y secreto.
    youtube_client: [Entity<InputState>; 2],
    /// Idioma de los textos de ejemplo de los campos (se puede cambiar con Ajustes abierto).
    english: bool,
    _subs: Vec<Subscription>,
}

pub fn open(m: &mut MainView, window: &mut Window, cx: &mut Context<MainView>) {
    open_tab(m, 0, window, cx);
}

pub fn open_tab(m: &mut MainView, tab: usize, window: &mut Window, cx: &mut Context<MainView>) {
    if window.has_active_dialog(cx) {
        return;
    }
    let main = cx.entity();
    let config = m.config.clone();
    let twitch = m.twitch.clone();
    let youtube = m.youtube.clone();
    let live = m.live_signal.clone();
    let view = cx.new(|cx| {
        let mut view = SettingsView::new(main, twitch, youtube, live, &config, window, cx);
        view.tab = tab.min(TAB_COUNT - 1);
        view
    });
    // La capa del diálogo se reconstruye con cada frame de la ventana (el preview
    // pinta 30-60 por segundo): pestañas y cuerpo van cacheados y sólo se rehacen al cambiar.
    let tabs = cx.new(|cx| SettingsTabs { _sub: cx.observe(&view, |_, _, cx| cx.notify()), view: view.clone() });
    let tabs = cx.new(|_| super::measured::Measured::new(tabs));
    window.open_dialog(cx, move |dialog, _, cx| {
        dialog
            .title(tr("Ajustes", "Settings"))
            .w(px(780.))
            .child(
                v_flex()
                    .gap_3()
                    .child(super::measured::Measured::element(&tabs, cx))
                    .child(AnyView::from(view.clone()).cached(StyleRefinement::default().w_full().h(px(BODY_HEIGHT)))),
            )
            .footer(DialogFooter::new().child(DialogClose::new().trigger(|b: Button| b.primary().label(tr("Hecho", "Done")))))
    });
}

/// Pestañas de Ajustes (cacheadas aparte del cuerpo).
struct SettingsTabs {
    view: Entity<SettingsView>,
    _sub: Subscription,
}

impl Render for SettingsTabs {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = self.view.clone();
        TabBar::new("settings-tabs")
            .segmented()
            .selected_index(self.view.read(cx).tab)
            .children(tabs().map(|label| Tab::new().label(label)))
            .on_click(move |ix: &usize, _, cx| {
                view.update(cx, |this, cx| {
                    this.tab = *ix;
                    cx.notify();
                });
            })
    }
}

/// Pestañas de Ajustes, en el idioma actual.
fn tabs() -> [&'static str; 6] {
    [
        tr("Emisión", "Stream"),
        tr("Salida", "Output"),
        tr("Vídeo", "Video"),
        tr("Audio", "Audio"),
        tr("Grabación", "Recording"),
        tr("General", "General"),
    ]
}
const TAB_COUNT: usize = 6;
const BODY_HEIGHT: f32 = 470.;

impl SettingsView {
    fn new(
        main: Entity<MainView>,
        twitch: Entity<super::twitch::Twitch>,
        youtube: Entity<super::youtube::YouTube>,
        live: Entity<super::main_view::Ticker>,
        config: &crate::config::Config,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subs = vec![
            // Al conectar Twitch la clave cambia fuera de este formulario: se refleja aquí.
            cx.observe_in(&main, window, |this: &mut Self, main, window, cx| {
                this.sync_dest_inputs(&main, window, cx);
                this.sync_placeholders(window, cx);
                cx.notify();
            }),
            cx.observe(&twitch, |_, _, cx| cx.notify()),
            cx.observe(&youtube, |_, _, cx| cx.notify()),
            // Estado de Enhanced Broadcasting durante el directo.
            cx.observe(&live, |_, _, cx| cx.notify()),
            // Al cerrar Ajustes deja de esperar el botón del ratón que se iba a asignar.
            cx.on_release(|this: &mut Self, cx| {
                this.main.update(cx, |m, cx| {
                    if m.mouse_learning {
                        m.learn_mouse_button(false, cx);
                    }
                })
            }),
        ];
        let bitrate = cx.new(|cx| {
            InputState::new(window, cx).default_value(config.output.video_bitrate_kbps.to_string()).placeholder("6000")
        });
        subs.push(cx.subscribe(&bitrate, |this: &mut Self, state, ev: &InputEvent, cx| {
            if !matches!(ev, InputEvent::Change) {
                return;
            }
            if let Ok(kbps) = state.read(cx).value().trim().parse::<u32>() {
                if (200..=100_000).contains(&kbps) {
                    this.main.update(cx, |m, cx| {
                        m.config.output.video_bitrate_kbps = kbps;
                        m.settings_changed(cx);
                    });
                }
            }
        }));
        let vertical_bitrate = cx.new(|cx| {
            InputState::new(window, cx).default_value(config.vertical.bitrate_kbps.to_string()).placeholder("6000")
        });
        subs.push(cx.subscribe(&vertical_bitrate, |this: &mut Self, state, ev: &InputEvent, cx| {
            if !matches!(ev, InputEvent::Change) {
                return;
            }
            if let Ok(kbps) = state.read(cx).value().trim().parse::<u32>()
                && (200..=100_000).contains(&kbps)
            {
                this.main.update(cx, |m, cx| {
                    m.config.vertical.bitrate_kbps = kbps;
                    m.settings_changed(cx);
                });
            }
        }));
        let record_dir = cx.new(|cx| InputState::new(window, cx).default_value(config.output.record_dir.clone()));
        subs.push(cx.subscribe(&record_dir, |this: &mut Self, state, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                let dir = state.read(cx).value().trim().to_string();
                if !dir.is_empty() {
                    this.main.update(cx, |m, cx| {
                        m.config.output.record_dir = dir;
                        m.settings_changed(cx);
                    });
                }
            }
        }));
        let saved = &config.youtube_client;
        let set_id: fn(&mut YouTubeClient, String) = |c, v| c.id = v;
        let set_secret: fn(&mut YouTubeClient, String) = |c, v| c.secret = v;
        let [id_placeholder, secret_placeholder] = youtube_client_placeholders();
        let youtube_client = [
            (&saved.id, id_placeholder, false, set_id),
            (&saved.secret, secret_placeholder, true, set_secret),
        ]
        .map(|(value, placeholder, masked, set)| {
            let state =
                cx.new(|cx| InputState::new(window, cx).default_value(value.clone()).placeholder(placeholder).masked(masked));
            subs.push(cx.subscribe(&state, move |this: &mut Self, state, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change) {
                    let value = state.read(cx).value().trim().to_string();
                    this.main.update(cx, |m, cx| {
                        set(&mut m.config.youtube_client, value);
                        m.settings_changed(cx);
                    });
                }
            }));
            state
        });
        let mut this = Self {
            main,
            tab: 0,
            dests: Vec::new(),
            bitrate,
            vertical_bitrate,
            record_dir,
            youtube_client,
            english: crate::i18n::is_english(),
            _subs: subs,
        };
        for dest in &config.destinations {
            this.add_dest_inputs(dest, window, cx);
        }
        this
    }

    fn add_dest_inputs(&mut self, dest: &Destination, window: &mut Window, cx: &mut Context<Self>) {
        let id = dest.id;
        let mut field = |value: &str,
                         placeholder: &'static str,
                         masked: bool,
                         set: fn(&mut Destination, String),
                         cx: &mut Context<Self>| {
            let state = cx.new(|cx| {
                InputState::new(window, cx).default_value(value.to_string()).placeholder(placeholder).masked(masked)
            });
            self._subs.push(cx.subscribe(&state, move |this: &mut Self, state, ev: &InputEvent, cx| {
                if !matches!(ev, InputEvent::Change) {
                    return;
                }
                let value = state.read(cx).value().trim().to_string();
                this.main.update(cx, |m, cx| {
                    if let Some(dest) = m.config.destinations.iter_mut().find(|d| d.id == id) {
                        set(dest, value);
                        // Un destino sin clave o servidor no puede quedar activo.
                        if !dest.is_configured() {
                            dest.enabled = false;
                        }
                        m.settings_changed(cx);
                    }
                });
            }));
            state
        };
        let [name_placeholder, server_placeholder, key_placeholder] = dest_placeholders();
        let name = field(&dest.name, name_placeholder, false, |d, v| d.name = if v.is_empty() { d.platform.label().into() } else { v }, cx);
        let server = field(&dest.server, server_placeholder, false, |d, v| d.server = v, cx);
        let key = field(&dest.key, key_placeholder, true, |d, v| d.key = v, cx);
        self.dests.push(DestInputs { id, name, server, key });
    }

    /// Pone en el idioma actual los textos de ejemplo de los campos.
    fn sync_placeholders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let english = crate::i18n::is_english();
        if english == self.english {
            return;
        }
        self.english = english;
        let mut set = |input: &Entity<InputState>, text: &'static str| {
            input.update(cx, |s, cx| s.set_placeholder(text, window, cx));
        };
        for dest in &self.dests {
            for (input, text) in [&dest.name, &dest.server, &dest.key].into_iter().zip(dest_placeholders()) {
                set(input, text);
            }
        }
        for (input, text) in self.youtube_client.iter().zip(youtube_client_placeholders()) {
            set(input, text);
        }
    }

    /// Crea los campos de destinos nuevos y actualiza las claves o servidores cambiados desde fuera.
    fn sync_dest_inputs(&mut self, main: &Entity<MainView>, window: &mut Window, cx: &mut Context<Self>) {
        // Se llama con cada cambio de la app: sólo se copia lo que hay que tocar.
        let (mut missing, mut updates) = (Vec::new(), Vec::new());
        for dest in &main.read(cx).config.destinations {
            match self.dests.iter().find(|d| d.id == dest.id) {
                None => missing.push(dest.clone()),
                Some(inputs) => {
                    if inputs.server.read(cx).value().trim() != dest.server {
                        updates.push((inputs.server.clone(), dest.server.clone()));
                    }
                    if inputs.key.read(cx).value().trim() != dest.key {
                        updates.push((inputs.key.clone(), dest.key.clone()));
                    }
                }
            }
        }
        for dest in &missing {
            self.add_dest_inputs(dest, window, cx);
        }
        for (input, value) in updates {
            input.update(cx, |s, cx| s.set_value(value, window, cx));
        }
    }

    fn add_vertical(&mut self, platform: Platform, window: &mut Window, cx: &mut Context<Self>) {
        let dest = self.main.update(cx, |m, cx| {
            let dest = m.config.add_vertical_destination(platform);
            m.settings_changed(cx);
            dest
        });
        self.add_dest_inputs(&dest, window, cx);
    }

    fn add_custom(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dest = Destination::new(Platform::Custom);
        self.add_dest_inputs(&dest, window, cx);
        self.main.update(cx, |m, cx| {
            m.config.destinations.push(dest);
            m.settings_changed(cx);
        });
    }

    fn remove_dest(&mut self, id: u64, cx: &mut Context<Self>) {
        self.dests.retain(|d| d.id != id);
        self.main.update(cx, |m, cx| {
            m.config.destinations.retain(|d| d.id != id);
            m.settings_changed(cx);
        });
    }
}

/// Textos de ejemplo de los campos de un destino: nombre, servidor y clave.
fn dest_placeholders() -> [&'static str; 3] {
    [tr("Nombre", "Name"), tr("rtmps://servidor/app", "rtmps://server/app"), tr("Clave de emisión", "Stream key")]
}

/// Textos de ejemplo del cliente OAuth de YouTube: Client ID y secreto.
fn youtube_client_placeholders() -> [&'static str; 2] {
    ["Client ID (….apps.googleusercontent.com)", tr("Secreto del cliente", "Client secret")]
}

/// Opciones del selector de micrófono: el predeterminado del sistema (con el
/// nombre del que es ahora), los conectados y, si el elegido no está conectado,
/// ese mismo marcado como tal para que se vea cuál era.
pub fn mic_choices(
    mics: &[DeviceInfo],
    default: Option<&DeviceInfo>,
    current: &Option<String>,
) -> Vec<(String, Option<String>)> {
    let default = match default {
        Some(d) => trf!("Predeterminado del sistema ({})", "System default ({})", d.name),
        None => tr("Predeterminado del sistema", "System default").into(),
    };
    let mut out = vec![(default, None)];
    out.extend(mics.iter().map(|d| (d.name.clone(), Some(d.id.clone()))));
    if !out.iter().any(|(_, id)| id == current) {
        let name = current
            .as_deref()
            .and_then(devices::name_from_unique_id)
            .unwrap_or_else(|| tr("Micrófono", "Microphone").into());
        out.push((trf!("{name} (no conectado)", "{name} (not connected)"), current.clone()));
    }
    out
}

/// Selector desplegable de una opción entre varias.
fn choice<T: Clone + PartialEq + 'static>(
    id: impl Into<ElementId>,
    main: &Entity<MainView>,
    options: Vec<(String, T)>,
    current: T,
    disabled: bool,
    apply: fn(&mut MainView, T, &mut Context<MainView>),
) -> AnyElement {
    let label = options.iter().find(|(_, v)| *v == current).map(|(l, _)| l.clone()).unwrap_or_else(|| "—".into());
    let button = Button::new(id).outline().small().label(label).dropdown_caret(true);
    if disabled {
        return button.disabled(true).into_any_element();
    }
    let weak = main.downgrade();
    button
        .dropdown_menu(move |mut menu, _, _| {
            for (label, value) in options.iter().cloned() {
                let weak = weak.clone();
                let checked = value == current;
                menu = menu.item(PopupMenuItem::new(label).checked(checked).on_click(move |_, _, cx| {
                    weak.update(cx, |m, cx| apply(m, value.clone(), cx)).ok();
                }));
            }
            menu
        })
        .into_any_element()
}

fn field(label: &'static str, hint: Option<&'static str>, control: impl IntoElement, cx: &App) -> Div {
    let theme = cx.theme();
    h_flex()
        .items_start()
        .gap_4()
        .py_1p5()
        .child(
            v_flex()
                .w(px(210.))
                .flex_none()
                .child(div().text_sm().child(label))
                .when_some(hint, |el, hint| el.child(div().text_xs().text_color(theme.muted_foreground).child(hint))),
        )
        .child(div().flex_1().min_w_0().child(control))
}

#[derive(Clone, Copy)]
enum TwitchOption {
    Enhanced,
    DualFormat,
    TestMode,
}

/// Cambia una opción de Twitch del destino `id`.
fn set_twitch(main: &Entity<MainView>, id: u64, option: TwitchOption) -> impl Fn(&bool, &mut Window, &mut App) + 'static {
    on(main, move |m: &mut MainView, on: &bool, _, cx| {
        if let Some(d) = m.config.destinations.iter_mut().find(|d| d.id == id) {
            match option {
                TwitchOption::Enhanced => d.enhanced = *on,
                TwitchOption::DualFormat => d.enhanced_vertical = *on,
                TwitchOption::TestMode => d.bandwidth_test = *on,
            }
            m.settings_changed(cx);
        }
    })
}

/// Opciones propias de Twitch: Enhanced Broadcasting (con Dual Format y su
/// estado en directo) y el modo prueba.
fn twitch_block(ix: usize, dest: &Destination, main: &Entity<MainView>, m: &MainView, cx: &App) -> Div {
    use crate::engine::enhanced::EnhancedState;
    let theme = cx.theme();
    let main = main.clone();
    let id = dest.id;
    let vertical_on = m.config.vertical.enabled;
    let status = (dest.enhanced && m.stats.streaming).then(|| m.stats.enhanced.clone()).flatten().map(|state| match state {
        EnhancedState::Preparing => {
            (tr("Pidiendo las calidades a Twitch…", "Requesting qualities from Twitch…").to_string(), theme.muted_foreground)
        }
        EnhancedState::Active { summary, warning } => (
            match warning {
                Some(w) => trf!("En directo: {summary}. Aviso de Twitch: {w}", "Live: {summary}. Twitch warning: {w}"),
                None => trf!("En directo: {summary}", "Live: {summary}"),
            },
            palette::ok(),
        ),
        EnhancedState::Fallback(reason) => (
            trf!(
                "No disponible ({reason}). Twitch recibe la emisión normal.",
                "Unavailable ({reason}). Twitch gets the regular stream."
            ),
            palette::warn(),
        ),
    });
    let hint = |text: &'static str| div().text_xs().text_color(theme.muted_foreground).child(text);
    v_flex()
        .gap_1p5()
        .pt_1()
        .child(
            h_flex()
                .gap_2()
                .child(div().flex_1().text_sm().child("Enhanced Broadcasting"))
                .child(Switch::new(("enhanced", ix)).small().checked(dest.enhanced).on_change(set_twitch(&main, id, TwitchOption::Enhanced))),
        )
        .child(hint(tr(
            "Midulive codifica aquí las calidades que pide Twitch (en el Media Engine, sin CPU) y las envía juntas: \
             tus espectadores eligen calidad sin depender de la transcodificación de Twitch.",
            "Midulive encodes the qualities Twitch asks for here (on the Media Engine, no CPU) and sends them \
             together: your viewers pick a quality without relying on Twitch transcoding.",
        )))
        .when(dest.enhanced, |el| {
            el.child(
                h_flex()
                    .gap_2()
                    .pt_1()
                    .child(div().flex_1().text_sm().child(tr("Dual Format: también en vertical", "Dual Format: vertical too")))
                    .child(
                        Switch::new(("enhanced-vertical", ix))
                            .small()
                            .checked(dest.enhanced_vertical && vertical_on)
                            .disabled(!vertical_on)
                            .on_change(set_twitch(&main, id, TwitchOption::DualFormat)),
                    ),
            )
            .child(hint(if vertical_on {
                tr(
                    "Envía también el lienzo vertical: Twitch lo muestra a quien ve el directo en el móvil.",
                    "Also sends the vertical canvas: Twitch shows it to viewers watching on mobile.",
                )
            } else {
                tr(
                    "Activa el lienzo vertical en Ajustes → Vídeo para enviarlo también.",
                    "Turn on the vertical canvas in Settings → Video to send it too.",
                )
            }))
        })
        .when(dest.enhanced && vertical_on && dest.canvas == Canvas::Vertical, |el| {
            el.child(hint(tr(
                "Sólo funciona con Twitch en el lienzo principal; en el vertical emite como siempre.",
                "Only works with Twitch on the main canvas; on the vertical one it streams as usual.",
            )))
        })
        .when(dest.enhanced && m.engine.is_streaming() && status.is_none(), |el| {
            el.child(hint(tr("Se aplicará en la próxima emisión.", "Applies from the next stream.")))
        })
        .when_some(status, |el, (text, color)| el.child(div().text_xs().text_color(color).child(text)))
        .child(
            h_flex()
                .gap_2()
                .pt_2()
                .child(div().flex_1().text_sm().child(tr("Modo prueba: no sale en directo", "Test mode: doesn't go live")))
                .child(
                    Switch::new(("twitch-test", ix))
                        .small()
                        .checked(dest.bandwidth_test)
                        .on_change(set_twitch(&main, id, TwitchOption::TestMode)),
                ),
        )
        .child(hint(tr(
            "Twitch recibe la emisión pero no la publica ni avisa a tus seguidores (bandwidthtest). \
             Sirve para probar la conexión y Enhanced Broadcasting.",
            "Twitch receives the stream but doesn't publish it or notify your followers (bandwidthtest). \
             Useful for testing the connection and Enhanced Broadcasting.",
        )))
        .when(dest.bandwidth_test, |el| {
            el.child(
                h_flex().child(
                    Button::new(("twitch-inspector", ix))
                        .xsmall()
                        .ghost()
                        .icon(IconName::ExternalLink)
                        .label(tr("Ver la prueba en Twitch Inspector", "View the test in Twitch Inspector"))
                        .on_click(|_, _, cx| cx.open_url("https://inspector.twitch.tv")),
                ),
            )
        })
}

fn notice(text: &'static str, cx: &App) -> Div {
    div()
        .px_3()
        .py_2()
        .rounded(cx.theme().radius)
        .bg(palette::warn().opacity(0.12))
        .text_color(palette::warn())
        .text_xs()
        .child(text)
}

impl SettingsView {
    fn stream_tab(&self, cx: &mut Context<Self>) -> Div {
        let main = self.main.clone();
        let m = main.read(cx);
        let auto_reconnect = m.config.output.auto_reconnect;
        let dests: Vec<Destination> = m.config.destinations.clone();
        let twitch = m.twitch.clone();
        let youtube = m.youtube.clone();
        let twitch_connected = m.config.twitch.is_some();
        let first_twitch = m.config.primary_destination(Platform::Twitch).map(|d| d.id);
        let first_youtube = m.config.primary_destination(Platform::YouTube).map(|d| d.id);
        let has_youtube_vertical = dests.iter().any(|d| d.platform == Platform::YouTube && Some(d.id) != first_youtube);
        let theme = cx.theme().clone();
        let vertical_on = m.config.vertical.enabled;
        let cards = dests.iter().enumerate().filter_map(|(ix, dest)| {
            let inputs = self.dests.iter().find(|d| d.id == dest.id)?;
            let id = dest.id;
            let custom = dest.platform == Platform::Custom;
            // Las cuentas se vinculan al destino principal de su plataforma.
            let linked = first_twitch == Some(id);
            let linked_youtube = first_youtube == Some(id);
            // Señal extra de una plataforma (p. ej. YouTube vertical): con nombre propio y se puede borrar.
            let extra = !custom && Some(id) != m.config.primary_destination(dest.platform).map(|d| d.id);
            let named = custom || extra;
            // En YouTube la clave elige el directo programado: se puede cambiar siempre.
            let key_from_account = linked && twitch_connected;
            Some(
                v_flex()
                    .gap_2()
                    .p_3()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .bg(palette::panel())
                    .child(
                        h_flex()
                            .gap_2()
                            .child(super::platform_logo(dest.platform, theme.muted_foreground))
                            .child(div().text_sm().font_semibold().child(if extra { dest.name.clone() } else { dest.platform.label().to_string() }))
                            .child(div().flex_1())
                            .when(!dest.is_configured(), |el| {
                                el.child(div().text_xs().text_color(theme.muted_foreground).child(tr("Sin configurar", "Not set up")))
                            })
                            .child(
                                Switch::new(("settings-dest", ix))
                                    .small()
                                    .checked(dest.enabled)
                                    .disabled(!dest.is_configured())
                                    .on_change(on(&main, move |m, on: &bool, window, cx| {
                                        m.set_destination_enabled(id, *on, window, cx)
                                    })),
                            )
                            .when(named, |el| {
                                el.child(
                                    Button::new(("settings-dest-del", ix))
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Delete)
                                        .tooltip(tr("Eliminar destino", "Remove destination"))
                                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.remove_dest(id, cx))),
                                )
                            }),
                    )
                    .when(linked, |el| el.child(super::twitch::settings_block(&twitch, &main, cx)))
                    .when(dest.platform == Platform::Twitch && !extra, |el| {
                        el.child(twitch_block(ix, dest, &main, m, cx))
                    })
                    .when(linked_youtube && youtube.read(cx).asks_client(), |el| {
                        let [id, secret] = &self.youtube_client;
                        el.child(div().debug_selector(|| "youtube-client-id".into()).child(Input::new(id).small()))
                            .child(Input::new(secret).small().mask_toggle())
                    })
                    .when(linked_youtube, |el| el.child(super::youtube::settings_block(&youtube, &main, cx)))
                    .when(vertical_on, |el| {
                        let current = dest.canvas;
                        let weak = main.downgrade();
                        el.child(
                            h_flex()
                                .gap_2()
                                .child(div().text_xs().text_color(theme.muted_foreground).child(tr("Lienzo", "Canvas")))
                                .child(
                                    Button::new(("settings-dest-canvas", ix))
                                        .outline()
                                        .xsmall()
                                        .label(current.label())
                                        .dropdown_caret(true)
                                        .dropdown_menu(move |mut menu, _, _| {
                                            for canvas in Canvas::ALL {
                                                let weak = weak.clone();
                                                menu = menu.item(
                                                    PopupMenuItem::new(canvas.label())
                                                        .checked(canvas == current)
                                                        .on_click(move |_, _, cx| {
                                                            weak.update(cx, |m, cx| {
                                                                if let Some(d) = m.config.destinations.iter_mut().find(|d| d.id == id) {
                                                                    d.canvas = canvas;
                                                                    m.settings_changed(cx);
                                                                }
                                                            })
                                                            .ok();
                                                        }),
                                                );
                                            }
                                            menu
                                        }),
                                ),
                        )
                    })
                    .when(dest.needs_vertical() && !vertical_on, |el| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(tr(
                                    "Emite el lienzo vertical: al activar este destino se activa también el lienzo.",
                                    "Streams the vertical canvas: turning on this destination turns on the canvas too.",
                                )),
                        )
                    })
                    .when(named, |el| el.child(Input::new(&inputs.name).small()))
                    .child(Input::new(&inputs.server).small())
                    .when(!key_from_account, |el| el.child(Input::new(&inputs.key).small().mask_toggle()))
                    .child(div().text_xs().text_color(theme.muted_foreground).child(dest.platform.hint())),
            )
        });
        v_flex()
            .gap_3()
            .children(cards)
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("add-custom")
                            .outline()
                            .small()
                            .icon(IconName::Plus)
                            .label(tr("Añadir RTMP personalizado", "Add custom RTMP"))
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.add_custom(window, cx))),
                    )
                    .when(!has_youtube_vertical, |el| {
                        el.child(
                            Button::new("add-youtube-vertical")
                                .outline()
                                .small()
                                .icon(IconName::Plus)
                                .label(tr("Añadir YouTube vertical", "Add YouTube vertical"))
                                .tooltip(tr(
                                    "Un segundo directo en YouTube, con otra clave, que recibe el lienzo vertical",
                                    "A second YouTube stream, with its own key, that gets the vertical canvas",
                                ))
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.add_vertical(Platform::YouTube, window, cx)
                                })),
                        )
                    }),
            )
            .child(field(
                tr("Reconexión automática", "Auto reconnect"),
                Some(tr(
                    "Si un destino se cae, se reintenta sin detener los demás.",
                    "If a destination drops, it retries without stopping the others.",
                )),
                Switch::new("auto-reconnect").checked(auto_reconnect).on_change(on(&main, |m, on: &bool, _, cx| {
                    m.config.output.auto_reconnect = *on;
                    m.settings_changed(cx);
                })),
                cx,
            ))
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(if cfg!(windows) {
                        tr(
                            "Las claves se guardan sólo en este equipo, dentro de tu perfil de usuario.",
                            "Keys are stored only on this PC, inside your user profile.",
                        )
                    } else {
                        tr(
                            "Las claves se guardan sólo en este Mac (archivo con permisos 600).",
                            "Keys are stored only on this Mac (file with 600 permissions).",
                        )
                    }),
            )
    }

    fn output_tab(&self, cx: &mut Context<Self>) -> Div {
        let main = &self.main;
        let m = main.read(cx);
        let out = m.config.output.clone();
        let live = m.is_live();
        let cx: &App = cx;
        v_flex()
            .when(live, |el| {
                el.child(notice(
                    tr(
                        "Hay una emisión o grabación en curso: los cambios se aplicarán en la siguiente.",
                        "A stream or recording is in progress: changes will apply to the next one.",
                    ),
                    cx,
                ))
            })
            .child(field(
                tr("Codificador de vídeo", "Video encoder"),
                Some(tr(
                    "Hardware = mínimo uso de CPU. HEVC sólo en plataformas con Enhanced RTMP (YouTube).",
                    "Hardware = minimal CPU use. HEVC only on platforms with Enhanced RTMP (YouTube).",
                )),
                choice(
                    "encoder",
                    main,
                    EncoderKind::ALL.iter().map(|e| (e.label().to_string(), *e)).collect(),
                    out.encoder,
                    false,
                    |m, v, cx| {
                        m.config.output.encoder = v;
                        m.settings_changed(cx);
                    },
                ),
                cx,
            ))
            .child(field(
                tr("Control de bitrate", "Rate control"),
                Some(tr("CBR es lo que piden las plataformas de directo.", "CBR is what streaming platforms ask for.")),
                choice(
                    "rate-control",
                    main,
                    RateControl::ALL.iter().map(|e| (e.label().to_string(), *e)).collect(),
                    out.rate_control,
                    false,
                    |m, v, cx| {
                        m.config.output.rate_control = v;
                        m.settings_changed(cx);
                    },
                ),
                cx,
            ))
            .child(field(
                tr("Bitrate de vídeo (kbps)", "Video bitrate (kbps)"),
                Some("1080p30: 4500–6000 · 1080p60: 6000–9000 · 720p30: 2500–4000"),
                Input::new(&self.bitrate).small().w(px(140.)),
                cx,
            ))
            .child(field(
                tr("Perfil H.264", "H.264 profile"),
                None,
                choice(
                    "profile",
                    main,
                    H264Profile::ALL.iter().map(|e| (e.label().to_string(), *e)).collect(),
                    out.profile,
                    out.encoder.is_hevc(),
                    |m, v, cx| {
                        m.config.output.profile = v;
                        m.settings_changed(cx);
                    },
                ),
                cx,
            ))
            .child(field(
                tr("Intervalo de keyframes", "Keyframe interval"),
                Some(tr(
                    "2 s es el valor recomendado por Twitch, YouTube y Kick.",
                    "2 s is the value Twitch, YouTube and Kick recommend.",
                )),
                choice(
                    "keyframe",
                    main,
                    (1..=4u32).map(|s| (format!("{s} s"), s)).collect(),
                    out.keyframe_interval_sec,
                    false,
                    |m, v, cx| {
                        m.config.output.keyframe_interval_sec = v;
                        m.settings_changed(cx);
                    },
                ),
                cx,
            ))
            .child(field(
                tr("Bitrate dinámico", "Dynamic bitrate"),
                Some(tr(
                    "Si un destino se satura, baja el bitrate de vídeo de su lienzo hasta que la red se recupera (y luego lo sube poco a poco).",
                    "If a destination gets congested, lowers its canvas's video bitrate until the network recovers (then raises it gradually).",
                )),
                Switch::new("dynamic-bitrate").checked(out.dynamic_bitrate).on_change(on(main, |m, on: &bool, _, cx| {
                    m.config.output.dynamic_bitrate = *on;
                    m.settings_changed(cx);
                })),
                cx,
            ))
            .child(field(
                tr("Bitrate de audio (AAC)", "Audio bitrate (AAC)"),
                None,
                choice(
                    "audio-bitrate",
                    main,
                    AUDIO_BITRATES.iter().map(|b| (format!("{b} kbps"), *b)).collect(),
                    out.audio_bitrate_kbps,
                    false,
                    |m, v, cx| {
                        m.config.output.audio_bitrate_kbps = v;
                        m.settings_changed(cx);
                    },
                ),
                cx,
            ))
    }

    fn video_tab(&self, cx: &mut Context<Self>) -> Div {
        let main = &self.main;
        let m = main.read(cx);
        let video = m.config.video.clone();
        let vertical = m.config.vertical.clone();
        let live = m.is_live();
        let cx: &App = cx;
        let mut vertical_resolutions: Vec<(String, (u32, u32))> =
            VERTICAL_RESOLUTIONS.iter().map(|(w, h, label)| (label.to_string(), (*w, *h))).collect();
        if !vertical_resolutions.iter().any(|(_, r)| *r == (vertical.width, vertical.height)) {
            vertical_resolutions.push((format!("{}×{}", vertical.width, vertical.height), (vertical.width, vertical.height)));
        }
        let mut resolutions: Vec<(String, (u32, u32))> =
            RESOLUTIONS.iter().map(|(w, h, label)| (label.to_string(), (*w, *h))).collect();
        if !resolutions.iter().any(|(_, r)| *r == (video.width, video.height)) {
            resolutions.push((format!("{}×{}", video.width, video.height), (video.width, video.height)));
        }
        v_flex()
            .when(live, |el| {
                el.child(notice(
                    tr(
                        "Detén la emisión y la grabación para cambiar la resolución o los fps.",
                        "Stop streaming and recording to change the resolution or fps.",
                    ),
                    cx,
                ))
            })
            .child(field(
                tr("Resolución del lienzo", "Canvas resolution"),
                Some(tr(
                    "Es también la resolución de salida. Para TikTok o Instagram a la vez, activa el lienzo vertical.",
                    "It's also the output resolution. For TikTok or Instagram at the same time, turn on the vertical canvas.",
                )),
                choice("resolution", main, resolutions, (video.width, video.height), live, |m, (w, h), cx| {
                    m.config.video.width = w;
                    m.config.video.height = h;
                    m.video_changed(cx);
                }),
                cx,
            ))
            .child(field(
                tr("Fotogramas por segundo", "Frames per second"),
                None,
                choice(
                    "fps",
                    main,
                    FRAME_RATES.iter().map(|f| (format!("{f} fps"), *f)).collect(),
                    video.fps,
                    live,
                    |m, v, cx| {
                        m.config.video.fps = v;
                        m.video_changed(cx);
                    },
                ),
                cx,
            ))
            .child(field(
                tr("Lienzo vertical", "Vertical canvas"),
                Some(tr(
                    "Un segundo lienzo, con sus propias posiciones, que se codifica aparte para TikTok, Instagram o Shorts mientras emites en horizontal. Elige qué destinos lo reciben en Emisión.",
                    "A second canvas, with its own layout, encoded separately for TikTok, Instagram or Shorts while you stream in landscape. Choose which destinations get it in Stream.",
                )),
                Switch::new("vertical-enabled")
                    .checked(vertical.enabled)
                    .disabled(live)
                    .on_change(on(main, |m, on: &bool, _, cx| m.set_vertical_enabled(*on, cx))),
                cx,
            ))
            .when(vertical.enabled, |el| {
                el.child(field(
                    tr("Resolución vertical", "Vertical resolution"),
                    None,
                    choice(
                        "vertical-resolution",
                        main,
                        vertical_resolutions,
                        (vertical.width, vertical.height),
                        live,
                        |m, (w, h), cx| {
                            m.config.vertical.width = w;
                            m.config.vertical.height = h;
                            m.vertical_changed(cx);
                        },
                    ),
                    cx,
                ))
                .child(field(
                    tr("Bitrate vertical (kbps)", "Vertical bitrate (kbps)"),
                    Some(tr(
                        "Se suma al del lienzo principal: asegúrate de que tu subida aguanta los dos.",
                        "Adds to the main canvas bitrate: make sure your upload can handle both.",
                    )),
                    Input::new(&self.vertical_bitrate).small().w(px(140.)),
                    cx,
                ))
            })
            .child(field(
                tr("Preview en modo ahorro", "Eco preview"),
                Some(tr(
                    "Limita el preview a 30 fps mientras no emites ni grabas.",
                    "Limits the preview to 30 fps while you're not streaming or recording.",
                )),
                Switch::new("eco").checked(video.eco_preview).on_change(on(main, |m, on: &bool, _, cx| {
                    m.config.video.eco_preview = *on;
                    m.video_changed(cx);
                })),
                cx,
            ))
    }

    fn audio_tab(&self, cx: &mut Context<Self>) -> Div {
        let main = &self.main;
        let audio = main.read(cx).config.audio.clone();
        let m = main.read(cx);
        let mics = mic_choices(&m.mics, m.default_mic.as_ref(), &audio.mic_device);
        let cx: &App = cx;
        v_flex()
            .child(field(
                tr("Micrófono", "Microphone"),
                None,
                Switch::new("mic-enabled").checked(audio.mic_enabled).on_change(on(main, |m, on: &bool, _, cx| {
                    m.config.audio.mic_enabled = *on;
                    m.audio_changed(cx);
                })),
                cx,
            ))
            .child(field(
                tr("Dispositivo de entrada", "Input device"),
                None,
                choice("mic-device", main, mics, audio.mic_device.clone(), !audio.mic_enabled, |m, v, cx| {
                    m.config.audio.mic_device = v;
                    m.audio_changed(cx);
                }),
                cx,
            ))
            .child(field(
                tr("Procesado de voz", "Voice processing"),
                Some(tr(
                    "Filtro de graves (80 Hz) y compresor en el micrófono: evitan los golpes de aire y que la voz \
                     sature al acercarte o subir el tono. La salida siempre pasa por un limitador a −1 dBFS.",
                    "Low-cut filter (80 Hz) and compressor on the mic: they prevent plosives and stop your voice \
                     clipping when you get closer or louder. The output always goes through a −1 dBFS limiter.",
                )),
                Switch::new("voice-processing").checked(audio.voice_processing).disabled(!audio.mic_enabled).on_change(
                    on(main, |m, on: &bool, _, cx| {
                        m.config.audio.voice_processing = *on;
                        m.audio_changed(cx);
                    }),
                ),
                cx,
            ))
            .child(field(
                tr("Audio del sistema", "System audio"),
                Some(if cfg!(windows) {
                    tr(
                        "Captura lo que suena en el equipo. El audio de Midulive se excluye.",
                        "Captures what plays on this PC. Midulive's own audio is left out.",
                    )
                } else {
                    tr(
                        "Captura lo que suena en el Mac (requiere el permiso de grabación de pantalla). El audio de Midulive se excluye.",
                        "Captures what plays on the Mac (needs the screen recording permission). Midulive's own audio is left out.",
                    )
                }),
                Switch::new("system-enabled").checked(audio.system_enabled).on_change(on(main, |m, on: &bool, _, cx| {
                    m.config.audio.system_enabled = *on;
                    m.audio_changed(cx);
                })),
                cx,
            ))
    }

    fn record_tab(&self, cx: &mut Context<Self>) -> Div {
        let main = self.main.clone();
        let m = main.read(cx);
        let quality = m.config.output.record_quality;
        let codec = m.config.output.record_codec;
        let recording = m.stats.recording;
        let dir_state = self.record_dir.clone();
        let browse = Button::new("browse-dir").outline().small().label(tr("Elegir…", "Choose…")).on_click(cx.listener(
            move |_, _: &ClickEvent, window, cx| {
                let paths = cx.prompt_for_paths(PathPromptOptions {
                    files: false,
                    directories: true,
                    multiple: false,
                    prompt: Some(tr("Elegir carpeta", "Choose folder").into()),
                });
                let dir_state = dir_state.clone();
                cx.spawn_in(window, async move |this, cx| {
                    let Ok(Ok(Some(paths))) = paths.await else { return };
                    let Some(dir) = paths.into_iter().next().map(|p| p.to_string_lossy().to_string()) else { return };
                    this.update_in(cx, |this, window, cx| {
                        dir_state.update(cx, |s, cx| s.set_value(dir.clone(), window, cx));
                        this.main.update(cx, |m, cx| {
                            m.config.output.record_dir = dir;
                            m.settings_changed(cx);
                        });
                    })
                    .ok();
                })
                .detach();
            },
        ));
        let reveal = Button::new("reveal-dir").ghost().small().icon(IconName::FolderOpen).tooltip(tr("Abrir en Finder", "Open in Finder")).on_click(
            on(&main, |m, _: &ClickEvent, _, cx| cx.open_with_system(std::path::Path::new(&m.config.output.record_dir))),
        );
        let app: &App = cx;
        let codec_name = match codec {
            RecordCodec::Hevc => "HEVC",
            RecordCodec::H264 => "H.264",
        };
        let summary = match quality {
            RecordQuality::High => trf!(
                "Usa un codificador {codec_name} por hardware propio con calidad constante alta ({}×{} {} fps): texto y detalles nítidos sin depender del bitrate de emisión.",
                "Uses its own {codec_name} hardware encoder at high constant quality ({}×{} {} fps): sharp text and detail regardless of the stream bitrate.",
                m.config.video.width, m.config.video.height, m.config.video.fps,
            ),
            RecordQuality::Indistinguishable => trf!(
                "Usa un codificador {codec_name} por hardware propio con calidad casi sin pérdidas ({}×{} {} fps): máxima nitidez para edición y texto pequeño.",
                "Uses its own {codec_name} hardware encoder at near-lossless quality ({}×{} {} fps): maximum sharpness for editing and small text.",
                m.config.video.width, m.config.video.height, m.config.video.fps,
            ),
            RecordQuality::SameAsStream => tr(
                "La grabación reutiliza el vídeo ya codificado para el directo: no añade carga al codificador.",
                "The recording reuses the video already encoded for the stream: no extra encoder load.",
            )
            .into(),
        };
        v_flex()
            .when(recording, |el| {
                el.child(notice(
                    tr(
                        "Hay una grabación en curso: los cambios se aplicarán en la siguiente.",
                        "A recording is in progress: changes will apply to the next one.",
                    ),
                    app,
                ))
            })
            .child(field(
                tr("Carpeta de grabaciones", "Recordings folder"),
                None,
                h_flex().gap_2().child(Input::new(&self.record_dir).small()).child(browse).child(reveal),
                app,
            ))
            .child(field(
                tr("Calidad", "Quality"),
                Some(tr(
                    "Alta calidad graba con mayor nitidez y color fiel sin depender del bitrate de emisión.",
                    "High quality records sharper, with accurate color, regardless of the stream bitrate.",
                )),
                choice(
                    "record-quality",
                    &main,
                    RecordQuality::ALL.iter().map(|q| (q.label().to_string(), *q)).collect(),
                    quality,
                    false,
                    |m, v, cx| {
                        m.config.output.record_quality = v;
                        m.settings_changed(cx);
                    },
                ),
                app,
            ))
            .child(field(
                tr("Códec de grabación", "Recording codec"),
                Some(tr(
                    "HEVC da mejor nitidez en texto y archivos más ligeros. H.264 ofrece la máxima compatibilidad.",
                    "HEVC gives sharper text and smaller files. H.264 offers the widest compatibility.",
                )),
                choice(
                    "record-codec",
                    &main,
                    RecordCodec::ALL.iter().map(|c| (c.label().to_string(), *c)).collect(),
                    codec,
                    quality == RecordQuality::SameAsStream,
                    |m, v, cx| {
                        m.config.output.record_codec = v;
                        m.settings_changed(cx);
                    },
                ),
                app,
            ))
            .child(
                div()
                    .pt_2()
                    .text_xs()
                    .text_color(app.theme().muted_foreground)
                    .child(summary),
            )
    }

    fn mouse_tab(&self, cx: &mut Context<Self>) -> Div {
        let main = &self.main;
        let m = main.read(cx);
        let bindings = m.config.mouse_buttons.clone();
        let learning = m.mouse_learning;
        let scenes: Vec<(u64, String)> = m.config.scenes.iter().map(|s| (s.id, s.name.clone())).collect();
        let cx: &App = cx;
        let theme = cx.theme();
        let rows = bindings.iter().map(|binding| {
            let button = binding.button;
            let mut options: Vec<(String, (i64, MouseAction))> =
                mouse_actions(&scenes).into_iter().map(|(label, action)| (label, (button, action))).collect();
            if !options.iter().any(|(_, (_, a))| *a == binding.action) {
                options.push((tr("Escena borrada (no hace nada)", "Deleted scene (does nothing)").into(), (button, binding.action)));
            }
            h_flex()
                .gap_4()
                .py_1p5()
                .child(div().w(px(210.)).flex_none().text_sm().child(mouse_button_name(button)))
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_2()
                        .child(choice(("mouse-action", button as usize), main, options, (button, binding.action), false, |m, (b, a), cx| {
                            m.set_mouse_action(b, a, cx)
                        }))
                        .child(
                            Button::new(("mouse-remove", button as usize))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Delete)
                                .tooltip(tr("Quitar este botón", "Remove this button"))
                                .on_click(on(main, move |m, _: &ClickEvent, _, cx| m.remove_mouse_button(button, cx))),
                        ),
                )
        });
        let missing_permission = (learning || !bindings.is_empty()) && !::platform::input::has_permission();
        let language = m.config.ui.language;
        let languages = crate::i18n::Language::ALL.iter().map(|l| (l.label().to_string(), *l)).collect();
        v_flex()
            .child(
                h_flex()
                    .gap_4()
                    .pb_3()
                    .mb_3()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(div().w(px(210.)).flex_none().text_sm().child(tr("Idioma", "Language")))
                    .child(choice("language", main, languages, language, false, |m, l, cx| m.set_language(l, cx))),
            )
            .child(div().pb_1().text_sm().font_semibold().child(tr("Botones del ratón", "Mouse buttons")))
            .child(
                div().pb_2().text_xs().text_color(theme.muted_foreground).child(tr(
                    "Los botones extra del ratón (la rueda y los laterales; nunca el izquierdo ni el derecho) funcionan aunque estés en otra app, y allí dejan de hacer lo que hacían: por ejemplo, atrás y adelante en el navegador.",
                    "Extra mouse buttons (the wheel and side buttons; never left or right) work even while you're in another app, and stop doing what they did there: back and forward in the browser, for example.",
                )),
            )
            .when(missing_permission, |el| {
                el.child(notice(
                    tr(
                        "Falta el permiso de Accesibilidad: actívalo para Midulive en Ajustes del Sistema → Privacidad y seguridad → Accesibilidad.",
                        "Accessibility permission missing: turn it on for Midulive in System Settings → Privacy & Security → Accessibility.",
                    ),
                    cx,
                ))
            })
            .when(bindings.is_empty() && !learning, |el| {
                el.child(
                    div()
                        .py_1p5()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(tr("Todavía no hay botones asignados.", "No buttons assigned yet.")),
                )
            })
            .children(rows)
            .child(h_flex().pt_2().gap_3().map(|el| {
                if learning {
                    el.child(
                        div()
                            .text_sm()
                            .text_color(theme.primary)
                            .child(tr("Pulsa el botón del ratón que quieras asignar…", "Press the mouse button you want to assign…")),
                    )
                    .child(
                        Button::new("mouse-learn-cancel")
                            .outline()
                            .small()
                            .label(tr("Cancelar", "Cancel"))
                            .on_click(on(main, |m, _: &ClickEvent, _, cx| m.learn_mouse_button(false, cx))),
                    )
                } else {
                    el.child(
                        Button::new("mouse-learn")
                            .outline()
                            .small()
                            .icon(IconName::Plus)
                            .label(tr("Asignar botón", "Assign button"))
                            .on_click(on(main, |m, _: &ClickEvent, _, cx| m.learn_mouse_button(true, cx))),
                    )
                }
            }))
    }
}

/// Nombre de un botón del ratón por su `buttonNumber` de macOS.
fn mouse_button_name(button: i64) -> String {
    match button {
        2 => tr("Rueda (clic central)", "Wheel (middle click)").into(),
        3 => tr("Lateral trasero", "Back side button").into(),
        4 => tr("Lateral delantero", "Forward side button").into(),
        n => trf!("Botón {}", "Button {}", n + 1),
    }
}

/// Lo que puede hacer un botón del ratón. Emitir y grabar se quedan fuera: un
/// clic sin querer no debe cortar un directo.
fn mouse_actions(scenes: &[(u64, String)]) -> Vec<(String, MouseAction)> {
    let mut out = vec![
        (tr("Escena siguiente", "Next scene").to_string(), MouseAction::NextScene),
        (tr("Escena anterior", "Previous scene").into(), MouseAction::PreviousScene),
        (tr("Volver a la escena de antes", "Back to the last scene").into(), MouseAction::LastScene),
    ];
    out.extend(scenes.iter().map(|(id, name)| (trf!("Ir a «{name}»", "Go to “{name}”"), MouseAction::Scene(*id))));
    out.extend([
        (tr("Silenciar o activar el micrófono", "Mute or unmute the mic").into(), MouseAction::ToggleMic),
        (tr("Silenciar o activar el audio del sistema", "Mute or unmute system audio").into(), MouseAction::ToggleSystemAudio),
        (
            tr("Iniciar o pausar las cuentas atrás de la escena", "Start or pause the scene's countdowns").into(),
            MouseAction::ToggleCountdowns,
        ),
        (tr("Quitar el mensaje destacado del chat", "Clear the highlighted chat message").into(), MouseAction::ClearChatHighlight),
    ]);
    out
}

/// Veces que se ha construido el cuerpo de Ajustes en este hilo.
#[cfg(test)]
pub fn renders() -> usize {
    RENDERS.with(std::cell::Cell::get)
}

#[cfg(test)]
thread_local! {
    static RENDERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        RENDERS.with(|n| n.set(n.get() + 1));
        let body = match self.tab {
            0 => self.stream_tab(cx),
            1 => self.output_tab(cx),
            2 => self.video_tab(cx),
            3 => self.audio_tab(cx),
            4 => self.record_tab(cx),
            _ => self.mouse_tab(cx),
        };
        // Las pestañas las pinta el diálogo (ver `open_tab`): aquí sólo el cuerpo.
        div().size_full().child(v_flex().size_full().pr_2().overflow_y_scrollbar().child(body))
    }
}
