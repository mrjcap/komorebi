use crate::MAX_LABEL_WIDTH;
use crate::bar::Alignment;
use crate::config::MediaDisplayFormat;
use crate::render::RenderConfig;
use crate::selected_frame::SelectableFrame;
use crate::ui::CustomUi;
use crate::widgets::widget::BarWidget;
use eframe::egui::Align;
use eframe::egui::Context;
use eframe::egui::Label;
use eframe::egui::TextFormat;
use eframe::egui::Ui;
use eframe::egui::Vec2;
use eframe::egui::text::LayoutJob;
use serde::Deserialize;
use serde::Serialize;
use std::cell::Cell;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager;
use windows::Media::Control::GlobalSystemMediaTransportControlsSessionPlaybackStatus;

#[derive(Copy, Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
/// Media widget configuration
pub struct MediaConfig {
    /// Enable the Media widget
    pub enable: bool,
    /// Display format of the media widget (defaults to IconAndText)
    pub display: Option<MediaDisplayFormat>,
}

impl From<MediaConfig> for Media {
    fn from(value: MediaConfig) -> Self {
        Self::new(
            value.enable,
            value.display.unwrap_or(MediaDisplayFormat::IconAndText),
        )
    }
}

#[derive(Clone, Debug, Default)]
struct CachedMediaSnapshot {
    has_session: bool,
    output: String,
    is_playing: bool,
    is_previous_enabled: bool,
    is_next_enabled: bool,
}

#[derive(Clone, Debug)]
pub struct Media {
    pub enable: bool,
    pub display: MediaDisplayFormat,
    pub session_manager: GlobalSystemMediaTransportControlsSessionManager,
    cached: CachedMediaSnapshot,
    last_refreshed: Cell<Option<Instant>>,
}

impl Media {
    pub fn new(enable: bool, display: MediaDisplayFormat) -> Self {
        Self {
            enable,
            display,
            session_manager: GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
                .unwrap()
                .join()
                .unwrap(),
            cached: CachedMediaSnapshot::default(),
            last_refreshed: Cell::new(None),
        }
    }

    /// Refresh cached WinRT SMTC state at most once per 500ms (or immediately when invalidated
    /// after a user control click), avoiding 5 blocking COM IPC calls on every 60-240Hz frame.
    fn refresh_if_stale(&mut self, need_controls: bool) {
        const REFRESH_INTERVAL: Duration = Duration::from_millis(500);
        if self
            .last_refreshed
            .get()
            .is_some_and(|t| t.elapsed() < REFRESH_INTERVAL)
        {
            return;
        }
        self.last_refreshed.set(Some(Instant::now()));

        let Ok(session) = self.session_manager.GetCurrentSession() else {
            self.cached = CachedMediaSnapshot::default();
            return;
        };

        let mut output = String::new();
        if let Ok(operation) = session.TryGetMediaPropertiesAsync()
            && let Ok(properties) = operation.join()
            && let (Ok(artist), Ok(title)) = (properties.Artist(), properties.Title())
        {
            output = if artist.is_empty() {
                format!("{title}")
            } else if title.is_empty() {
                format!("{artist}")
            } else {
                format!("{artist} - {title}")
            };
        }

        let (is_playing, is_previous_enabled, is_next_enabled) = if need_controls {
            if let Ok(info) = session.GetPlaybackInfo() {
                let playing = info.PlaybackStatus().is_ok_and(|s| {
                    s == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing
                });
                let (prev, next) = if let Ok(controls) = info.Controls() {
                    (
                        controls.IsPreviousEnabled().unwrap_or(false),
                        controls.IsNextEnabled().unwrap_or(false),
                    )
                } else {
                    (false, false)
                };
                (playing, prev, next)
            } else {
                (false, false, false)
            }
        } else {
            (false, false, false)
        };

        self.cached = CachedMediaSnapshot {
            has_session: true,
            output,
            is_playing,
            is_previous_enabled,
            is_next_enabled,
        };
    }

    pub fn toggle(&self) {
        if let Ok(session) = self.session_manager.GetCurrentSession()
            && let Ok(op) = session.TryTogglePlayPauseAsync()
        {
            op.join().unwrap_or_default();
        }
        self.last_refreshed.set(None);
    }

    pub fn previous(&self) {
        if let Ok(session) = self.session_manager.GetCurrentSession()
            && let Ok(op) = session.TrySkipPreviousAsync()
        {
            op.join().unwrap_or_default();
        }
        self.last_refreshed.set(None);
    }

    pub fn next(&self) {
        if let Ok(session) = self.session_manager.GetCurrentSession()
            && let Ok(op) = session.TrySkipNextAsync()
        {
            op.join().unwrap_or_default();
        }
        self.last_refreshed.set(None);
    }
}

