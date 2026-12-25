//! Окно плеера. О видео знает только то, что говорит [`engine`].

use std::path::PathBuf;
use std::time::Duration;

use futures::StreamExt as _;
use gpui::{
    AnyElement, Bounds, ClickEvent, Context, ExternalPaths, FocusHandle, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, PathPromptOptions, Pixels, Render, Task, Window, black, canvas,
    div, prelude::*, px, white,
};
use ui::patterns::surface::PanelSurface as _;
use ui::{
    ActiveTheme as _, ButtonCommon as _, Clickable as _, Color, ElevationIndex, Icon, IconButton,
    IconName, IconSize, Label, LabelCommon as _, Radius, Slider, Spacing, TextSize,
    Toggleable as _, Tooltip, h_flex, v_flex,
};

use crate::engine::{self, Engine, Place, Status, Track};
use crate::folder;
use crate::glass::{self, Glass};
use crate::lang::tr;

const CONTROLS_TIMEOUT: Duration = Duration::from_millis(2500);
/// Пока панель видна, время на ней обновляется четыре раза в секунду.
const TICK: Duration = Duration::from_millis(250);
const STEP: Duration = Duration::from_secs(5);
const LONG_STEP: Duration = Duration::from_secs(60);
const VOLUME_STEP: f32 = 0.05;
/// Док Conchy лежит поверх низа окна — панель держим над ним.
const DOCK: f32 = 76.0;
/// Панели плотнее обычных: под ними не размытые обои, а само видео.
const PANEL: f32 = 0.78;

pub struct Player {
    focus: FocusHandle,
    glass: Glass,
    path: Option<PathBuf>,
    engine: Option<Box<dyn Engine>>,
    status: Status,
    /// Файл, который открыть при первой отрисовке: движку нужно готовое окно.
    pending: Option<PathBuf>,
    place: Option<Place>,
    changes: Option<Task<()>>,
    volume: f32,
    muted: bool,
    /// Открыт список дорожек.
    tracks: bool,
    controls: bool,
    controls_hovered: bool,
    controls_task: Option<Task<()>>,
    ticks: Option<Task<()>>,
    title: String,
}

impl Player {
    pub fn new(path: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        // Поверхность видео нужно убрать раньше, чем исчезнет окно.
        let this = cx.weak_entity();
        window.on_window_should_close(cx, move |_, cx| {
            let _ = this.update(cx, |this, _| this.engine = None);
            true
        });
        Self {
            focus,
            glass: Glass::new(window),
            path: None,
            engine: None,
            status: Status::default(),
            pending: path,
            place: None,
            changes: None,
            volume: 1.0,
            muted: false,
            tracks: false,
            controls: true,
            controls_hovered: false,
            controls_task: None,
            ticks: None,
            title: String::new(),
        }
    }

    fn open(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.engine = None;
        self.place = None;
        self.tracks = false;
        self.status = Status::default();
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        let opened = engine::Window::of(window).and_then(|w| engine::open(path.clone(), w, tx));
        match opened {
            Ok(engine) => {
                self.engine = Some(engine);
                self.apply_volume();
            }
            Err(err) => self.status.error = Some(format!("{err:#}")),
        }
        self.path = Some(path);
        self.changes = Some(cx.spawn(async move |this, cx| {
            while rx.next().await.is_some() {
                let updated = this.update(cx, |this, cx| {
                    this.refresh(cx);
                    if this.status.ended {
                        this.wake_controls(cx);
                    }
                });
                if updated.is_err() {
                    return;
                }
            }
        }));
        self.wake_controls(cx);
        cx.notify();
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        if let Some(engine) = &self.engine {
            self.status = engine.status();
        }
        cx.notify();
    }

    /// Видео есть и показывается: окно над ним прозрачно.
    fn playing(&self) -> bool {
        self.engine.is_some() && self.status.size.is_some() && self.status.error.is_none()
    }

    // -- управление ----------------------------------------------------------

    fn toggle(&mut self, cx: &mut Context<Self>) {
        if let Some(engine) = &self.engine {
            if self.status.ended {
                engine.seek(Duration::ZERO);
                engine.set_paused(false);
            } else {
                engine.set_paused(!engine.status().paused);
            }
        }
        self.refresh(cx);
        self.wake_controls(cx);
    }

