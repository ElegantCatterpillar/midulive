//! Panel lateral: el chat combinado
//! de Twitch y YouTube y la información del stream de Twitch.

use super::chat::{self, Chat};
use super::main_view::MainView;
use super::twitch::{Twitch, languages, lucide};
use super::youtube::YouTube;
use super::{AppIcon, palette};
use crate::config::Platform;
use crate::i18n::tr;
use crate::twitch::api;
use crate::twitch::chat::ChatStatus;
use crate::twitch::commands;
use crate::youtube::chat::Status as YtStatus;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Escape, IndentInline, Input, InputEvent, InputState, MoveDown, MoveUp, Position, Textarea, TextareaState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::message_scroller::MessageScroller;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Selectable as _, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

pub const PANEL_WIDTH: f32 = 340.;

/// Botón de la barra superior que muestra u oculta el panel.
pub fn toggle_button(selected: bool) -> Button {
    Button::new("toggle-chat-panel")
        .ghost()
        .small()
        .icon(AppIcon::MessageSquare.icon())
        .selected(selected)
        .tooltip(tr("Panel de chat e información del stream", "Chat and stream info panel"))
}

/// A qué chats se envía lo que se escribe (si están los dos conectados).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendTarget {
    All,
    Twitch,
    YouTube,
}

impl SendTarget {
    fn label(self) -> &'static str {
        match self {
            SendTarget::All => tr("Twitch y YouTube", "Twitch and YouTube"),
            SendTarget::Twitch => tr("Sólo Twitch", "Twitch only"),
            SendTarget::YouTube => tr("Sólo YouTube", "YouTube only"),
        }
    }
}

/// Textos de ejemplo de los campos: mensaje, título, categoría y etiquetas.
fn placeholders() -> [&'static str; 4] {
    [
        tr("Enviar un mensaje", "Send a message"),
        tr("Título del directo", "Stream title"),
        tr("Busca una categoría", "Search for a category"),
        tr("Español, programacion", "English, programming"),
    ]
}

/// Aviso de sesión caducada de cualquiera de los chats.
fn session_expired() -> &'static str {
    tr("Sesión caducada: vuelve a conectar en Ajustes → Emisión", "Session expired: reconnect in Settings → Stream")
}

pub struct LivePanel {
    main: Entity<MainView>,
    chat: Entity<Chat>,
    twitch: Entity<Twitch>,
    youtube: Entity<YouTube>,
    tab: usize,
    target: SendTarget,
    message: Entity<InputState>,
    title: Entity<InputState>,
    category: Entity<InputState>,
    tags: Entity<InputState>,
    language: String,
    /// Categoría elegida de la lista de resultados (la del canal al cargar).
    category_pick: Option<api::Category>,
    results: Vec<api::Category>,
    searching: bool,
    search_seq: u64,
    loaded_revision: u64,
    form_error: Option<String>,
    // Pestaña de YouTube: el directo activo del canal.
    yt_title: Entity<InputState>,
    yt_description: Entity<TextareaState>,
    yt_tags: Entity<InputState>,
    yt_category: String,
    yt_privacy: String,
    yt_loaded_revision: u64,
    yt_error: Option<String>,
    /// Sugerencia de comando seleccionada y si el usuario cerró la lista (Esc).
    suggestion_ix: usize,
    suggestions_dismissed: bool,
    /// Idioma de los textos de ejemplo de los campos (`true`: inglés). Se
    /// rehacen al pintar si ha cambiado.
    placeholders_english: bool,
    /// Veces que se ha construido (para comprobar qué se repinta).
    #[cfg(test)]
    renders: usize,
    _subs: Vec<Subscription>,
}