impl BarWidget for Media {
    fn render(&mut self, ctx: &Context, ui: &mut Ui, config: &mut RenderConfig) {
        if self.enable {
            let show_icon = matches!(
                self.display,
                MediaDisplayFormat::Icon
                    | MediaDisplayFormat::IconAndText
                    | MediaDisplayFormat::IconAndControls
                    | MediaDisplayFormat::Full
            );
            let show_text = matches!(
                self.display,
                MediaDisplayFormat::Text
                    | MediaDisplayFormat::IconAndText
                    | MediaDisplayFormat::TextAndControls
                    | MediaDisplayFormat::Full
            );
            let show_controls = matches!(
                self.display,
                MediaDisplayFormat::ControlsOnly
                    | MediaDisplayFormat::IconAndControls
                    | MediaDisplayFormat::TextAndControls
                    | MediaDisplayFormat::Full
            );

            self.refresh_if_stale(show_controls);

            // Don't render if there's no active media session
            if !self.cached.has_session {
                return;
            }

            let output = self.cached.output.clone();

            // Don't render if there's no media info and we're not showing controls-only
            if output.is_empty() && !show_controls {
                return;
            }

            let icon_font_id = config.icon_font_id.clone();
            let text_font_id = config.text_font_id.clone();
            let icon_color = ctx.style().visuals.selection.stroke.color;
            let text_color = ctx.style().visuals.text_color();

            let mut layout_job = LayoutJob::default();

            if show_icon {
                layout_job = LayoutJob::simple(
                    egui_phosphor::regular::HEADPHONES.to_string(),
                    icon_font_id.clone(),
                    icon_color,
                    100.0,
                );
            }

            if show_text {
                layout_job.append(
                    &output,
                    if show_icon { 10.0 } else { 0.0 },
                    TextFormat {
                        font_id: text_font_id,
                        color: text_color,
                        valign: Align::Center,
                        ..Default::default()
                    },
                );
            }

            let is_playing = self.cached.is_playing;
            let is_previous_enabled = self.cached.is_previous_enabled;
            let is_next_enabled = self.cached.is_next_enabled;
            let disabled_color = text_color.gamma_multiply(0.5);
            let is_reversed = matches!(config.alignment, Some(Alignment::Right));

            let prev_color = if is_previous_enabled {
                text_color
            } else {
                disabled_color
            };

            let next_color = if is_next_enabled {
                text_color
            } else {
                disabled_color
            };

            let play_pause_icon = if is_playing {
                egui_phosphor::regular::PAUSE
            } else {
                egui_phosphor::regular::PLAY
            };

            let show_label = |ui: &mut Ui| {
                if (show_icon || show_text)
                    && SelectableFrame::new(false)
                        .show(ui, |ui| {
                            let available_height = ui.available_height();
                            let mut custom_ui = CustomUi(ui);

                            custom_ui.add_sized_left_to_right(
                                Vec2::new(
                                    MAX_LABEL_WIDTH.load(Ordering::SeqCst) as f32,
                                    available_height,
                                ),
                                Label::new(layout_job.clone()).selectable(false).truncate(),
                            )
                        })
                        .on_hover_text(&output)
                        .clicked()
                {
                    self.toggle();
                }
            };

            let show_previous = |ui: &mut Ui| {
                if SelectableFrame::new(false)
                    .show(ui, |ui| {
                        ui.add(
                            Label::new(LayoutJob::simple(
                                egui_phosphor::regular::SKIP_BACK.to_string(),
                                icon_font_id.clone(),
                                prev_color,
                                100.0,
                            ))
                            .selectable(false),
                        )
                    })
                    .clicked()
                    && is_previous_enabled
                {
                    self.previous();
                }
            };

            let show_play_pause = |ui: &mut Ui| {
                if SelectableFrame::new(false)
                    .show(ui, |ui| {
                        ui.add(
                            Label::new(LayoutJob::simple(
                                play_pause_icon.to_string(),
                                icon_font_id.clone(),
                                text_color,
                                100.0,
                            ))
                            .selectable(false),
                        )
                    })
                    .on_hover_text(&output)
                    .clicked()
                {
                    self.toggle();
                }
            };

            let show_next = |ui: &mut Ui| {
                if SelectableFrame::new(false)
                    .show(ui, |ui| {
                        ui.add(
                            Label::new(LayoutJob::simple(
                                egui_phosphor::regular::SKIP_FORWARD.to_string(),
                                icon_font_id.clone(),
                                next_color,
                                100.0,
                            ))
                            .selectable(false),
                        )
                    })
                    .clicked()
                    && is_next_enabled
                {
                    self.next();
                }
            };

            config.apply_on_widget(false, ui, |ui| {
                if is_reversed {
                    // Right panel renders right-to-left, so reverse order
                    if show_controls {
                        show_next(ui);
                        show_play_pause(ui);
                        show_previous(ui);
                    }
                    show_label(ui);
                } else {
                    // Left/center panel renders left-to-right, normal order
                    show_label(ui);
                    if show_controls {
                        show_previous(ui);
                        show_play_pause(ui);
                        show_next(ui);
                    }
                }
            });
        }
    }
}