    fn seek(&mut self, to: Duration, cx: &mut Context<Self>) {
        if let Some(engine) = &self.engine {
            engine.seek(to);
        }
        self.refresh(cx);
        self.wake_controls(cx);
    }

    fn step(&mut self, by: Duration, forward: bool, cx: &mut Context<Self>) {
        let Some(engine) = &self.engine else { return };
        let now = engine.status().position;
        let to = if forward {
            now + by
        } else {
            now.saturating_sub(by)
        };
        self.seek(to, cx);
    }

    fn apply_volume(&self) {
        if let Some(engine) = &self.engine {
            engine.set_volume(if self.muted { 0.0 } else { self.volume });
        }
    }

    fn set_volume(&mut self, volume: f32, cx: &mut Context<Self>) {
        self.volume = volume.clamp(0.0, 1.0);
        self.muted = false;
        self.apply_volume();
        self.wake_controls(cx);
        cx.notify();
    }

    fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        self.muted = !self.muted;
        self.apply_volume();
        self.wake_controls(cx);
        cx.notify();
    }

    fn toggle_tracks(&mut self, cx: &mut Context<Self>) {
        self.tracks = !self.tracks;
        self.wake_controls(cx);
        cx.notify();
    }

    fn set_audio(&mut self, id: u32, cx: &mut Context<Self>) {
        if let Some(engine) = &self.engine
            && self.status.audio_id != Some(id)
        {
            engine.set_audio(id);
        }
        self.refresh(cx);
    }

    fn set_subtitles(&mut self, id: Option<u32>, cx: &mut Context<Self>) {
        if let Some(engine) = &self.engine {
            engine.set_subtitles(id);
        }
        self.refresh(cx);
    }

    /// Следующие субтитры, а после последних — без них.
    fn next_subtitles(&mut self, cx: &mut Context<Self>) {
        let all = &self.status.subtitles;
        let current = self.status.subtitles_id;
        let at = all.iter().position(|t| Some(t.id) == current);
        let next = all.get(at.map_or(0, |i| i + 1)).map(|t| t.id);
        self.set_subtitles(next, cx);
    }

    fn open_neighbour(&mut self, forward: bool, cx: &mut Context<Self>) {
        let next = self
            .path
            .as_deref()
            .and_then(|p| folder::neighbour(p, forward));
        if next.is_some() {
            self.pending = next;
            cx.notify();
        }
    }

    fn open_dialog(&mut self, cx: &mut Context<Self>) {
        let answer = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = answer.await {
                let _ = this.update(cx, |this, cx| {
                    this.pending = paths.into_iter().next();
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn close(&mut self, window: &mut Window) {
        self.engine = None;
        window.remove_window();
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let m = &event.keystroke.modifiers;
        let key = event.keystroke.key.as_str();
        if m.control {
            match key {
                "o" => self.open_dialog(cx),
                "q" | "w" => self.close(window),
                _ => {}
            }
            return;
        }
        if m.alt || m.platform {
            return;
        }
        match key {
            "space" | "k" if !event.is_held => self.toggle(cx),
            "right" => self.step(if m.shift { LONG_STEP } else { STEP }, true, cx),
            "left" => self.step(if m.shift { LONG_STEP } else { STEP }, false, cx),
            "up" => self.set_volume(self.volume + VOLUME_STEP, cx),
            "down" => self.set_volume(self.volume - VOLUME_STEP, cx),
            "m" if !event.is_held => self.toggle_mute(cx),
            "t" if !event.is_held => self.toggle_tracks(cx),
            "v" if !event.is_held => self.next_subtitles(cx),
            "pagedown" => self.open_neighbour(true, cx),
            "pageup" => self.open_neighbour(false, cx),
            "home" => self.seek(Duration::ZERO, cx),
            "f" | "f11" if !event.is_held => window.toggle_fullscreen(),
            "escape" if self.tracks => self.toggle_tracks(cx),
            "escape" if window.is_fullscreen() => window.toggle_fullscreen(),
            "escape" | "q" => self.close(window),
            _ => {}
        }
    }

    /// Показывает панель и прячет её, когда мышь замрёт.
    fn wake_controls(&mut self, cx: &mut Context<Self>) {
        if !self.controls {
            self.controls = true;
            self.refresh(cx);
        }
        if self.ticks.is_none() {
            // Время на панели идёт, только пока её видно: иначе окно не перерисовывается.
            self.ticks = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(TICK).await;
                    let go = this.update(cx, |this, cx| {
                        if this.controls && !this.status.paused {
                            this.refresh(cx);
                        }
                        if !this.controls {
                            this.ticks = None;
                        }
                        this.controls
                    });
                    if !matches!(go, Ok(true)) {
                        return;
                    }
                }
            }));
        }
        self.controls_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CONTROLS_TIMEOUT).await;
            let _ = this.update(cx, |this, cx| {
                if this.playing() && !this.controls_hovered && !this.tracks && !this.status.paused {
                    this.controls = false;
                    cx.notify();
                }
            });
        }));
    }

    // -- отрисовка -----------------------------------------------------------

    /// Сообщает движку место видео, если оно изменилось.
    fn layout(&mut self, bounds: Bounds<Pixels>) -> Option<Place> {
        let size = self.status.size.filter(|_| self.playing())?;
        let place = fit(
            size,
            (
                f32::from(bounds.size.width).round() as i32,
                f32::from(bounds.size.height).round() as i32,
            ),
        );
        if self.place != Some(place)
            && let Some(engine) = &self.engine
        {
            engine.place(place);
            self.place = Some(place);
        }
        Some(place)
    }

    fn button(
        &self,
        id: &'static str,
        icon: IconName,
        label: &'static str,
        key: &'static str,
        cx: &mut Context<Self>,
        action: fn(&mut Self, &mut Window, &mut Context<Self>),
    ) -> IconButton {
        IconButton::new(id, icon)
            .style(ui::ButtonStyle::Ghost)
            .size(ui::ButtonSize::Large)
            .tooltip(Tooltip::with_meta(label, key))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| action(this, window, cx)))
    }

    fn render_controls(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (icon, label) = if self.status.paused {
            (IconName::Play, tr("Play", "Смотреть"))
        } else {
            (IconName::Pause, tr("Pause", "Пауза"))
        };
        let full_icon = if window.is_fullscreen() {
            IconName::Minimize
        } else {
            IconName::Maximize
        };
        let position = self.status.position;
        let duration = self.status.duration.unwrap_or_default();
        let (this, volume) = (cx.weak_entity(), cx.weak_entity());
        // В узком окне остаётся главное: пауза, время и полоса.
        let roomy = window.viewport_size().width > px(560.);
        let time = |at: Duration| {
            Label::new(clock(at, duration))
                .size(TextSize::Small)
                .color(Color::Muted)
        };
        h_flex()
            .id("controls")
            .occlude()
            .w_full()
            .max_w(px(860.))
            .items_center()
            .gap(Spacing::Small.pixels())
            .px(Spacing::Medium.pixels())
            .h(px(48.))
            .panel_surface_with(Some(PANEL), cx)
            .shadow(ElevationIndex::ModalSurface.shadow(cx))
            .on_hover(cx.listener(|this, hovered, _, cx| {
                this.controls_hovered = *hovered;
                this.wake_controls(cx);
            }))
            .when(roomy, |d| {
                d.child(self.button(
                    "back",
                    IconName::SkipBack,
                    tr("Back 5 s", "Назад на 5 с"),
                    "←",
                    cx,
                    |t, _, cx| t.step(STEP, false, cx),
                ))
            })
            .child(self.button(
                "play",
                icon,
                label,
                tr("Space", "Пробел"),
                cx,
                |t, _, cx| t.toggle(cx),
            ))
            .when(roomy, |d| {
                d.child(self.button(
                    "forward",
                    IconName::SkipForward,
                    tr("Forward 5 s", "Вперёд на 5 с"),
                    "→",
                    cx,
                    |t, _, cx| t.step(STEP, true, cx),
                ))
            })
            .child(time(position))
            .child(
                div().flex_1().min_w_0().px(Spacing::Small.pixels()).child(
                    Slider::new("position", position.as_secs_f32())
                        .max(duration.as_secs_f32().max(0.1))
                        .on_change(move |to, _, cx| {
                            let _ = this.update(cx, |this, cx| {
                                this.seek(Duration::from_secs_f32(to.max(0.0)), cx)
                            });
                        }),
                ),
            )
            .child(time(duration))
            .when(self.status.sound, |d| {
                let icon = match self.volume {
                    _ if self.muted => IconName::VolumeOff,
                    v if v <= 0.0 => IconName::VolumeOff,
                    v if v < 0.35 => IconName::VolumeLow,
                    v if v < 0.7 => IconName::VolumeMedium,
                    _ => IconName::Volume,
                };
                let label = if self.muted {
                    tr("Unmute", "Включить звук")
                } else {
                    tr("Mute", "Выключить звук")
                };
                d.child(self.button("mute", icon, label, "M", cx, |t, _, cx| t.toggle_mute(cx)))
                    .when(roomy, |d| {
                        let shown = if self.muted { 0.0 } else { self.volume };
                        d.child(
                            div().w(px(80.)).flex_none().child(
                                Slider::new("volume", shown).max(1.0).on_change(
                                    move |to, _, cx| {
                                        let _ =
                                            volume.update(cx, |this, cx| this.set_volume(to, cx));
                                    },
                                ),
                            ),
                        )
                    })
            })
            .when(
                self.status.audio.len() > 1 || !self.status.subtitles.is_empty(),
                |d| {
                    d.child(
                        self.button(
                            "tracks",
                            IconName::Languages,
                            tr("Audio and subtitles", "Звук и субтитры"),
                            "T",
                            cx,
                            |t, _, cx| t.toggle_tracks(cx),
                        )
                        .toggle_state(self.tracks),
                    )
                },
            )
            .when(roomy, |d| {
                d.child(self.button(
                    "open",
                    IconName::FolderOpen,
                    tr("Open", "Открыть"),
                    "Ctrl+O",
                    cx,
                    |t, _, cx| t.open_dialog(cx),
                ))
            })
            .child(self.button(
                "full",
                full_icon,
                tr("Full screen", "Полный экран"),
                "F",
                cx,
                |_, window, _| window.toggle_fullscreen(),
            ))
    }

    fn render_track(
        &self,
        id: (&'static str, u32),
        label: String,
        chosen: bool,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let colors = *cx.theme().colors();
        h_flex()
            .id(id)
            .w_full()
            .gap(Spacing::Small.pixels())
            .px(Spacing::Small.pixels())
            .py(Spacing::XSmall.pixels())
            .rounded(Radius::Small.pixels())
            .cursor_pointer()
            .when(chosen, |d| d.bg(colors.element_selected))
            .when(!chosen, |d| d.hover(|s| s.bg(colors.element_hover)))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| action(this, cx)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Label::new(label).size(TextSize::Small).truncate()),
            )
            .when(chosen, |d| {
                d.child(
                    Icon::new(IconName::Check)
                        .size(IconSize::Small)
                        .color(Color::Accent),
                )
            })
            .into_any_element()
    }

    fn render_tracks(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let title = |text| Label::new(text).size(TextSize::Small).color(Color::Muted);
        let audio: Vec<_> = self.status.audio.clone();
        let subtitles: Vec<_> = self.status.subtitles.clone();
        let audio_id = self.status.audio_id;
        let subtitles_id = self.status.subtitles_id;
        v_flex()
            .id("tracks-list")
            .occlude()
            .w(px(300.))
            .max_h(px(360.))
            .overflow_y_scroll()
            .gap(Spacing::XSmall.pixels())
            .p(Spacing::Medium.pixels())
            .panel_surface_with(Some(PANEL), cx)
            .shadow(ElevationIndex::ModalSurface.shadow(cx))
            .when(audio.len() > 1, |d| {
                d.child(title(tr("Audio", "Звук")))
                    .children(audio.into_iter().map(|Track { id, label }| {
                        let chosen = audio_id == Some(id);
                        self.render_track(("audio", id), label, chosen, cx, move |t, cx| {
                            t.set_audio(id, cx)
                        })
                    }))
            })
            .when(!subtitles.is_empty(), |d| {
                let off = tr("Off", "Выключены").to_owned();
                d.child(title(tr("Subtitles", "Субтитры")))
                    .child(self.render_track(
                        ("no-subtitles", 0),
                        off,
                        subtitles_id.is_none(),
                        cx,
                        |t, cx| t.set_subtitles(None, cx),
                    ))
                    .children(subtitles.into_iter().map(|Track { id, label }| {
                        let chosen = subtitles_id == Some(id);
                        self.render_track(("subtitles", id), label, chosen, cx, move |t, cx| {
                            t.set_subtitles(Some(id), cx)
                        })
                    }))
            })
    }

    /// Субтитры поверх видео; размер букв следует за высотой картинки.
    fn render_subtitle(&self, bottom: f32) -> Option<impl IntoElement + use<>> {
        let text = self.status.subtitle.clone()?;
        let size = self
            .place
            .map_or(24., |p| p.height as f32 * 0.045)
            .clamp(16., 64.);
        let lines = text.lines().map(|line| {
            div()
                .px(px(size * 0.35))
                .bg(black().opacity(0.6))
                .child(line.to_owned())
        });
        Some(
            v_flex()
                .absolute()
                .left_0()
                .bottom(px(bottom))
                .w_full()
                .px(px(24.))
                .items_center()
                .text_center()
                .text_size(px(size))
                .line_height(px(size * 1.35))
                .text_color(white())
                .children(lines.collect::<Vec<_>>()),
        )
    }

    fn render_message(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (icon, title, detail) = if let Some(error) = &self.status.error {
            (
                IconName::Warning,
                tr("Cannot play this video", "Не удалось воспроизвести видео"),
                error.clone(),
            )
        } else if self.path.is_none() && self.pending.is_none() {
            (
                IconName::Play,
                tr("Open a video", "Откройте видео"),
                tr(
                    "Drop a file here or press Ctrl+O",
                    "Перетащите файл сюда или нажмите Ctrl+O",
                )
                .into(),
            )
        } else {
            return None;
        };
        Some(
            v_flex()
                .id("message")
                .absolute()
                .inset_0()
                .items_center()
                .justify_center()
                .gap(Spacing::Medium.pixels())
                .cursor_pointer()
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.open_dialog(cx)))
                .child(Icon::new(icon).size(IconSize::XXLarge).color(Color::Muted))
                .child(Label::new(title).size(TextSize::Large))
                .child(Label::new(detail).size(TextSize::Small).color(Color::Muted))
                .into_any_element(),
        )
    }
}