impl LivePanel {
    pub fn new(
        main: Entity<MainView>,
        chat: Entity<Chat>,
        twitch: Entity<Twitch>,
        youtube: Entity<YouTube>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let [message_hint, title_hint, category_hint, tags_hint] = placeholders();
        let message = cx.new(|cx| InputState::new(window, cx).placeholder(message_hint));
        let title = cx.new(|cx| InputState::new(window, cx).placeholder(title_hint));
        let category = cx.new(|cx| InputState::new(window, cx).placeholder(category_hint));
        let tags = cx.new(|cx| InputState::new(window, cx).placeholder(tags_hint));
        let yt_title = cx.new(|cx| InputState::new(window, cx));
        let yt_description = cx.new(|cx| TextareaState::new(window, cx));
        let yt_tags = cx.new(|cx| InputState::new(window, cx));
        let _subs = vec![
            cx.observe(&chat, |_, _, cx| cx.notify()),
            cx.observe_in(&youtube, window, |this: &mut Self, youtube, window, cx| {
                this.sync_youtube_form(&youtube, window, cx);
                cx.notify();
            }),
            cx.observe_in(&twitch, window, |this: &mut Self, twitch, window, cx| {
                this.sync_form(&twitch, window, cx);
                cx.notify();
            }),
            cx.subscribe_in(&message, window, |this: &mut Self, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::PressEnter { .. } => this.on_enter(window, cx),
                InputEvent::Change => {
                    this.suggestion_ix = 0;
                    this.suggestions_dismissed = false;
                    cx.notify();
                }
                _ => {}
            }),
            cx.subscribe_in(&category, window, |this: &mut Self, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::Change) {
                    this.category_changed(window, cx);
                }
            }),
            cx.subscribe_in(&title, window, |_, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe_in(&yt_title, window, |_, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            }),
        ];
        let mut this = Self {
            main,
            chat,
            twitch: twitch.clone(),
            youtube,
            tab: 0,
            target: SendTarget::All,
            message,
            title,
            category,
            tags,
            language: "es".into(),
            category_pick: None,
            results: Vec::new(),
            searching: false,
            search_seq: 0,
            loaded_revision: 0,
            form_error: None,
            yt_title,
            yt_description,
            yt_tags,
            yt_category: "20".into(),
            yt_privacy: "public".into(),
            yt_loaded_revision: 0,
            yt_error: None,
            suggestion_ix: 0,
            suggestions_dismissed: false,
            placeholders_english: crate::i18n::is_english(),
            #[cfg(test)]
            renders: 0,
            _subs,
        };
        this.sync_form(&twitch, window, cx);
        this
    }

    /// Rellena el formulario cuando llega información del canal nueva.
    fn sync_form(&mut self, twitch: &Entity<Twitch>, window: &mut Window, cx: &mut Context<Self>) {
        let t = twitch.read(cx);
        if t.channel_revision == self.loaded_revision {
            return;
        }
        self.loaded_revision = t.channel_revision;
        let Some(info) = t.channel.clone() else { return };
        self.title.update(cx, |s, cx| s.set_value(info.title.clone(), window, cx));
        self.category.update(cx, |s, cx| s.set_value(info.game_name.clone(), window, cx));
        self.tags.update(cx, |s, cx| s.set_value(info.tags.join(", "), window, cx));
        self.language = if info.broadcaster_language.is_empty() { "other".into() } else { info.broadcaster_language };
        self.category_pick =
            (!info.game_id.is_empty()).then(|| api::Category { id: info.game_id, name: info.game_name });
        self.results.clear();
        self.searching = false;
        self.form_error = None;
    }

    /// Pone los textos de ejemplo en el idioma actual si ha cambiado desde la última vez.
    fn sync_placeholders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let english = crate::i18n::is_english();
        if english == self.placeholders_english {
            return;
        }
        self.placeholders_english = english;
        let inputs = [&self.message, &self.title, &self.category, &self.tags];
        for (input, text) in inputs.into_iter().zip(placeholders()) {
            input.update(cx, |s, cx| s.set_placeholder(text, window, cx));
        }
    }

    /// (Twitch, YouTube): chats conectados a los que se puede escribir.
    fn available(&self, cx: &App) -> (bool, bool) {
        let t = self.twitch.read(cx);
        let y = self.youtube.read(cx);
        (t.user.is_some() && !t.expired, y.channel.is_some() && !y.expired)
    }

    /// (Twitch, YouTube): a dónde va el próximo mensaje según el selector.
    fn targets(&self, cx: &App) -> (bool, bool) {
        let (twitch, youtube) = self.available(cx);
        match self.target {
            SendTarget::All => (twitch, youtube),
            SendTarget::Twitch if twitch => (true, false),
            SendTarget::YouTube if youtube => (false, true),
            // El elegido ya no está conectado: se usa el que quede.
            _ => (twitch, youtube),
        }
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.message.read(cx).value().to_string();
        if text.trim().is_empty() {
            return;
        }
        let (to_twitch, to_youtube) = self.targets(cx);
        let command = text.trim_start().starts_with('/');
        let mut sent = false;
        if to_twitch {
            sent |= self.twitch.update(cx, |t, cx| t.send_chat(&text, cx));
        } else if command {
            self.chat.update(cx, |c, cx| c.push(chat::Line::Error(tr("Los comandos sólo funcionan en el chat de Twitch", "Commands only work in the Twitch chat").into()), cx));
        }
        if to_youtube && !command {
            sent |= self.youtube.update(cx, |y, cx| y.send_message(&text, cx));
        }
        if !to_twitch && !to_youtube {
            self.chat.update(cx, |c, cx| c.push(chat::Line::Error(tr("Conecta Twitch o YouTube para escribir en el chat", "Connect Twitch or YouTube to write in the chat").into()), cx));
        }
        if sent {
            self.message.update(cx, |s, cx| s.set_value("", window, cx));
        }
    }

    fn category_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.category.read(cx).value().trim().to_string();
        if self.category_pick.as_ref().is_some_and(|c| c.name == query) {
            return;
        }
        // Al escribir, la categoría anterior deja de estar elegida.
        self.category_pick = None;
        self.search_seq += 1;
        let seq = self.search_seq;
        self.searching = !query.is_empty();
        if query.is_empty() {
            self.results.clear();
            cx.notify();
            return;
        }
        let twitch = self.twitch.clone();
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(300)).await;
            let search = this
                .update(cx, |this, cx| {
                    if this.search_seq != seq {
                        return None;
                    }
                    twitch.read(cx).search_categories(query)
                })
                .ok()
                .flatten();
            let Some(search) = search else { return };
            let result = search.await;
            this.update(cx, |this, cx| {
                if this.search_seq != seq {
                    return;
                }
                this.searching = false;
                this.results = result.unwrap_or_else(|e| {
                    log::warn!("Búsqueda de categorías: {e:#}");
                    Vec::new()
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn pick(&mut self, category: api::Category, window: &mut Window, cx: &mut Context<Self>) {
        self.search_seq += 1;
        self.searching = false;
        self.results.clear();
        let name = category.name.clone();
        self.category_pick = Some(category);
        self.category.update(cx, |s, cx| s.set_value(name, window, cx));
        cx.notify();
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        match self.form_info(cx) {
            Ok(info) => {
                self.form_error = None;
                self.twitch.update(cx, |t, cx| t.save_channel(info, cx));
            }
            Err(error) => self.form_error = Some(error),
        }
        cx.notify();
    }

    fn form_info(&self, cx: &App) -> Result<api::ChannelInfo, String> {
        let title = self.title.read(cx).value().trim().to_string();
        if title.is_empty() {
            return Err(tr("El título no puede estar vacío", "The title can't be empty").into());
        }
        if title.chars().count() > 140 {
            return Err(tr("El título admite como máximo 140 caracteres", "The title can be at most 140 characters").into());
        }
        let category_text = self.category.read(cx).value().trim().to_string();
        let (game_id, game_name) = match &self.category_pick {
            Some(c) => (c.id.clone(), c.name.clone()),
            None if category_text.is_empty() => (String::new(), String::new()),
            None => return Err(tr("Elige la categoría de la lista de resultados", "Choose the category from the results list").into()),
        };
        let tags = api::parse_tags(&self.tags.read(cx).value())?;
        Ok(api::ChannelInfo { title, game_id, game_name, broadcaster_language: self.language.clone(), tags })
    }

    /// Rellena la pestaña de YouTube cuando llegan los datos del directo.
    fn sync_youtube_form(&mut self, youtube: &Entity<YouTube>, window: &mut Window, cx: &mut Context<Self>) {
        let y = youtube.read(cx);
        if y.video_revision == self.yt_loaded_revision {
            return;
        }
        self.yt_loaded_revision = y.video_revision;
        let Some(info) = y.video.clone() else { return };
        self.yt_title.update(cx, |s, cx| s.set_value(info.title.clone(), window, cx));
        self.yt_description.update(cx, |s, cx| s.set_value(info.description.clone(), window, cx));
        self.yt_tags.update(cx, |s, cx| s.set_value(info.tags.join(", "), window, cx));
        self.yt_category = info.category_id;
        self.yt_privacy = info.privacy;
        self.yt_error = None;
    }

    fn save_youtube(&mut self, cx: &mut Context<Self>) {
        match self.youtube_form(cx) {
            Ok(info) => {
                self.yt_error = None;
                self.youtube.update(cx, |y, cx| y.save_video(info, cx));
            }
            Err(error) => self.yt_error = Some(error),
        }
        cx.notify();
    }

    /// Los datos del directo con lo escrito en el formulario.
    fn youtube_form(&self, cx: &App) -> Result<crate::youtube::api::VideoInfo, String> {
        let mut info = self.youtube.read(cx).video.clone().ok_or_else(|| {
            tr("Carga primero el directo activo", "Load the active stream first").to_string()
        })?;
        let title = self.yt_title.read(cx).value().trim().to_string();
        let description = self.yt_description.read(cx).value().to_string();
        if title.is_empty() {
            return Err(tr("El título no puede estar vacío", "The title can't be empty").into());
        }
        if title.chars().count() > 100 {
            return Err(tr("El título admite como máximo 100 caracteres", "The title can be at most 100 characters").into());
        }
        if description.len() > 5000 {
            return Err(tr("La descripción admite como máximo 5000 bytes", "The description can be at most 5000 bytes").into());
        }
        if [&title, &description].iter().any(|t| t.contains(['<', '>'])) {
            return Err(tr("YouTube no admite los caracteres < y > en el título ni en la descripción", "YouTube doesn't allow < or > in the title or description").into());
        }
        info.title = title;
        info.description = description;
        info.tags = crate::youtube::api::parse_tags(&self.yt_tags.read(cx).value())?;
        info.category_id = self.yt_category.clone();
        info.privacy = self.yt_privacy.clone();
        Ok(info)
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.main.update(cx, |m, cx| {
            m.config.ui.twitch_panel = false;
            m.settings_changed(cx);
        });
    }
}

impl LivePanel {
    /// Avisos de estado de cada chat (conectando, desconectado, sesión caducada…).
    fn chat_statuses(&self, cx: &App) -> Vec<(Platform, String, Hsla)> {
        let muted = cx.theme().muted_foreground;
        let mut statuses = Vec::new();
        let t = self.twitch.read(cx);
        if t.user.is_some() {
            match &t.chat_status {
                _ if t.expired => statuses.push((Platform::Twitch, session_expired().into(), palette::warn())),
                ChatStatus::Connected => {}
                ChatStatus::Connecting => {
                    statuses.push((Platform::Twitch, tr("Conectando al chat…", "Connecting to chat…").into(), muted))
                }
                ChatStatus::Disconnected(error) => statuses.push((
                    Platform::Twitch,
                    trf!("Chat desconectado, reintentando… ({error})", "Chat disconnected, retrying… ({error})"),
                    palette::warn(),
                )),
            }
        }
        let y = self.youtube.read(cx);
        if y.channel.is_some() {
            match &y.status {
                _ if y.expired => statuses.push((Platform::YouTube, session_expired().into(), palette::warn())),
                YtStatus::Live { .. } | YtStatus::Waiting => {}
                YtStatus::Error(error) => statuses.push((Platform::YouTube, error.clone(), palette::warn())),
            }
        }
        statuses
    }

    fn chat_tab(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let statuses = self.chat_statuses(cx);
        let c = self.chat.read(cx);
        let empty = c.lines().is_empty();
        // Los avisos del moderador cuya línea no se ve entera se fijan encima del chat. Se decide
        // al colocar la lista, en el mismo frame: `alert_rows` apunta dónde ha quedado cada línea.
        let alert_rows: Rc<RefCell<HashMap<u64, Bounds<Pixels>>>> = Rc::default();
        let alerts: Vec<(u64, AnyElement)> = c
            .alerts()
            .iter()
            .map(|(key, message)| (*key, chat::pinned_alert(c, *key, message, self.chat.downgrade(), cx)))
            .collect();
        let rows = alert_rows.clone();
        let scroller_state = c.scroller.clone();
        let (twitch_ok, youtube_ok) = self.available(cx);
        let writable = (twitch_ok && self.twitch.read(cx).chat_status == ChatStatus::Connected)
            || (youtube_ok && self.youtube.read(cx).is_live());
        let (weak_chat, weak_twitch) = (self.chat.downgrade(), self.twitch.downgrade());
        let scroller = MessageScroller::new("live-chat", scroller_state, move |ix, _, cx| {
            let (Some(chat), Some(twitch)) = (weak_chat.upgrade(), weak_twitch.upgrade()) else {
                return div().into_any_element();
            };
            let c = chat.read(cx);
            let Some(line) = c.lines().get(ix) else { return div().into_any_element() };
            let row = chat::chat_line(c, line, twitch.read(cx), chat.downgrade(), cx);
            let key = line.key;
            if !c.alerts().iter().any(|(alert, _)| *alert == key) {
                return row;
            }
            let rows = rows.clone();
            let note_bounds = canvas(move |bounds, _, _| _ = rows.borrow_mut().insert(key, bounds), |_, _, _, _| {});
            div().relative().child(row).child(note_bounds.absolute().top_0().left_0().size_full()).into_any_element()
        })
        .with_jump_button_label(tr("Ir a lo último", "Jump to latest"))
        .with_row_style(StyleRefinement::default().px_2().pb(px(2.)))
        .size_full();
        let send = Button::new("chat-send")
            .primary()
            .icon(AppIcon::Send.icon())
            .tooltip(tr("Enviar (Intro)", "Send (Return)"))
            .disabled(!writable)
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.send(window, cx)));
        v_flex()
            .flex_1()
            .min_h_0()
            .children(statuses.into_iter().map(|(platform, text, color)| {
                h_flex()
                    .flex_none()
                    .gap_1p5()
                    .px_3()
                    .py_1()
                    .text_xs()
                    .text_color(color)
                    .child(super::platform_logo_sized(platform, 12., theme.muted_foreground))
                    .child(div().flex_1().min_w_0().truncate().child(text))
            }))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    // Si el panel es muy bajo, el aviso de chat vacío no se sale por debajo.
                    .overflow_hidden()
                    .debug_selector(|| "chat-messages".into())
                    .child(scroller)
                    .when(empty, |el| {
                        el.child(
                            // Sin `top_0`/`left_0` el bloque absoluto queda en su posición
                            // estática, debajo del scroller: fuera del panel, encima del dock.
                            v_flex()
                                .absolute()
                                .top_0()
                                .left_0()
                                .size_full()
                                .debug_selector(|| "chat-empty".into())
                                .items_center()
                                .justify_center()
                                .gap_1()
                                .text_color(theme.muted_foreground)
                                .child(AppIcon::MessageSquare.icon().with_size(px(24.)))
                                .child(div().text_sm().child(tr("Bienvenido al chat", "Welcome to the chat")))
                                .child(
                                    div()
                                        .text_xs()
                                        .child(tr(
                                            "Haz clic en un mensaje para mostrarlo en el directo",
                                            "Click a message to show it on stream",
                                        )),
                                ),
                        )
                    })
                    .child(
                        canvas(
                            move |area, window, cx| {
                                let rows = alert_rows.borrow();
                                let mut top = area.top();
                                let mut pinned = Vec::new();
                                for (key, mut alert) in alerts {
                                    let seen = |row: &Bounds<Pixels>| row.top() >= top - px(1.) && row.bottom() <= area.bottom() + px(1.);
                                    if rows.get(&key).is_some_and(seen) {
                                        continue;
                                    }
                                    let space = size(AvailableSpace::Definite(area.size.width), AvailableSpace::MinContent);
                                    let height = alert.layout_as_root(space, window, cx).height;
                                    alert.prepaint_at(point(area.left(), top), window, cx);
                                    top += height;
                                    pinned.push(alert);
                                }
                                pinned
                            },
                            |_, pinned, window, cx| {
                                for mut alert in pinned {
                                    alert.paint(window, cx);
                                }
                            },
                        )
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full(),
                    ),
            )
            .child(
                h_flex()
                    .flex_none()
                    .gap_2()
                    .p_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .relative()
                    .when_some(self.target_selector(cx), |el, selector| el.child(selector))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| this.move_suggestion(-1, cx)))
                            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| this.move_suggestion(1, cx)))
                            .capture_action(cx.listener(|this, _: &IndentInline, window, cx| {
                                if let Some(command) = this.selected_suggestion(cx) {
                                    this.complete(command, window, cx);
                                    cx.stop_propagation();
                                }
                            }))
                            .capture_action(cx.listener(|this, _: &Escape, _, cx| {
                                if !this.suggestions(cx).is_empty() {
                                    this.suggestions_dismissed = true;
                                    cx.stop_propagation();
                                    cx.notify();
                                }
                            }))
                            .child(Input::new(&self.message).disabled(!writable)),
                    )
                    .child(send)
                    .when_some(self.command_popup(cx), |el, popup| el.child(popup)),
            )
    }

    /// Selector de destino del mensaje, sólo con Twitch y YouTube conectados a la vez.
    fn target_selector(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (twitch, youtube) = self.available(cx);
        if !(twitch && youtube) {
            return None;
        }
        let muted = cx.theme().muted_foreground;
        let logos = h_flex()
            .gap_0p5()
            .when(self.target != SendTarget::YouTube, |el| el.child(super::platform_logo_sized(Platform::Twitch, 14., muted)))
            .when(self.target != SendTarget::Twitch, |el| el.child(super::platform_logo_sized(Platform::YouTube, 14., muted)));
        let weak = cx.entity().downgrade();
        let current = self.target;
        Some(
            Button::new("chat-target")
                .ghost()
                .small()
                .child(logos)
                .tooltip(trf!("Enviar a: {}", "Send to: {}", current.label()))
                .dropdown_menu(move |mut menu, _, _| {
                    for target in [SendTarget::All, SendTarget::Twitch, SendTarget::YouTube] {
                        let weak = weak.clone();
                        menu = menu.item(PopupMenuItem::new(target.label()).checked(target == current).on_click(move |_, _, cx| {
                            weak.update(cx, |this, cx| {
                                this.target = target;
                                cx.notify();
                            })
                            .ok();
                        }));
                    }
                    menu
                })
                .into_any_element(),
        )
    }

    /// Comandos que encajan con lo escrito (vacío si no se está escribiendo uno).
    fn suggestions(&self, cx: &App) -> Vec<&'static commands::CommandInfo> {
        if self.suggestions_dismissed {
            return Vec::new();
        }
        commands::suggestions(&self.message.read(cx).value())
    }

    fn selected_suggestion(&self, cx: &App) -> Option<&'static commands::CommandInfo> {
        let suggestions = self.suggestions(cx);
        suggestions.get(self.suggestion_ix.min(suggestions.len().saturating_sub(1))).copied()
    }

    fn move_suggestion(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.suggestions(cx).len();
        if count == 0 {
            return;
        }
        let ix = self.suggestion_ix.min(count - 1) as isize + delta;
        self.suggestion_ix = ix.rem_euclid(count as isize) as usize;
        cx.stop_propagation();
        cx.notify();
    }

    /// Escribe «/comando » en el campo, con el cursor al final.
    fn complete(&mut self, command: &commands::CommandInfo, window: &mut Window, cx: &mut Context<Self>) {
        let text = format!("/{} ", command.name);
        let end = text.len() as u32;
        self.message.update(cx, |s, cx| {
            s.set_value(text, window, cx);
            s.set_cursor_position(Position::new(0, end), window, cx);
        });
        self.suggestion_ix = 0;
        cx.notify();
    }

    /// Intro: si hay sugerencias, completa el comando; si ya está completo y
    /// no necesita argumentos, lo ejecuta.
    fn on_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(command) = self.selected_suggestion(cx) {
            let typed = self.message.read(cx).value().trim().to_lowercase();
            let exact = typed == format!("/{}", command.name);
            if !exact || command.args.starts_with('<') {
                self.complete(command, window, cx);
                return;
            }
        }
        self.send(window, cx);
    }

    /// Lista de comandos sobre el campo de mensaje, o la ayuda del comando que se está escribiendo.
    fn command_popup(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme().clone();
        let suggestions = self.suggestions(cx);
        let popup = || {
            v_flex()
                .absolute()
                .bottom_full()
                .left_2()
                .right_2()
                .mb_1()
                .p_1()
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.border)
                .bg(theme.popover)
                .shadow_lg()
        };
        if suggestions.is_empty() {
            // Ya escrito el comando: recuerda sus argumentos.
            let text = self.message.read(cx).value();
            let name = text.strip_prefix('/')?.split_whitespace().next()?.to_lowercase();
            let command = commands::COMMANDS.iter().find(|c| c.name == name && !c.args.is_empty())?;
            return Some(
                popup()
                    .px_2()
                    .child(
                        h_flex()
                            .gap_1()
                            .text_xs()
                            .child(div().font_semibold().child(format!("/{}", command.name)))
                            .child(div().text_color(theme.muted_foreground).child(command.args)),
                    )
                    .into_any_element(),
            );
        }
        // Ventana de 8 sugerencias que contiene la seleccionada.
        const VISIBLE: usize = 8;
        let selected = self.suggestion_ix.min(suggestions.len() - 1);
        let first = selected.saturating_sub(VISIBLE - 1);
        let rows = suggestions.iter().enumerate().skip(first).take(VISIBLE).map(|(ix, command)| {
            let command: &'static commands::CommandInfo = command;
            v_flex()
                .id(("twitch-command", ix))
                .px_2()
                .py_1()
                .rounded(theme.radius)
                .cursor_pointer()
                .when(ix == selected, |el| el.bg(palette::row_selected()))
                .hover(|s| s.bg(palette::row_hover()))
                .child(
                    h_flex()
                        .gap_1()
                        .text_sm()
                        .child(div().font_semibold().child(format!("/{}", command.name)))
                        .child(div().text_xs().text_color(theme.muted_foreground).child(command.args)),
                )
                .child(div().text_xs().text_color(theme.muted_foreground).child(command.help))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.complete(command, window, cx);
                    this.message.update(cx, |s, cx| s.focus(window, cx));
                }))
        });
        Some(
            popup()
                .children(rows)
                .child(
                    div()
                        .px_2()
                        .pt_1()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(tr(
                            "↑↓ elegir · Tab o Intro completar · Esc cerrar",
                            "↑↓ select · Tab or Return complete · Esc close",
                        )),
                )
                .into_any_element(),
        )
    }

    fn youtube_tab(&self, cx: &mut Context<Self>) -> Div {
        use crate::youtube::api::{CATEGORIES, PRIVACIES};
        let y = self.youtube.read(cx);
        let busy = y.video_busy;
        let loaded = y.video.is_some();
        let error = self.yt_error.clone().or_else(|| y.video_error.clone());
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let label = |text: &'static str| div().text_xs().font_semibold().text_color(muted).child(text);
        let title_len = self.yt_title.read(cx).value().chars().count();
        let choice = |id: &'static str, items: Vec<(String, &'static str)>, current: String, set: fn(&mut Self, String)| {
            let shown = items.iter().find(|(v, _)| *v == current).map(|(_, n)| *n).unwrap_or("—");
            let weak = cx.entity().downgrade();
            Button::new(id).outline().small().label(shown).dropdown_caret(true).dropdown_menu(move |mut menu, _, _| {
                for (value, name) in items.iter().cloned() {
                    let weak = weak.clone();
                    let checked = value == current;
                    menu = menu.item(PopupMenuItem::new(name).checked(checked).on_click(move |_, _, cx| {
                        weak.update(cx, |this, cx| {
                            set(this, value.clone());
                            cx.notify();
                        })
                        .ok();
                    }));
                }
                menu
            })
        };
        let categories = CATEGORIES.iter().map(|(id, es, en)| (id.to_string(), tr(es, en))).collect();
        let privacies = PRIVACIES.iter().map(|(id, es, en)| (id.to_string(), tr(es, en))).collect();
        let category = choice("yt-category", categories, self.yt_category.clone(), |this, v| this.yt_category = v);
        let privacy = choice("yt-privacy", privacies, self.yt_privacy.clone(), |this, v| this.yt_privacy = v);
        let hint = (!loaded && error.is_none() && !busy)
            .then(|| tr("Pulsa recargar para leer el directo activo.", "Press reload to read the active stream."));
        let body = v_flex()
            .gap_4()
            .p_3()
            .when_some(hint, |el, text| el.child(div().text_xs().text_color(muted).child(text)))
            .child(
                v_flex()
                    .gap_1p5()
                    .child(h_flex().justify_between().child(label(tr("TÍTULO", "TITLE"))).child(
                        div().text_xs().text_color(if title_len > 100 { palette::live() } else { muted }).child(format!("{title_len}/100")),
                    ))
                    .child(Input::new(&self.yt_title).small()),
            )
            .child(v_flex().gap_1p5().child(label(tr("DESCRIPCIÓN", "DESCRIPTION"))).child(Textarea::new(&self.yt_description).small()))
            .child(v_flex().gap_1p5().child(label(tr("CATEGORÍA", "CATEGORY"))).child(h_flex().child(category)))
            .child(
                v_flex()
                    .gap_1p5()
                    .child(label(tr("ETIQUETAS", "TAGS")))
                    .child(Input::new(&self.yt_tags).small())
                    .child(div().text_xs().text_color(muted).child(tr("Separadas por comas.", "Comma-separated."))),
            )
            .child(v_flex().gap_1p5().child(label(tr("VISIBILIDAD", "VISIBILITY"))).child(h_flex().child(privacy)))
            .when_some(error, |el, error| {
                el.child(
                    div()
                        .px_3()
                        .py_2()
                        .rounded(theme.radius)
                        .bg(palette::live().opacity(0.12))
                        .text_color(palette::live())
                        .text_xs()
                        .child(error),
                )
            });
        v_flex()
            .flex_1()
            .min_h_0()
            .child(div().flex_1().min_h_0().child(v_flex().size_full().overflow_y_scrollbar().child(body)))
            .child(
                h_flex()
                    .flex_none()
                    .gap_2()
                    .p_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        Button::new("yt-reload")
                            .ghost()
                            .small()
                            .icon(lucide("refresh-cw"))
                            .tooltip(tr("Volver a cargar desde YouTube", "Reload from YouTube"))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.youtube.update(cx, |y, cx| y.load_video(cx));
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("yt-save")
                            .primary()
                            .small()
                            .label(tr("Actualizar", "Update"))
                            .loading(busy)
                            .disabled(busy || !loaded)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.save_youtube(cx))),
                    ),
            )
    }

    fn info_tab(&self, cx: &mut Context<Self>) -> Div {
        let t = self.twitch.read(cx);
        let busy = t.channel_busy;
        let error = self.form_error.clone().or_else(|| t.channel_error.clone());
        let loaded = t.channel.is_some();
        let notification_url = t.user.as_ref().map(|u| u.edit_stream_info_url());
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let label = |text: &'static str| div().text_xs().font_semibold().text_color(muted).child(text);
        let title_len = self.title.read(cx).value().chars().count();

        let mut languages: Vec<(String, String)> =
            languages().iter().map(|(code, name)| (code.to_string(), name.to_string())).collect();
        if !languages.iter().any(|(code, _)| *code == self.language) {
            languages.push((self.language.clone(), self.language.to_uppercase()));
        }
        let current = languages.iter().find(|(code, _)| *code == self.language).map(|(_, n)| n.clone()).unwrap_or_default();
        let weak = cx.entity().downgrade();
        let selected = self.language.clone();
        let language = Button::new("twitch-language").outline().small().label(current).dropdown_caret(true).dropdown_menu(
            move |mut menu, _, _| {
                for (code, name) in languages.iter().cloned() {
                    let weak = weak.clone();
                    let checked = code == selected;
                    menu = menu.item(PopupMenuItem::new(name).checked(checked).on_click(move |_, _, cx| {
                        weak.update(cx, |this, cx| {
                            this.language = code.clone();
                            cx.notify();
                        })
                        .ok();
                    }));
                }
                menu
            },
        );

        let results = self.results.iter().enumerate().map(|(ix, category)| {
            let category = category.clone();
            div()
                .id(("twitch-category", ix))
                .px_2()
                .py_1p5()
                .rounded(theme.radius)
                .text_sm()
                .cursor_pointer()
                .hover(|s| s.bg(palette::row_hover()))
                .child(category.name.clone())
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| this.pick(category.clone(), window, cx)))
        });
        let no_results = !self.searching && self.results.is_empty() && self.category_pick.is_none() && {
            !self.category.read(cx).value().trim().is_empty()
        };
        let body = v_flex()
            .gap_4()
            .p_3()
            .child(
                v_flex()
                    .gap_1p5()
                    .child(h_flex().justify_between().child(label(tr("TÍTULO", "TITLE"))).child(
                        div().text_xs().text_color(if title_len > 140 { palette::live() } else { muted }).child(format!("{title_len}/140")),
                    ))
                    .child(Input::new(&self.title).small()),
            )
            .child(
                v_flex()
                    .gap_1p5()
                    .child(label(tr("CATEGORÍA", "CATEGORY")))
                    .child(Input::new(&self.category).small().prefix(lucide("search").small().text_color(muted)))
                    .when(self.searching, |el| el.child(div().text_xs().text_color(muted).child(tr("Buscando…", "Searching…"))))
                    .when(no_results, |el| el.child(div().text_xs().text_color(muted).child(tr("Sin resultados", "No results"))))
                    .when(!self.results.is_empty(), |el| {
                        el.child(
                            v_flex()
                                .p_1()
                                .rounded(theme.radius)
                                .border_1()
                                .border_color(theme.border)
                                .bg(theme.popover)
                                .children(results),
                        )
                    }),
            )
            .child(
                v_flex()
                    .gap_1p5()
                    .child(label(tr("ETIQUETAS", "TAGS")))
                    .child(Input::new(&self.tags).small())
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(tr(
                                "Separadas por comas. Hasta 10, sólo letras y números (máx. 25 caracteres).",
                                "Comma-separated. Up to 10, letters and numbers only (max. 25 characters).",
                            )),
                    ),
            )
            .child(v_flex().gap_1p5().child(label(tr("IDIOMA", "LANGUAGE"))).child(h_flex().child(language)))
            .when_some(notification_url, |el, url| {
                el.child(
                    v_flex()
                        .gap_1p5()
                        .child(label(tr("NOTIFICACIÓN DE DIRECTO", "GO LIVE NOTIFICATION")))
                        .child(div().text_xs().text_color(muted).child(tr(
                            "Twitch no deja cambiarla desde aplicaciones externas: se edita en su panel, junto al resto de la información.",
                            "Twitch doesn't let external apps change it: edit it in its dashboard, along with the rest of the info.",
                        )))
                        .child(
                            h_flex().child(
                                Button::new("twitch-notification")
                                    .outline()
                                    .small()
                                    .icon(lucide("external-link"))
                                    .label(tr("Editar en Twitch", "Edit on Twitch"))
                                    .on_click(move |_, _, cx| cx.open_url(&url)),
                            ),
                        ),
                )
            })
            .when_some(error, |el, error| {
                el.child(
                    div()
                        .px_3()
                        .py_2()
                        .rounded(theme.radius)
                        .bg(palette::live().opacity(0.12))
                        .text_color(palette::live())
                        .text_xs()
                        .child(error),
                )
            });
        v_flex()
            .flex_1()
            .min_h_0()
            .child(div().flex_1().min_h_0().child(v_flex().size_full().overflow_y_scrollbar().child(body)))
            .child(
                h_flex()
                    .flex_none()
                    .gap_2()
                    .p_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        Button::new("twitch-reload")
                            .ghost()
                            .small()
                            .icon(lucide("refresh-cw"))
                            .tooltip(tr("Volver a cargar desde Twitch", "Reload from Twitch"))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.twitch.update(cx, |t, cx| t.load_channel(cx));
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("twitch-save")
                            .primary()
                            .small()
                            .label(tr("Actualizar", "Update"))
                            .loading(busy)
                            .disabled(busy || !loaded)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.save(cx))),
                    ),
            )
    }
}