impl Render for Player {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(path) = self.pending.take() {
            self.open(path, window, cx);
        }
        let name = self
            .path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned());
        let title = name
            .clone()
            .unwrap_or_else(|| tr("Player", "Плеер").to_owned());
        if title != self.title {
            window.set_window_title(&title);
            self.title = title;
        }

        let playing = self.playing();
        // Под видео размывать нечего: оно само закрывает окно.
        let glass = self.glass.set(!playing);
        let theme = cx.theme();
        let (text, font_size) = (theme.colors().text, theme.font_size);
        let background = glass::background(glass, cx);
        window.set_rem_size(font_size);
        let controls = playing && self.controls;
        let bottom = if window.is_fullscreen() { 24. } else { DOCK };
        let entity = cx.entity();

        div()
            .id("player")
            .track_focus(&self.focus)
            .size_full()
            .relative()
            .overflow_hidden()
            // Над видео окно прозрачно: картинка лежит под ним.
            .when(!playing, |d| d.bg(background))
            .text_color(text)
            .font_family("Noto Sans")
            .text_size(font_size)
            .on_key_down(cx.listener(Self::key))
            .on_mouse_move(cx.listener(|this, _, _, cx| this.wake_controls(cx)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, e: &MouseDownEvent, window, _| {
                    if e.click_count == 2 && this.playing() {
                        window.toggle_fullscreen();
                    }
                }),
            )
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.pending = paths.paths().first().cloned();
                cx.notify();
            }))
            .child(
                canvas(
                    move |bounds, _, cx| entity.update(cx, |this, _| this.layout(bounds)),
                    |bounds, place, window, _| {
                        for bar in place.map_or(vec![], |p| bars(p, bounds)) {
                            window.paint_quad(gpui::fill(bar, black()));
                        }
                    },
                )
                .absolute()
                .size_full(),
            )
            .children(self.render_message(cx))
            .children(
                playing
                    .then(|| self.render_subtitle(if controls { bottom + 60. } else { bottom }))
                    .flatten(),
            )
            .when(controls, |d| {
                d.child(
                    h_flex()
                        .absolute()
                        .left_0()
                        .bottom(px(bottom))
                        .w_full()
                        .px(Spacing::Large.pixels())
                        .justify_center()
                        .child(self.render_controls(window, cx)),
                )
                .when(self.tracks, |d| {
                    d.child(
                        h_flex()
                            .absolute()
                            .left_0()
                            .bottom(px(bottom + 60.))
                            .w_full()
                            .px(Spacing::Large.pixels())
                            .justify_center()
                            .child(
                                h_flex()
                                    .w_full()
                                    .max_w(px(860.))
                                    .justify_end()
                                    .child(self.render_tracks(cx)),
                            ),
                    )
                })
                .children(name.map(|name| {
                    div()
                        .absolute()
                        .left(Spacing::Large.pixels())
                        .top(Spacing::Large.pixels())
                        .max_w(px(480.))
                        .overflow_hidden()
                        .px(Spacing::Large.pixels())
                        .py(Spacing::Small.pixels())
                        .panel_surface_with(Some(PANEL), cx)
                        .child(Label::new(name).size(TextSize::Small).truncate())
                }))
            })
    }
}

/// Вписывает видео в окно, сохраняя пропорции.
fn fit((w, h): (u32, u32), (width, height): (i32, i32)) -> Place {
    let (width, height) = (width.max(1), height.max(1));
    let scale = (width as f64 / f64::from(w.max(1))).min(height as f64 / f64::from(h.max(1)));
    let side = |v: u32, max: i32| ((f64::from(v) * scale).round() as i32).clamp(1, max);
    let (w, h) = (side(w, width), side(h, height));
    Place {
        x: (width - w) / 2,
        y: (height - h) / 2,
        width: w,
        height: h,
    }
}

/// Поля вокруг видео: там окно чёрное, а не прозрачное.
fn bars(p: Place, bounds: Bounds<Pixels>) -> Vec<Bounds<Pixels>> {
    let (w, h) = (bounds.size.width, bounds.size.height);
    let (x0, y0) = (px(p.x as f32), px(p.y as f32));
    let (x1, y1) = (
        px((p.x + p.width) as f32).min(w),
        px((p.y + p.height) as f32).min(h),
    );
    let at = |x0: Pixels, y0: Pixels, x1: Pixels, y1: Pixels| Bounds {
        origin: bounds.origin + gpui::point(x0, y0),
        size: gpui::size(x1 - x0, y1 - y0),
    };
    let zero = px(0.);
    [
        at(zero, zero, w, y0),
        at(zero, y1, w, h),
        at(zero, y0, x0, y1),
        at(x1, y0, w, y1),
    ]
    .into_iter()
    .filter(|b| b.size.width > zero && b.size.height > zero)
    .collect()
}