#[derive(Clone, Copy, PartialEq)]
enum PanelTab {
    Chat,
    Twitch,
    YouTube,
}

impl Render for LivePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        {
            self.renders += 1;
        }
        self.sync_placeholders(window, cx);
        let theme = cx.theme().clone();
        let (twitch_on, youtube_on) = (self.twitch.read(cx).user.is_some(), self.youtube.read(cx).channel.is_some());
        let dot = |ok: bool, expired: bool| if expired { palette::warn() } else if ok { palette::ok() } else { theme.muted_foreground };
        let t = self.twitch.read(cx);
        let twitch_dot = dot(t.chat_status == ChatStatus::Connected, t.expired);
        let y = self.youtube.read(cx);
        let youtube_dot = dot(y.is_live(), y.expired);
        let platform = |platform: Platform, color: Hsla| {
            h_flex()
                .gap_1()
                .child(super::platform_logo_sized(platform, 16., theme.muted_foreground))
                .child(div().size(px(6.)).rounded_full().bg(color))
        };
        let header = h_flex()
            .flex_none()
            .h(px(36.))
            .pl_3()
            .pr_1()
            .gap_3()
            .border_b_1()
            .border_color(theme.border)
            .child(div().flex_1().min_w_0().text_sm().font_semibold().child("Chat"))
            .when(twitch_on, |el| el.child(platform(Platform::Twitch, twitch_dot)))
            .when(youtube_on, |el| el.child(platform(Platform::YouTube, youtube_dot)))
            .child(
                Button::new("chat-panel-close")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Close)
                    .tooltip(tr("Ocultar el panel", "Hide the panel"))
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.close(cx))),
            );
        // Pestañas: el chat siempre; la información del stream de Twitch y la de YouTube, si hay cuenta.
        let mut kinds = vec![PanelTab::Chat];
        if twitch_on {
            kinds.push(PanelTab::Twitch);
        }
        if youtube_on {
            kinds.push(PanelTab::YouTube);
        }
        self.tab = self.tab.min(kinds.len() - 1);
        let labels: Vec<&'static str> = kinds
            .iter()
            .map(|k| match k {
                PanelTab::Chat => "Chat",
                PanelTab::Twitch => tr("Información del stream", "Stream info"),
                PanelTab::YouTube => "YouTube",
            })
            .collect();
        let tab_kinds = kinds.clone();
        let tabs = TabBar::new("chat-panel-tabs")
            .underline()
            .small()
            .px_2()
            .selected_index(self.tab)
            .children(labels.iter().map(|label| Tab::new().label(*label)))
            .on_click(cx.listener(move |this, ix: &usize, _, cx| {
                this.tab = *ix;
                // Al abrir la de YouTube se leen los datos del directo si aún no están.
                if tab_kinds.get(*ix) == Some(&PanelTab::YouTube) {
                    this.youtube.update(cx, |y, cx| {
                        if y.video.is_none() && !y.video_busy {
                            y.load_video(cx);
                        }
                    });
                }
                cx.notify();
            }));
        let body = match kinds[self.tab] {
            PanelTab::Chat => self.chat_tab(cx),
            PanelTab::Twitch => self.info_tab(cx),
            PanelTab::YouTube => self.youtube_tab(cx),
        };
        v_flex()
            .w(px(PANEL_WIDTH))
            .flex_none()
            .h_full()
            .min_h_0()
            .bg(palette::panel())
            .border_l_1()
            .border_color(cx.theme().border)
            .child(header)
            .child(div().flex_none().child(tabs))
            .child(body)
    }
}