/// Время как «1:05» или «1:02:05»; часы видны, если видео длиннее часа.
fn clock(at: Duration, total: Duration) -> String {
    let s = at.as_secs();
    if total.max(at).as_secs() >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_is_centered_and_keeps_its_shape() {
        let p = fit((1920, 1080), (1000, 1000));
        assert_eq!((p.x, p.y, p.width, p.height), (0, 218, 1000, 563));
        let p = fit((1080, 1920), (1920, 1080));
        assert_eq!((p.width, p.height), (608, 1080));
    }

    #[test]
    fn bars_cover_exactly_what_the_video_does_not() {
        let bounds = Bounds {
            origin: gpui::point(px(0.), px(0.)),
            size: gpui::size(px(1000.), px(1000.)),
        };
        let p = fit((1920, 1080), (1000, 1000));
        let area: f32 = bars(p, bounds)
            .iter()
            .map(|b| f32::from(b.size.width) * f32::from(b.size.height))
            .sum();
        assert_eq!(area as i32 + p.width * p.height, 1_000_000);
        assert!(
            bars(
                fit((16, 9), (1600, 900)),
                Bounds {
                    size: gpui::size(px(1600.), px(900.)),
                    ..bounds
                }
            )
            .is_empty()
        );
    }

    #[test]
    fn hours_appear_only_in_long_videos() {
        let s = Duration::from_secs;
        assert_eq!(clock(s(65), s(100)), "1:05");
        assert_eq!(clock(s(65), s(4000)), "0:01:05");
        assert_eq!(clock(s(3725), s(4000)), "1:02:05");
    }
}