#[cfg(test)]
impl LivePanel {
    pub fn set_tab(&mut self, tab: usize, cx: &mut Context<Self>) {
        self.tab = tab;
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // `gpui_kit::*` también exporta un `test`: el atributo que genera `gpui_kit::test` debe ser el de Rust.
    use crate::config::{Config, SourceKind, TwitchAccount, YouTubeAccount};
    use crate::ui::chat::Line;
    use crate::ui::main_view::Shell;
    use crate::ui::settings;
    use core::prelude::v1::test;
    use gpui_kit::component::WindowExt as _;

    fn frame(window: &mut Window, cx: &mut App) {
        window.refresh();
        let _ = window.draw(cx);
    }

    fn config_with_accounts() -> Config {
        let dir = std::env::temp_dir().join(format!("midulive-chat-test-{}", std::process::id()));
        crate::config::use_test_dir(dir);
        let mut config = Config::default();
        config.audio.mic_enabled = false;
        config.audio.system_enabled = false;
        config.ui.twitch_panel = true;
        config.twitch = Some(TwitchAccount {
            user_id: "1".into(),
            login: "midudev".into(),
            display_name: "midudev".into(),
            access_token: "a".into(),
            refresh_token: "r".into(),
        });
        config.youtube = Some(YouTubeAccount {
            channel_id: "UC1".into(),
            title: "midudev".into(),
            access_token: "a".into(),
            refresh_token: "r".into(),
        });
        config
    }

    /// El panel está cacheado: los frames del preview (30-60 por segundo) no lo
    /// reconstruyen, pero un mensaje nuevo sí se ve.
    #[gpui_kit::test]
    fn chat_panel_is_rebuilt_only_when_it_changes(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let config = config_with_accounts();
        let (handle, shell) = cx
            .update(|cx| {
                gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                    cx.new(|cx| Shell::new(config, window, cx))
                })
            })
            .expect("open window");
        let draw = |cx: &mut TestAppContext| {
            cx.update_window(handle, |_, window, cx| {
                let _ = window.draw(cx);
            })
            .unwrap()
        };
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
        draw(cx);
        let (main, panel) = shell.read_with(cx, |s, _| (s.main().clone(), s.chat_panel().cloned()));
        let panel = panel.expect("el panel se muestra con una cuenta conectada");
        let chat = main.read_with(cx, |m, _| m.chat.clone());
        let renders = |cx: &mut TestAppContext| panel.read_with(cx, |p, _| p.renders);
        let start = renders(cx);
        for _ in 0..3 {
            shell.update(cx, |s, cx| s.notify_preview(cx));
            draw(cx);
        }
        assert_eq!(renders(cx), start, "los frames del preview no reconstruyen el chat");
        chat.update(cx, |c, cx| c.push(chat::Line::Notice("Hola desde el test".into()), cx));
        draw(cx);
        assert_eq!(renders(cx), start + 1, "un mensaje nuevo repinta el chat");
        main.update(cx, |m, _| m.engine.shutdown());
    }

    #[gpui_kit::test]
    #[cfg_attr(not(debug_assertions), ignore = "los selectores de depuración sólo existen en debug")]
    fn empty_chat_notice_stays_inside_the_panel(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let config = config_with_accounts();
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(0.), px(0.)),
                size: size(px(1320.), px(860.)),
            })),
            ..WindowOptions::default()
        };
        let (handle, shell) = cx
            .update(|cx| gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| Shell::new(config, window, cx))))
            .expect("open window");
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
        let main = shell.read_with(cx, |s, _| s.main().clone());
        let mut cx = VisualTestContext::from_window(handle, cx);
        let area = cx.debug_bounds("chat-messages").expect("zona de mensajes del chat");
        let notice = cx.debug_bounds("chat-empty").expect("aviso de chat vacío");
        // Antes quedaba justo debajo de la zona de mensajes, pintado encima del dock.
        assert_eq!(notice, area, "el aviso ocupa la zona de mensajes: {notice:?} vs {area:?}");
        main.update(&mut cx, |m, _| m.engine.shutdown());
    }

    #[gpui_kit::test]
    fn clicking_anywhere_on_a_message_toggles_it_on_stream(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let config = config_with_accounts();
        let (handle, shell) = cx
            .update(|cx| {
                gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                    cx.new(|cx| Shell::new(config, window, cx))
                })
            })
            .expect("open window");
        let main = shell.read_with(cx, |s, _| s.main().clone());
        let (twitch, chat) = main.read_with(cx, |m, _| (m.twitch.clone(), m.chat.clone()));
        twitch.update(cx, |t, cx| t.fake_session(cx));
        let key = chat.read_with(cx, |c, _| c.lines()[1].key);
        chat.update(cx, |c, cx| c.toggle_on_stream(key, cx));
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
        let mut cx = VisualTestContext::from_window(handle, cx);
        let line = cx.debug_bounds("chat-line-on-stream").expect("línea en el directo");
        let icon = cx.debug_bounds("chat-on-stream-icon").expect("icono de la línea");
        assert_eq!(icon.size.height, line.size.height, "la caja del icono ocupa la altura de la línea");
        assert!(icon.right() <= line.right() && icon.top() >= line.top(), "{icon:?} dentro de {line:?}");
        // Sobre el logo, el texto o el icono: cada clic lo quita o lo vuelve a poner.
        let y = line.center().y;
        for (x, shown) in [(line.left() + px(6.), false), (line.center().x, true), (icon.center().x, false)] {
            cx.simulate_click(point(x, y), Modifiers::default());
            assert_eq!(chat.read_with(&cx, |c, _| c.on_stream == Some(key)), shown, "clic en x = {x:?}");
        }
        // Un enlace se abre sin poner el mensaje en el directo, y no se sale de la fila.
        chat.update(&mut cx, |c, cx| {
            let chat::Line::Message(message) = &c.lines()[1].line else { unreachable!() };
            let mut message = message.clone();
            message.text = format!("mira esto tan largo que se parte en varias líneas https://midu.dev/{} y fin", "a".repeat(120));
            c.push(chat::Line::Message(message), cx);
        });
        cx.run_until_parked();
        let link = cx.debug_bounds("chat-link").expect("enlace del mensaje");
        assert!(link.left() >= line.left() && link.right() <= line.right(), "{link:?} dentro de {line:?}");
        assert!(link.size.height > px(30.), "un enlace largo se parte: {link:?}");
        cx.simulate_click(link.center(), Modifiers::default());
        assert!(cx.opened_url().is_some_and(|url| url.starts_with("https://midu.dev/aaa")));
        assert!(chat.read_with(&cx, |c, _| c.on_stream.is_none()));
        main.update(&mut cx, |m, _| m.engine.shutdown());
    }

    /// Las suscripciones de Twitch salen de una en una en las fuentes «Alertas de
    /// Twitch», marcadas en el preview; sin esa fuente no se encolan.
    #[gpui_kit::test]
    #[cfg_attr(not(debug_assertions), ignore = "los selectores de depuración sólo existen en debug")]
    fn twitch_subscriptions_show_one_alert_at_a_time(cx: &mut TestAppContext) {
        use crate::config::{TwitchAlertEvent, TwitchAlertStyle};
        use crate::twitch::chat::{ChatEvent, ChatMessage, NoticeKind};
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let config = config_with_accounts();
        let (handle, shell) = cx
            .update(|cx| {
                gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                    cx.new(|cx| Shell::new(config, window, cx))
                })
            })
            .expect("open window");
        let main = shell.read_with(cx, |s, _| s.main().clone());
        let (twitch, chat) = main.read_with(cx, |m, _| (m.twitch.clone(), m.chat.clone()));
        twitch.update(cx, |t, cx| t.fake_session(cx));
        let notice = |cx: &mut TestAppContext, login: &str, kind: NoticeKind, text: &str| {
            let message = ChatMessage {
                id: format!("{login}-{text}"),
                login: login.into(),
                display_name: login.into(),
                color: None,
                text: "¡gracias!".into(),
                action: false,
                badges: Vec::new(),
                emotes: Vec::new(),
                notice: Some((kind, text.into())),
            };
            twitch.update(cx, |t, cx| t.on_chat_event(ChatEvent::Message(message), cx));
        };
        let shown = |cx: &mut TestAppContext| chat.read_with(cx, |c, _| c.shown_twitch_alert());
        let sub = NoticeKind::Subscription { renewal: false };

        notice(cx, "ana", sub, "Suscripción");
        assert!(shown(cx).is_none(), "sin la fuente no hay alertas");

        main.update(cx, |m, cx| m.add_source("Alertas".into(), SourceKind::TwitchAlerts(TwitchAlertStyle::default()), cx));
        notice(cx, "ana", sub, "Suscripción");
        let alert = shown(cx).expect("alerta");
        assert_eq!((alert.name.as_str(), alert.title.as_str(), alert.event), ("ana", "Suscripción", TwitchAlertEvent::Subscription));
        assert_eq!(alert.text, "¡gracias!");
        assert!(!alert.test);
        // Las suscripciones de un regalo múltiple no avisan una a una; la renovación espera.
        notice(cx, "luis", NoticeKind::Gift { bundled: true }, "Regala una suscripción a Ana");
        notice(cx, "eva", NoticeKind::Subscription { renewal: true }, "Suscripción · 3 meses");
        notice(cx, "raider", NoticeKind::Raid, "Raid con 10 espectadores");
        assert_eq!(chat.read_with(cx, |c, _| c.queued_twitch_alerts()), 1);
        assert_eq!(shown(cx).unwrap().name, "ana");

        let duration = Duration::from_secs(TwitchAlertStyle::default().duration_secs.into());
        cx.executor().advance_clock(duration + Duration::from_millis(100));
        cx.run_until_parked();
        assert_eq!(shown(cx).map(|a| (a.name, a.event)), Some(("eva".into(), TwitchAlertEvent::Resubscription)));
        cx.executor().advance_clock(duration + Duration::from_millis(100));
        cx.run_until_parked();
        assert!(shown(cx).is_none(), "sin más en la cola, se quita");

        // La prueba se ve enseguida y no se emite.
        chat.update(cx, |c, cx| c.test_twitch_alert(cx));
        assert!(shown(cx).expect("prueba").test);

        // En el preview, la fuente va marcada como «Sólo Twitch».
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
        let mut cx = VisualTestContext::from_window(handle, cx);
        assert!(cx.debug_bounds("twitch-only").is_some());
        main.update(&mut cx, |m, _| m.engine.shutdown());
    }

    /// El aviso del moderador se fija cuando su línea deja de verse; se quita con un clic o solo.
    #[gpui_kit::test]
    #[cfg_attr(not(debug_assertions), ignore = "los selectores de depuración sólo existen en debug")]
    fn moderator_alerts_are_pinned_once_out_of_view(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let config = config_with_accounts();
        let (handle, shell) = cx
            .update(|cx| {
                gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                    cx.new(|cx| Shell::new(config, window, cx))
                })
            })
            .expect("open window");
        let main = shell.read_with(cx, |s, _| s.main().clone());
        let (twitch, chat) = main.read_with(cx, |m, _| (m.twitch.clone(), m.chat.clone()));
        twitch.update(cx, |t, cx| t.fake_session(cx));
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
        let mut cx = VisualTestContext::from_window(handle, cx);
        let alert = |cx: &mut VisualTestContext| {
            chat.update(cx, |c, cx| {
                let Line::Message(message) = &c.lines()[0].line else { unreachable!() };
                let message = chat::Message { name: "pheralb".into(), text: "@midudev no se te oye".into(), ..message.clone() };
                c.push(Line::Message(message), cx);
            });
            cx.run_until_parked();
        };
        let fill = |cx: &mut VisualTestContext| {
            chat.update(cx, |c, cx| c.push_batch((0..80).map(|i| Line::Notice(format!("línea {i}"))), cx));
            cx.run_until_parked();
        };
        alert(&mut cx);
        assert!(cx.debug_bounds("chat-alert").is_none(), "con la línea a la vista no se fija");
        fill(&mut cx);
        let area = cx.debug_bounds("chat-messages").unwrap();
        let pinned = cx.debug_bounds("chat-alert").expect("aviso fijado");
        assert!(pinned.top() >= area.top() && pinned.bottom() < area.center().y, "{pinned:?} arriba de {area:?}");
        cx.simulate_click(pinned.center(), Modifiers::default());
        assert!(cx.debug_bounds("chat-alert").is_none(), "un clic lo descarta");

        alert(&mut cx);
        fill(&mut cx);
        assert!(cx.debug_bounds("chat-alert").is_some());
        cx.executor().advance_clock(chat::ALERT_TIME + Duration::from_secs(1));
        cx.run_until_parked();
        assert!(cx.debug_bounds("chat-alert").is_none(), "se quita solo");
        main.update(&mut cx, |m, _| m.engine.shutdown());
    }

    #[gpui_kit::test]
    #[cfg_attr(not(debug_assertions), ignore = "los selectores de depuración sólo existen en debug")]
    fn zooms_the_chat_and_hides_the_message_from_the_preview(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
            crate::ui::bind_keys(cx);
        });
        let config = config_with_accounts();
        let (handle, shell) = cx
            .update(|cx| {
                gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                    cx.new(|cx| Shell::new(config, window, cx))
                })
            })
            .expect("open window");
        let main = shell.read_with(cx, |s, _| s.main().clone());
        let (twitch, chat) = main.read_with(cx, |m, _| (m.twitch.clone(), m.chat.clone()));
        twitch.update(cx, |t, cx| t.fake_session(cx));
        let key = chat.read_with(cx, |c, _| c.lines()[1].key);
        chat.update(cx, |c, cx| c.toggle_on_stream(key, cx));
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
        let mut cx = VisualTestContext::from_window(handle, cx);
        let height = |cx: &mut VisualTestContext| cx.debug_bounds("chat-line-on-stream").unwrap().size.height;
        let normal = height(&mut cx);
        cx.simulate_keystrokes(&[primary!("+"), primary!("="), primary!("+")].join(" "));
        assert!(height(&mut cx) > normal, "⌘+ agranda la letra");
        cx.simulate_keystrokes(&[primary!("-"); 3].join(" "));
        assert_eq!(height(&mut cx), normal, "⌘- la reduce");

        // La X de la tarjeta, cuando el motor ya la ha colocado en el lienzo.
        let start = std::time::Instant::now();
        let button = loop {
            cx.update(|window, cx| frame(window, cx));
            if let Some(bounds) = cx.debug_bounds("hide-chat") {
                break bounds;
            }
            assert!(start.elapsed() < Duration::from_secs(10), "no aparece la X sobre el mensaje");
            std::thread::sleep(Duration::from_millis(20));
        };
        cx.simulate_click(button.center(), Modifiers::default());
        assert!(main.read_with(&cx, |m, _| m.chat_highlight.is_none() && m.selected.is_none()));
        assert!(cx.debug_bounds("hide-chat").is_none());
        main.update(&mut cx, |m, _| m.engine.shutdown());
    }

    #[gpui_kit::test]
    fn combined_chat_info_on_stream_and_settings(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let config = config_with_accounts();
        let (handle, shell) = cx
            .update(|cx| {
                gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                    cx.new(|cx| Shell::new(config, window, cx))
                })
            })
            .expect("open window");
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
        let (main, panel) = shell.read_with(cx, |s, _| (s.main().clone(), s.chat_panel().cloned()));
        let panel = panel.expect("el panel se muestra con una cuenta conectada");
        let (twitch, youtube, chat) = main.read_with(cx, |m, _| (m.twitch.clone(), m.youtube.clone(), m.chat.clone()));
        // Sin Client ID (tests) las sesiones guardadas quedan caducadas, sin red.
        assert!(twitch.read_with(cx, |t, _| t.expired && t.user.is_some()));
        assert!(youtube.read_with(cx, |y, _| y.expired && y.channel.is_some()));

        twitch.update(cx, |t, cx| t.fake_session(cx));
        youtube.update(cx, |y, cx| y.fake_session(cx));
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
        chat.read_with(cx, |c, _| {
            assert_eq!(c.lines().len(), 6, "4 líneas de Twitch y 2 de YouTube en el mismo chat");
            // El mensaje del usuario baneado queda marcado como eliminado.
            assert!(c.lines()[2].deleted);
            // Las fuentes «Chat» reciben los mensajes de ambos, sin los eliminados ni los avisos.
            let deleted = c.lines()[2].key;
            let feed = main.read_with(cx, |m, _| m.engine.chat_messages());
            assert!([Platform::Twitch, Platform::YouTube].iter().all(|p| feed.iter().any(|m| m.platform == *p)));
            assert!(feed.iter().all(|m| m.content.key != deleted) && feed.is_sorted_by_key(|m| m.content.key));
        });
        // Los dos conectados: aparece el selector de destino.
        assert!(panel.read_with(cx, |p, cx| p.available(cx) == (true, true)));

        // Mostrar un mensaje en el directo añade la fuente «Chat individual» a la escena.
        let key = chat.read_with(cx, |c, _| c.lines()[1].key);
        chat.update(cx, |c, cx| c.toggle_on_stream(key, cx));
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
        main.read_with(cx, |m, _| {
            let sources = &m.config.active_scene().sources;
            assert_eq!(sources.iter().filter(|s| matches!(s.kind, SourceKind::Chat(_))).count(), 1);
            assert_eq!(m.chat_highlight.as_ref().map(|h| h.name.as_str()), Some("viewer"));
        });
        // Otro mensaje lo sustituye sin duplicar la fuente; repetir lo quita.
        let other = chat.read_with(cx, |c, _| c.lines()[4].key);
        chat.update(cx, |c, cx| c.toggle_on_stream(other, cx));
        chat.update(cx, |c, cx| c.toggle_on_stream(other, cx));
        main.read_with(cx, |m, _| {
            assert_eq!(m.config.active_scene().sources.iter().filter(|s| matches!(s.kind, SourceKind::Chat(_))).count(), 1);
            assert!(m.chat_highlight.is_none());
        });
        // Un Super Chat sale en el directo con su importe y su color.
        let paid = chat.read_with(cx, |c, _| c.lines()[5].key);
        chat.update(cx, |c, cx| c.toggle_on_stream(paid, cx));
        main.read_with(cx, |m, _| {
            let shown = m.chat_highlight.as_ref().unwrap();
            assert_eq!((shown.name.as_str(), shown.background), ("Pedro · 5,00 €", Some(0x1DE9B6)));
        });
        // Con mucho chat la línea sale del historial, pero sigue en el directo
        // y moderar a su autor la quita.
        chat.update(cx, |c, cx| c.toggle_on_stream(key, cx));
        chat.update(cx, |c, cx| {
            for i in 0..600 {
                c.push(super::chat::Line::Notice(format!("línea {i}")), cx);
            }
        });
        assert!(chat.read_with(cx, |c, _| c.lines().iter().all(|l| l.key != key)));
        assert!(main.read_with(cx, |m, _| m.chat_highlight.is_some()));
        chat.update(cx, |c, cx| c.mark_deleted(|m| m.author == "viewer", cx));
        assert!(chat.read_with(cx, |c, _| c.on_stream.is_none()));
        assert!(main.read_with(cx, |m, _| m.chat_highlight.is_none()));
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();

        // El formulario se rellena con la información del canal de Twitch.
        panel.read_with(cx, |p, cx| {
            assert_eq!(p.title.read(cx).value().as_ref(), "Programando Midulive");
            assert_eq!(p.tags.read(cx).value().as_ref(), "Español, programacion");
            assert_eq!(p.category_pick.as_ref().map(|c| c.id.as_str()), Some("1469308723"));
        });
        panel.update(cx, |p, cx| p.set_tab(1, cx));
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
        let info = panel.read_with(cx, |p, cx| p.form_info(cx)).unwrap();
        assert_eq!(info.tags, ["Español", "programacion"]);

        // Ajustes → Emisión con las dos cuentas vinculadas.
        cx.update_window(handle, |_, window, cx| {
            main.update(cx, |m, cx| settings::open_tab(m, 0, window, cx));
            frame(window, cx);
            assert!(window.has_active_dialog(cx));
            window.close_dialog(cx);
        })
        .unwrap();

        // Autocompletado de comandos: «/ba» sugiere /ban; Tab/Intro lo completa.
        panel.update(cx, |p, cx| p.set_tab(0, cx));
        cx.update_window(handle, |_, window, cx| {
            panel.update(cx, |p, cx| {
                p.message.update(cx, |s, cx| s.set_value("/ba", window, cx));
                let names: Vec<_> = p.suggestions(cx).iter().map(|c| c.name).collect();
                assert_eq!(names, ["ban"]);
                p.on_enter(window, cx);
                assert_eq!(p.message.read(cx).value().as_ref(), "/ban ");
                assert!(p.suggestions(cx).is_empty());
            });
            frame(window, cx);
            // Un comando incompleto no se envía: avisa en el chat.
            panel.update(cx, |p, cx| p.on_enter(window, cx));
            frame(window, cx);
        })
        .unwrap();
        chat.read_with(cx, |c, _| {
            assert!(matches!(&c.lines().back().unwrap().line, Line::Error(e) if e.starts_with("Uso: /ban")));
        });

        // Ocultar el panel lo quita de la ventana.
        main.update(cx, |m, cx| m.toggle_chat_panel(cx));
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
        assert!(shell.read_with(cx, |s, _| s.chat_panel().is_none()));
    }
}
