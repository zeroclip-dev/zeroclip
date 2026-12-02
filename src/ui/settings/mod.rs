//! The Settings screen: a draft of the settings being edited, and the view that edits it. Save
//! validates and applies the draft; Revert throws it away. A Simple | Advanced switch at the top
//! picks the view: Simple is the few settings most people change, Advanced is the full list.

/// Wires a draft edit to a component callback: `bind!(cx, |d, v: &bool| d.x = *v)`.
macro_rules! bind {
    ($cx:expr, |$d:ident, $v:ident: $t:ty| $body:expr) => {
        $cx.listener(|this: &mut SettingsView, $v: $t, _, cx| {
            this.edit(cx, |$d: &mut Draft| {
                $body;
            })
        })
    };
}

mod draft;
mod simple;
mod widgets;

pub use draft::Draft;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, Context, FocusHandle, FontWeight, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, Render, Role, SharedString, StatefulInteractiveElement, Styled, Subscription,
    WeakEntity, Window, div, px, rgb,
};
use zc_core::control::Command;
use zc_core::hotkey::Key;
use zc_core::media::{Codec, ContainerFormat};
use zc_core::settings::{
    AAC_BITRATES_KBPS, AutoClipSettings, CaptureMode, DvrStorage, MIX_GAIN_DB, MicMode,
    StorageLayout, UiMode,
};

use super::components::{
    button::{button_ghost_icon, button_icon, button_icon_disabled},
    hotkey_field::{
        HotkeyFieldEvent, HotkeyFieldProps, ModifierFlags, RawCapture, handle_listening_key,
        hotkey_field,
    },
    number_stepper::number_stepper,
    save_bar::{SAVED_NOTICE_DURATION, SaveBarProps, save_bar},
    segmented::segmented,
    text_field::text_field,
    toggle::toggle,
};
use super::theme;
use super::{
    configured_audio_tracks, dvr_ram_megabytes, dvr_ring_megabytes, effective_ceiling,
    human_duration,
};
use crate::app::ZeroClipApp;
use draft::{
    FPS_PRESETS, HotkeySlot, SettingsSection, duplicate_hotkeys, fps_segment, is_two_column,
    ring_dir_text,
};
use simple::{
    MAX_MINUTES, MIN_MINUTES, QUALITIES, bitrate_reference, buffer_bitrate_bps, current_quality,
    minutes_from_buffer_secs, probe_free_space, quality_line, storage_line,
};
use widgets::{
    info_row, labels, nav_item, page_header, resolution_row, section_block, setting_row, stepper,
    toggle_row, update_now_row, warn_row,
};

const MIC_POLL: Duration = Duration::from_secs(2);
const FREE_SPACE_TTL: Duration = Duration::from_secs(5);
/// Brief grace window after committing a hotkey before resuming global Raw Input matching, so the
/// concurrent `WM_INPUT` event for that exact key press cannot fire the old/bound action.
const HOTKEY_RESUME_GRACE: Duration = Duration::from_millis(150);
/// How long a GPUI key-down waits for its raw twin before the toolkit fallback commits it.
const GPUI_KEY_DEFER: Duration = Duration::from_millis(60);

/// Maximum content column width in Advanced view.
const CONTENT_MAX_W: f32 = 760.0;
/// Maximum centered width in Simple view.
const SIMPLE_MAX_W: f32 = 680.0;

pub struct SettingsView {
    app: WeakEntity<ZeroClipApp>,
    /// Text-field focus handles: output folder (0) and ffmpeg path (1). Made on the first render.
    text_focus: Vec<FocusHandle>,
    /// Focus handles for the five hotkey capture buttons, indexed by [`HotkeySlot::index`].
    hotkey_focus: Vec<FocusHandle>,
    /// Which hotkey field is currently listening for a key or mouse button, if any.
    listening: Option<HotkeySlot>,
    /// Live modifiers held while `listening` is active.
    held_modifiers: ModifierFlags,
    /// Raw-key chord builder for the current listening session (engine `CaptureKey` events).
    raw: RawCapture,
    /// Short hint shown under one hotkey field when an unsupported key was pressed.
    hotkey_hint: Option<(HotkeySlot, SharedString)>,
    /// Whether the engine currently has global hotkey dispatch suspended.
    hotkeys_suspended: bool,
    /// Bumped on every capture start/stop so stale grace timers never unsuspend a new capture.
    suspend_gen: u64,
    /// Blur, window-activation, and keystroke-interception subscriptions.
    subscriptions: Vec<Subscription>,
    /// A repaint is already scheduled for the microphone re-list.
    polling: bool,
    /// True while `zc_audio::list_microphones()` is running on a background thread.
    mic_refresh_in_flight: bool,
    /// Path currently being probed for `seek_penalty` in the background.
    ring_probe_in_flight: Option<String>,
    /// Cached free bytes on the Simple-view output drive: `(dir, sampled_at, free_bytes)`.
    free_space_cache: Option<(PathBuf, Instant, Option<u64>)>,
    /// Output dir currently being probed for free space in the background.
    free_space_in_flight: Option<PathBuf>,
    /// Timestamp of the last successful save from this screen, for transient confirmation copy.
    saved_notice_at: Option<Instant>,
    /// Active section in Advanced view.
    section: SettingsSection,
}

impl SettingsView {
    pub fn new(app: WeakEntity<ZeroClipApp>) -> Self {
        Self {
            app,
            text_focus: Vec::new(),
            hotkey_focus: Vec::new(),
            listening: None,
            held_modifiers: ModifierFlags::default(),
            raw: RawCapture::default(),
            hotkey_hint: None,
            hotkeys_suspended: false,
            suspend_gen: 0,
            subscriptions: Vec::new(),
            polling: false,
            mic_refresh_in_flight: false,
            ring_probe_in_flight: None,
            free_space_cache: None,
            free_space_in_flight: None,
            saved_notice_at: None,
            section: SettingsSection::default(),
        }
    }

    /// Changes the draft and repaints.
    fn edit(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut Draft)) {
        self.saved_notice_at = None;
        if let Some(app) = self.app.upgrade() {
            app.update(cx, |app, cx| {
                f(&mut app.draft);
                cx.notify();
            });
        }
        cx.notify();
    }

    fn save_changes(&mut self, cx: &mut Context<Self>) {
        self.stop_listening(false, cx);
        let Some(app_entity) = self.app.upgrade() else {
            return;
        };
        let saved_ok = app_entity.update(cx, |app, cx| {
            let ok = app.save_settings();
            cx.notify();
            ok
        });
        if saved_ok {
            let now = Instant::now();
            self.saved_notice_at = Some(now);
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(SAVED_NOTICE_DURATION).await;
                let _ = this.update(cx, |this, cx| {
                    if this.saved_notice_at == Some(now) {
                        this.saved_notice_at = None;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        cx.notify();
    }

    fn revert_changes(&mut self, cx: &mut Context<Self>) {
        self.stop_listening(false, cx);
        self.saved_notice_at = None;
        if let Some(app) = self.app.upgrade() {
            app.update(cx, |app, cx| {
                let prev_mics = app.draft.mics.clone();
                let prev_mics_listed = app.draft.mics_listed;
                let prev_monitors = app.draft.monitors.clone();
                let prev_ring_drive = app.draft.ring_drive.clone();
                let mut next = Draft::from_settings(&app.settings);
                next.mics = prev_mics;
                next.mics_listed = prev_mics_listed;
                next.monitors = prev_monitors;
                next.ring_drive = prev_ring_drive;
                app.draft = next;
                cx.notify();
            });
        }
        cx.notify();
    }

    fn refresh_mics_async(&mut self, cx: &mut Context<Self>) {
        if self.mic_refresh_in_flight {
            return;
        }
        self.mic_refresh_in_flight = true;
        cx.spawn(async move |this, cx| {
            let mics = cx.background_executor().spawn(async { zc_audio::list_microphones() }).await;
            let _ = this.update(cx, |this, cx| {
                this.mic_refresh_in_flight = false;
                if let Some(app) = this.app.upgrade() {
                    app.update(cx, |app, cx| {
                        app.draft.mics = mics;
                        app.draft.mics_listed = Instant::now();
                        cx.notify();
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn probe_ring_drive_async(&mut self, dir: String, cx: &mut Context<Self>) {
        if self.ring_probe_in_flight.as_deref() == Some(dir.as_str()) {
            return;
        }
        self.ring_probe_in_flight = Some(dir.clone());
        let probe_dir = dir.clone();
        cx.spawn(async move |this, cx| {
            let hdd = cx
                .background_executor()
                .spawn(async move {
                    zc_win::drive::seek_penalty(std::path::Path::new(&probe_dir))
                        .ok()
                        .flatten()
                        .unwrap_or(false)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.ring_probe_in_flight.as_deref() == Some(dir.as_str()) {
                    this.ring_probe_in_flight = None;
                }
                if let Some(app) = this.app.upgrade() {
                    app.update(cx, |app, cx| {
                        app.draft.ring_drive = Some((dir, hdd));
                        cx.notify();
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn cached_free_space(&mut self, dir: &std::path::Path, cx: &mut Context<Self>) -> Option<u64> {
        let fresh = self
            .free_space_cache
            .as_ref()
            .filter(|(p, at, _)| p == dir && at.elapsed() < FREE_SPACE_TTL);
        if let Some((_, _, bytes)) = fresh {
            return *bytes;
        }
        if self.free_space_in_flight.as_deref() != Some(dir) {
            let target = dir.to_path_buf();
            self.free_space_in_flight = Some(target.clone());
            cx.spawn(async move |this, cx| {
                let probe_path = target.clone();
                let bytes = cx
                    .background_executor()
                    .spawn(async move { probe_free_space(&probe_path) })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this.free_space_in_flight.as_deref() == Some(target.as_path()) {
                        this.free_space_in_flight = None;
                    }
                    this.free_space_cache = Some((target, Instant::now(), bytes));
                    cx.notify();
                });
            })
            .detach();
        }
        self.free_space_cache
            .as_ref()
            .and_then(|(p, _, bytes)| (p == dir).then_some(*bytes))
            .flatten()
    }

    fn set_engine_hotkeys_suspended(&mut self, suspended: bool, cx: &mut Context<Self>) {
        if self.hotkeys_suspended == suspended {
            return;
        }
        self.hotkeys_suspended = suspended;
        if let Some(app) = self.app.upgrade() {
            app.update(cx, |app, _| app.send(Command::SetHotkeysSuspended(suspended)));
        }
    }

    fn start_listening(&mut self, slot: HotkeySlot, held: Option<Key>, cx: &mut Context<Self>) {
        self.suspend_gen = self.suspend_gen.wrapping_add(1);
        self.listening = Some(slot);
        self.held_modifiers = ModifierFlags::default();
        self.raw = RawCapture::begin(held);
        self.hotkey_hint = None;
        self.set_engine_hotkeys_suspended(true, cx);
        cx.notify();
    }

    /// Whether a hotkey field is listening (and so global hotkeys are suspended).
    pub fn is_listening(&self) -> bool {
        self.listening.is_some()
    }

    /// Ends a listening session at once because the screen was left. Without this, switching tabs
    /// by any route other than a click on the field's own blur would leave hotkeys suspended.
    pub fn leave(&mut self, cx: &mut Context<Self>) {
        self.stop_listening(false, cx);
    }

    fn stop_listening(&mut self, with_grace: bool, cx: &mut Context<Self>) {
        if self.listening.is_none() {
            return;
        }
        self.listening = None;
        self.held_modifiers = ModifierFlags::default();
        self.hotkey_hint = None;
        self.suspend_gen = self.suspend_gen.wrapping_add(1);
        if with_grace {
            let generation = self.suspend_gen;
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(HOTKEY_RESUME_GRACE).await;
                let _ = this.update(cx, |this, cx| {
                    if this.suspend_gen == generation && this.listening.is_none() {
                        this.set_engine_hotkeys_suspended(false, cx);
                    }
                });
            })
            .detach();
        } else {
            self.set_engine_hotkeys_suspended(false, cx);
        }
        cx.notify();
    }

    /// A raw key/button transition from the engine (`EngineEvent::CaptureKey`, sent while hotkeys
    /// are suspended). Builds the chord from true virtual-key codes.
    pub fn on_capture_key(&mut self, key: Key, down: bool, cx: &mut Context<Self>) {
        let Some(slot) = self.listening else { return };
        if !self.raw.seen {
            self.raw.seed(self.held_modifiers); // modifiers GPUI saw before the first raw event
        }
        match self.raw.push(key, down, slot.optional()) {
            Some(HotkeyFieldEvent::ModifiersChanged(mods)) => {
                self.held_modifiers = mods;
                cx.notify();
            }
            Some(event) => self.on_hotkey_event(slot, event, cx),
            None => {}
        }
    }

    fn on_hotkey_event(
        &mut self,
        slot: HotkeySlot,
        event: HotkeyFieldEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            HotkeyFieldEvent::StartListening { held } => self.start_listening(slot, held, cx),
            HotkeyFieldEvent::GpuiKey { key, mods, is_held } => {
                // Raw events own the chord once they flow; this is only the no-engine fallback.
                if self.listening != Some(slot) || self.raw.seen {
                    return;
                }
                match handle_listening_key(&key, mods, is_held, slot.optional()) {
                    Some(HotkeyFieldEvent::Cancelled) => self.stop_listening(false, cx),
                    Some(event) => {
                        // The raw event for this same press may still be in flight; give it a
                        // head start so a key is never committed twice or as the wrong key.
                        let generation = self.suspend_gen;
                        cx.spawn(async move |this, cx| {
                            cx.background_executor().timer(GPUI_KEY_DEFER).await;
                            let _ = this.update(cx, |this, cx| {
                                if this.suspend_gen == generation && !this.raw.seen {
                                    this.on_hotkey_event(slot, event, cx);
                                }
                            });
                        })
                        .detach();
                    }
                    None => {}
                }
            }
            HotkeyFieldEvent::Captured(chord) => {
                self.edit(cx, |d| slot.set(d, chord));
                self.stop_listening(true, cx);
            }
            HotkeyFieldEvent::Cleared => {
                self.edit(cx, |d| slot.set(d, String::new()));
                self.stop_listening(true, cx);
            }
            HotkeyFieldEvent::Cancelled => {
                if self.listening == Some(slot) {
                    self.stop_listening(false, cx);
                }
            }
            HotkeyFieldEvent::InvalidKey(msg) => {
                if self.listening == Some(slot) {
                    self.hotkey_hint = Some((slot, msg.into()));
                    cx.notify();
                }
            }
            HotkeyFieldEvent::ModifiersChanged(mods) => {
                if self.listening == Some(slot) && !self.raw.seen && self.held_modifiers != mods {
                    self.held_modifiers = mods;
                    cx.notify();
                }
            }
        }
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(app) = self.app.upgrade() else { return div() };
        if self.hotkey_focus.is_empty() {
            self.text_focus = (0..2).map(|_| cx.focus_handle()).collect();
            self.hotkey_focus = (0..HotkeySlot::ALL.len()).map(|_| cx.focus_handle()).collect();
            for slot in HotkeySlot::ALL {
                let handle = self.hotkey_focus[slot.index()].clone();
                self.subscriptions.push(cx.on_blur(&handle, window, move |this, _, cx| {
                    if this.listening == Some(slot) {
                        this.stop_listening(false, cx);
                    }
                }));
            }
            self.subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
                if !window.is_window_active() && this.listening.is_some() {
                    this.stop_listening(false, cx);
                }
            }));
            // While a hotkey field is listening, prevent window-level GPUI keybindings (like
            // F11 -> ToggleFullscreen) from intercepting the key before `on_key_down` sees it.
            let weak = cx.weak_entity();
            self.subscriptions.push(cx.intercept_keystrokes(move |_, _, cx| {
                if weak.upgrade().is_some_and(|view| view.read(cx).listening.is_some()) {
                    cx.stop_propagation();
                }
            }));
        }
        // Hot-plug: re-list microphones while this screen is open, so a new one appears by itself.
        if !self.polling {
            self.polling = true;
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(MIC_POLL).await;
                let _ = this.update(cx, |this, cx| {
                    this.polling = false;
                    cx.notify();
                });
            })
            .detach();
        }
        let (
            default_dir,
            output_dir,
            mics_stale,
            ring_probe_dir,
            d,
            saved,
            update_state,
            ffmpeg_downloading,
        ) = {
            let a = app.read(cx);
            let default_dir = a.paths.default_output_dir.display().to_string();
            let d = &a.draft;
            let mics_stale = d.mics_listed.elapsed() >= MIC_POLL;
            let ring_probe_dir = (d.settings.dvr.storage == DvrStorage::Disk)
                .then(|| ring_dir_text(d, &default_dir))
                .filter(|dir| d.ring_drive.as_ref().is_none_or(|(probed, _)| probed != dir));
            (
                default_dir,
                a.output_dir(),
                mics_stale,
                ring_probe_dir,
                d.clone(),
                a.settings.clone(),
                a.update.clone(),
                a.ffmpeg_downloading,
            )
        };
        if mics_stale {
            self.refresh_mics_async(cx);
        }
        if let Some(dir) = ring_probe_dir {
            self.probe_ring_drive_async(dir, cx);
        }
        let dirty = d.is_dirty(&saved);
        let wide = is_two_column(f32::from(window.viewport_size().width));
        let pad_x = if wide { 24. } else { 16. };
        let path_w = if wide { 300. } else { 230. };
        let (video, audio, dvr) = (&d.settings.video, &d.settings.audio, &d.settings.dvr);

        // Text fields first: each holds `cx` only while it is built.
        let field = |ix: usize,
                     id: &'static str,
                     aria: &'static str,
                     value: &str,
                     ph: &str,
                     width: f32,
                     set: fn(&mut Draft, &str)| {
            text_field(
                id,
                &self.text_focus[ix],
                window,
                value,
                ph,
                width,
                cx.listener(move |this, v: &String, _, cx| this.edit(cx, |d| set(d, v))),
            )
            .tab_stop(true)
            .role(Role::TextInput)
            .aria_label(aria)
        };
        let f_out =
            field(0, "f-out", "Output folder", &d.output_dir, &default_dir, path_w, |d, v| {
                d.output_dir = v.to_owned()
            });
        let browse = button_icon("f-out-browse", "folder-open", "Browse").on_click(cx.listener(
            |_, _, _, cx| {
                crate::app::pick_folder(cx, |this: &mut Self, dir, cx| {
                    this.edit(cx, |d| d.output_dir = dir.display().to_string());
                });
            },
        ));
        let f_out = div().flex().flex_row().items_center().gap_2().child(f_out).child(browse);
        let (dup_warnings, dup_flags) = duplicate_hotkeys(&d);
        let hotkey_view = cx.entity();
        let listening = self.listening;
        let held_modifiers = self.held_modifiers;
        let hotkey_hint = self.hotkey_hint.clone();
        let hotkey = |slot: HotkeySlot| {
            let view = hotkey_view.clone();
            let is_listening = listening == Some(slot);
            let hint =
                hotkey_hint.as_ref().and_then(|(s, msg)| (*s == slot).then_some(msg.as_ref()));
            hotkey_field(
                HotkeyFieldProps {
                    id: slot.id(),
                    action_label: slot.action_label(),
                    value: slot.get(&d),
                    optional: slot.optional(),
                    listening: is_listening,
                    held_modifiers: if is_listening {
                        held_modifiers
                    } else {
                        ModifierFlags::default()
                    },
                    duplicate: dup_flags[slot.index()],
                    hint,
                },
                &self.hotkey_focus[slot.index()],
                move |event, _, cx| {
                    view.update(cx, |this, cx| this.on_hotkey_event(slot, event, cx));
                },
            )
        };
        let f_save = hotkey(HotkeySlot::SaveClip);
        let f_rec = hotkey(HotkeySlot::ToggleRecording);
        let f_shot = hotkey(HotkeySlot::Screenshot);
        let f_mark = hotkey(HotkeySlot::Bookmark);
        let f_ptt = hotkey(HotkeySlot::PushToTalk);
        let f_ffmpeg = field(
            1,
            "f-ffmpeg",
            "ffmpeg path",
            &d.ffmpeg_path,
            "Next to ZeroClip, then PATH",
            path_w + 60.,
            |d, v| d.ffmpeg_path = v.to_owned(),
        );

        let header = page_header(saved.ui_mode, wide, cx);
        let saved_recently =
            !dirty && self.saved_notice_at.is_some_and(|t| t.elapsed() < SAVED_NOTICE_DURATION);
        let issue_count = if dirty { d.problems.len() } else { 0 };
        let bar = save_bar(
            SaveBarProps {
                dirty,
                summary: dirty.then_some("Unsaved changes".into()),
                saved_recently,
                issue_count,
                problems: d.problems.clone(),
                pad_x,
                max_width: None,
            },
            cx.listener(|this, _, _, cx| this.save_changes(cx)),
            cx.listener(|this, _, _, cx| this.revert_changes(cx)),
        );

        if saved.ui_mode == UiMode::Simple {
            let minutes = minutes_from_buffer_secs(d.settings.profiles.default.buffer_secs);
            let bitrate = buffer_bitrate_bps(
                d.settings.video.max_bitrate_kbps,
                d.settings.audio.bitrate_kbps,
            );
            let free = self.cached_free_space(&output_dir, cx);
            let line = storage_line(minutes, bitrate, free);

            // The number sits inside the sentence, so the heading reads "Clip the last 20 minutes".
            let number = number_stepper(
                "simple-minutes",
                f64::from(minutes),
                stepper(MIN_MINUTES, MAX_MINUTES, 1., "", true),
                bind!(cx, |d, v: &f64| d.settings.profiles.default.buffer_secs = (*v as u32) * 60),
            );
            let storage_note: AnyElement = if line.too_small {
                div()
                    .px_3()
                    .py_2()
                    .rounded(px(theme::RADIUS_MD))
                    .bg(rgb(theme::DANGER_SOFT))
                    .border_1()
                    .border_color(rgb(theme::DANGER_BORDER))
                    .text_size(px(theme::TEXT_CAPTION))
                    .text_color(rgb(theme::DANGER))
                    .child(line.text)
                    .into_any_element()
            } else {
                theme::caption(line.text).into_any_element()
            };
            let intro = div()
                .p_5()
                .rounded(px(theme::RADIUS))
                .bg(rgb(theme::CARD))
                .border_1()
                .border_color(rgb(theme::BORDER))
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_3()
                        .text_size(px(18.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme::FG))
                        .child("Clip the last")
                        .child(number)
                        .child("minutes"),
                )
                .child(storage_note);

            let v = &d.settings.video;
            let quality_ix = current_quality(v.fps, v.min_bitrate_kbps, v.max_bitrate_kbps);
            let quality_hint = quality_ix.map_or_else(
                || {
                    format!(
                        "Custom: {} fps, up to {} Mbps: {}. Pick a preset to replace it, or edit in Advanced.",
                        v.fps,
                        v.max_bitrate_kbps / 1_000,
                        bitrate_reference(v.max_bitrate_kbps)
                    )
                },
                |i| quality_line(&QUALITIES[i]),
            );
            let quality = section_block(
                "Quality",
                "Frame rate and bitrate preset used for clips and recordings.",
                vec![
                    setting_row(
                        "Video preset",
                        quality_hint,
                        segmented(
                            "simple-quality",
                            QUALITIES.iter().map(|q| q.label.into()).collect(),
                            quality_ix,
                            true,
                            bind!(cx, |d, i: &usize| {
                                let q = &QUALITIES[*i];
                                d.settings.video.fps = q.fps;
                                d.settings.video.min_bitrate_kbps = q.min_kbps;
                                d.settings.video.max_bitrate_kbps = q.max_kbps;
                            }),
                        ),
                    ),
                    resolution_row("simple-resolution", v.resolution, cx),
                ],
            );

            let recording = section_block(
                "Storage",
                "Where saved clips, recordings, and screenshots are written.",
                vec![setting_row("Output folder", "Leave empty to use the default folder.", f_out)],
            );

            let mut simple_hotkey_rows = vec![
                setting_row("Save clip", "Save the rolling buffer to a clip.", f_save),
                setting_row("Start or stop recording", "Toggle a full-session recording.", f_rec),
                setting_row("Screenshot", "Capture a still image.", f_shot),
                setting_row("Bookmark", "Drop a timestamp marker.", f_mark),
            ];
            for warning in &dup_warnings {
                simple_hotkey_rows.push(warn_row(warning.clone()));
            }
            let hotkeys = section_block(
                "Hotkeys",
                "Click a shortcut and press the keys or mouse side button you want. Press Esc to cancel.",
                simple_hotkey_rows,
            );

            let app_sec = section_block(
                "App",
                "Startup, tray behavior, and on-screen notifications.",
                vec![
                    toggle_row(
                        "start-win",
                        "Start with Windows",
                        "Launch ZeroClip in the system tray when you sign in.",
                        d.settings.app.start_with_windows,
                        true,
                        bind!(cx, |d, v: &bool| d.settings.app.start_with_windows = *v),
                    ),
                    toggle_row(
                        "close-tray",
                        "Close to tray",
                        "Keep ZeroClip running in the tray when you close this window.",
                        d.settings.app.close_to_tray,
                        true,
                        bind!(cx, |d, v: &bool| d.settings.app.close_to_tray = *v),
                    ),
                    toggle_row(
                        "toasts",
                        "Clip toasts",
                        "Show a brief notification card when a clip or screenshot is saved.",
                        d.settings.overlay_toasts,
                        true,
                        bind!(cx, |d, v: &bool| d.settings.overlay_toasts = *v),
                    ),
                    toggle_row(
                        "check-updates",
                        "Check for updates",
                        "Look for a newer release at startup and once a day. Installing is always your click.",
                        d.settings.updates.check,
                        true,
                        bind!(cx, |d, v: &bool| d.settings.updates.check = *v),
                    ),
                    update_now_row(&update_state, cx),
                ],
            );

            return div()
                .size_full()
                .flex()
                .flex_col()
                .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
                    let k = &ev.keystroke;
                    if k.modifiers.control && k.key == "s" && dirty {
                        cx.stop_propagation();
                        this.save_changes(cx);
                    }
                }))
                .child(header)
                .child(
                    div()
                        .id("settings-scroll")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .px(px(if wide { 24. } else { 16. }))
                        .py_5()
                        .child(
                            div()
                                .w_full()
                                .max_w(px(SIMPLE_MAX_W))
                                .mx_auto()
                                .flex()
                                .flex_col()
                                .gap_6()
                                .child(intro)
                                .child(quality)
                                .child(recording)
                                .child(hotkeys)
                                .child(app_sec)
                                .child(div().h(px(8.))),
                        ),
                )
                .child(bar);
        }

        // Advanced view: render only the active section's cards in the content pane.
        let content_sections: Vec<AnyElement> = match self.section {
            SettingsSection::Capture => {
                let screen_on = video.capture_mode == CaptureMode::Screen;
                let mut monitor_opts = labels(["Primary display"]);
                monitor_opts.extend(d.monitors.iter().map(|m| SharedString::from(m.name.clone())));
                let monitor_sel = match video.monitor {
                    None => Some(0),
                    Some(i) => d.monitors.iter().position(|m| m.index == i).map(|p| p + 1),
                };
                let monitor_lost = video.monitor.filter(|_| monitor_sel.is_none());
                let codecs = [None, Some(Codec::Av1), Some(Codec::Hevc), Some(Codec::H264)];
                let refresh: AnyElement = if screen_on {
                    button_icon("monitor-refresh", "refresh", "Refresh")
                        .on_click(cx.listener(|_, _, _, cx| {
                            cx.spawn(async move |this, cx| {
                                let monitors = cx
                                    .background_executor()
                                    .spawn(async { zc_video::capture::list_monitors() })
                                    .await;
                                let _ = this.update(cx, |this, cx| {
                                    if let Some(app) = this.app.upgrade() {
                                        app.update(cx, |app, cx| {
                                            app.draft.monitors = monitors;
                                            cx.notify();
                                        });
                                    }
                                    cx.notify();
                                });
                            })
                            .detach();
                        }))
                        .into_any_element()
                } else {
                    button_icon_disabled("monitor-refresh", "refresh", "Refresh")
                        .aria_label("Refresh displays")
                        .into_any_element()
                };
                let fps_sel = fps_segment(video.fps, d.fps_custom);

                let mut video_rows: Vec<AnyElement> = vec![
                    setting_row(
                        "Capture source",
                        if screen_on {
                            "Captures everything visible on the chosen display."
                        } else {
                            "Captures fullscreen games using your Default profile, plus any games configured on the Profiles tab."
                        },
                        segmented(
                            "capture",
                            labels(["Game only", "Entire screen"]),
                            Some(usize::from(screen_on)),
                            true,
                            bind!(cx, |d, i: &usize| d.settings.video.capture_mode =
                                if *i == 0 { CaptureMode::Game } else { CaptureMode::Screen }),
                        ),
                    ),
                    setting_row(
                        "Display",
                        "Applies when recording starts. Changing it mid-recording stops that recording.",
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(segmented(
                                "monitor",
                                monitor_opts,
                                monitor_sel,
                                screen_on,
                                bind!(cx, |d, i: &usize| d.settings.video.monitor = i
                                    .checked_sub(1)
                                    .and_then(|p| d.monitors.get(p))
                                    .map(|m| m.index)),
                            ))
                            .child(refresh),
                    ),
                ];
                if let Some(lost_ix) = monitor_lost {
                    video_rows.push(warn_row(format!("Display {} is not connected.", lost_ix + 1)));
                }
                video_rows.push(setting_row(
                    "Codec",
                    "Hardware encoder used by your GPU.",
                    segmented(
                        "codec",
                        labels(["Auto", "AV1", "HEVC", "H.264"]),
                        codecs.iter().position(|c| *c == video.codec),
                        true,
                        bind!(cx, |d, i: &usize| d.settings.video.codec =
                            [None, Some(Codec::Av1), Some(Codec::Hevc), Some(Codec::H264)][*i]),
                    ),
                ));
                video_rows.push(resolution_row("resolution", video.resolution, cx));
                video_rows.push(setting_row(
                    "Frame rate",
                    "Target capture frame rate.",
                    segmented(
                        "fps-preset",
                        labels(["30", "60", "120", "Custom"]),
                        Some(fps_sel),
                        true,
                        bind!(cx, |d, i: &usize| match FPS_PRESETS.get(*i) {
                            Some(p) => {
                                d.settings.video.fps = *p;
                                d.fps_custom = false;
                            }
                            None => d.fps_custom = true,
                        }),
                    ),
                ));
                if fps_sel == FPS_PRESETS.len() {
                    video_rows.push(setting_row(
                        "Custom frame rate",
                        "Allowed range: 1 to 240 fps.",
                        number_stepper(
                            "fps",
                            f64::from(video.fps),
                            stepper(1., 240., 1., " fps", true),
                            bind!(cx, |d, v: &f64| d.settings.video.fps = *v as u32),
                        ),
                    ));
                }
                video_rows.extend([
                    setting_row(
                        "Minimum bitrate (VBR)",
                        "Lower bitrate floor during quiet scenes.",
                        number_stepper(
                            "minbr",
                            f64::from(video.min_bitrate_kbps),
                            stepper(500., 100_000., 500., " kbps", true),
                            bind!(cx, |d, v: &f64| d.settings.video.min_bitrate_kbps = *v as u32),
                        ),
                    ),
                    setting_row(
                        "Maximum bitrate (VBR)",
                        format!(
                            "Peak bitrate for fast motion and high detail: {}.",
                            bitrate_reference(video.max_bitrate_kbps)
                        ),
                        number_stepper(
                            "maxbr",
                            f64::from(video.max_bitrate_kbps),
                            stepper(500., 100_000., 500., " kbps", true),
                            bind!(cx, |d, v: &f64| d.settings.video.max_bitrate_kbps = *v as u32),
                        ),
                    ),
                    setting_row(
                        "Keyframe interval",
                        "Also sets the trim precision in the editor.",
                        number_stepper(
                            "kf",
                            f64::from(video.keyframe_interval_ms),
                            stepper(500., 4_000., 50., " ms", true),
                            bind!(cx, |d, v: &f64| d.settings.video.keyframe_interval_ms =
                                *v as u32),
                        ),
                    ),
                    toggle_row(
                        "cursor",
                        "Capture mouse cursor",
                        "Include the Windows pointer in captured footage.",
                        video.capture_cursor,
                        true,
                        bind!(cx, |d, v: &bool| d.settings.video.capture_cursor = *v),
                    ),
                ]);

                let profiles = &d.settings.profiles;
                let max_kbps = video.max_bitrate_kbps;
                let mut dvr_rows: Vec<AnyElement> = vec![
                    toggle_row(
                        "dvr-on",
                        "Rolling DVR buffer",
                        "Continuously buffer recent gameplay so you can save clips on demand.",
                        dvr.enabled,
                        true,
                        bind!(cx, |d, v: &bool| d.settings.dvr.enabled = *v),
                    ),
                    setting_row(
                        "Buffer location",
                        "SSD recommended for disk mode; uses almost no RAM.",
                        segmented(
                            "dvr-storage",
                            labels(["RAM", "Disk (SSD)"]),
                            Some(usize::from(dvr.storage == DvrStorage::Disk)),
                            true,
                            bind!(cx, |d, i: &usize| d.settings.dvr.storage =
                                if *i == 0 { DvrStorage::Ram } else { DvrStorage::Disk }),
                        ),
                    ),
                    setting_row(
                        "Merge saves within",
                        "Saving again within this many seconds extends the previous clip into one file with a bookmark at each save. 0 turns it off.",
                        number_stepper(
                            "merge-secs",
                            f64::from(dvr.merge_window_secs),
                            stepper(0., 300., 5., " s", true),
                            bind!(cx, |d, v: &f64| d.settings.dvr.merge_window_secs = *v as u32),
                        ),
                    ),
                ];
                let audio_tracks = configured_audio_tracks(&d.settings);
                let keyframe_interval = video.keyframe_interval();
                if dvr.storage == DvrStorage::Disk {
                    let dir = ring_dir_text(&d, &default_dir);
                    let on_hdd = d.ring_drive.as_ref().is_some_and(|(p, hdd)| *p == dir && *hdd);
                    let longest = profiles
                        .games
                        .iter()
                        .map(|g| g.buffer_secs)
                        .chain([profiles.default.buffer_secs])
                        .max()
                        .unwrap_or_default();
                    dvr_rows.push(info_row(format!(
                        "The ring file, sized for your longest profile ({}), takes about {} MB in {dir}. Applies when ZeroClip restarts.",
                        human_duration(zc_core::Hns::from_secs(i64::from(longest))),
                        dvr_ring_megabytes(
                            longest,
                            keyframe_interval,
                            max_kbps,
                            audio.bitrate_kbps,
                            audio_tracks,
                        ),
                    )));
                    if on_hdd {
                        dvr_rows.push(warn_row(
                            "That folder is on a hard disk. Constant buffer writes can make games stutter; pick an SSD.",
                        ));
                    }
                } else {
                    let ceiling = effective_ceiling(dvr.ram_ceiling_mib);
                    let ceiling_helper = if ceiling.from_system_ram {
                        format!(
                            "Capped at {} MiB (5% of your system RAM), which is the limit in use.",
                            ceiling.mib
                        )
                    } else {
                        "Maximum RAM reserved for the rolling video buffer.".to_owned()
                    };
                    dvr_rows.push(setting_row(
                        "Memory limit",
                        ceiling_helper,
                        number_stepper(
                            "ram",
                            f64::from(dvr.ram_ceiling_mib),
                            stepper(64., 16_384., 64., " MiB", true),
                            bind!(cx, |d, v: &f64| d.settings.dvr.ram_ceiling_mib = *v as u32),
                        ),
                    ));
                    dvr_rows.push(info_row(format!(
                        "Buffer length is set per game on the Profiles tab. Default ({}) needs about {} MB at maximum bitrate.",
                        human_duration(profiles.default.buffer()),
                        dvr_ram_megabytes(
                            profiles.default.buffer_secs,
                            keyframe_interval,
                            max_kbps,
                            audio.bitrate_kbps,
                            audio_tracks,
                        ),
                    )));
                }

                vec![
                    section_block(
                        "Video capture",
                        "Choose what ZeroClip captures and how your GPU encodes it.",
                        video_rows,
                    ),
                    section_block(
                        "DVR buffer",
                        "Control how recent gameplay is kept in memory or on disk.",
                        dvr_rows,
                    ),
                ]
            }

            SettingsSection::Audio => {
                let mic_on = audio.mic != MicMode::Off;
                let mut mic_opts = labels(["Windows default"]);
                mic_opts.extend(d.mics.iter().map(|m| SharedString::from(m.name.clone())));
                let mic_sel = match &audio.mic_device {
                    None => Some(0),
                    Some(id) => d.mics.iter().position(|m| &m.id == id).map(|p| p + 1),
                };
                let mic_lost = audio.mic_device.is_some() && mic_sel.is_none();
                let gain_lo = f64::from(*MIX_GAIN_DB.start());
                let gain_hi = f64::from(*MIX_GAIN_DB.end());

                let mut source_rows: Vec<AnyElement> = vec![
                    toggle_row(
                        "game-audio",
                        "Game audio (track 2)",
                        "Records only the focused game on Windows 11, keeping Discord and music out. Older Windows captures all system audio.",
                        audio.game_audio,
                        true,
                        bind!(cx, |d, v: &bool| d.settings.audio.game_audio = *v),
                    ),
                    setting_row(
                        "Microphone (track 3)",
                        "Recorded on its own track so you can mute or balance it later.",
                        segmented(
                            "mic",
                            labels(["Off", "Always on", "Push-to-talk"]),
                            Some(match audio.mic {
                                MicMode::Off => 0,
                                MicMode::AlwaysOn => 1,
                                MicMode::PushToTalk => 2,
                            }),
                            true,
                            bind!(cx, |d, i: &usize| d.settings.audio.mic =
                                [MicMode::Off, MicMode::AlwaysOn, MicMode::PushToTalk][*i]),
                        ),
                    ),
                    setting_row(
                        "Microphone device",
                        "New microphones appear automatically when plugged in.",
                        segmented(
                            "mic-device",
                            mic_opts,
                            mic_sel,
                            mic_on,
                            bind!(cx, |d, i: &usize| d.settings.audio.mic_device =
                                i.checked_sub(1).and_then(|p| d.mics.get(p)).map(|m| m.id.clone())),
                        ),
                    ),
                ];
                if mic_lost {
                    source_rows.push(warn_row("The chosen microphone is not connected."));
                }
                source_rows.extend([
                    toggle_row(
                        "mic-comp",
                        "Microphone compressor",
                        "Even out quiet and loud microphone levels automatically.",
                        audio.mic_compressor,
                        mic_on,
                        bind!(cx, |d, v: &bool| d.settings.audio.mic_compressor = *v),
                    ),
                    setting_row(
                        "AAC bitrate",
                        "Audio encoding bitrate used for every recorded track.",
                        // The Microsoft AAC encoder supports exactly these.
                        segmented(
                            "aac",
                            AAC_BITRATES_KBPS
                                .iter()
                                .map(|k| SharedString::from(format!("{k} kbps")))
                                .collect(),
                            AAC_BITRATES_KBPS.iter().position(|k| *k == audio.bitrate_kbps),
                            true,
                            bind!(cx, |d, i: &usize| d.settings.audio.bitrate_kbps =
                                AAC_BITRATES_KBPS[*i]),
                        ),
                    ),
                ]);

                let mix_rows = vec![
                    setting_row(
                        "Game level",
                        "Loudness of game audio in the Master track.",
                        number_stepper(
                            "gain-game",
                            f64::from(audio.mix_gain_db.game),
                            stepper(gain_lo, gain_hi, 1., " dB", audio.game_audio),
                            bind!(cx, |d, v: &f64| d.settings.audio.mix_gain_db.game = *v as f32),
                        ),
                    ),
                    setting_row(
                        "Microphone level",
                        "Loudness of your microphone in the Master track.",
                        number_stepper(
                            "gain-mic",
                            f64::from(audio.mix_gain_db.mic),
                            stepper(gain_lo, gain_hi, 1., " dB", mic_on),
                            bind!(cx, |d, v: &f64| d.settings.audio.mix_gain_db.mic = *v as f32),
                        ),
                    ),
                    info_row(
                        "Turning game audio or the microphone on or off, changing devices, or adjusting Master levels takes effect next time ZeroClip starts.",
                    ),
                ];

                vec![
                    section_block(
                        "Audio sources",
                        "Pick which audio tracks are recorded and how they are encoded.",
                        source_rows,
                    ),
                    section_block(
                        "Master track (track 1)",
                        "The live mix that media players and Discord play by default.",
                        mix_rows,
                    ),
                ]
            }

            SettingsSection::AutoClips => {
                let a = &d.settings.auto_clips;
                let on = a.enabled;
                let labels = |choices: &[u32], zero: &str, clocks: bool| -> Vec<SharedString> {
                    choices
                        .iter()
                        .map(|&c| match c {
                            0 => zero.to_owned().into(),
                            c if clocks => crate::ui::clock(c).into(),
                            c => format!("{c} sec").into(),
                        })
                        .collect()
                };
                let at = |choices: &[u32], now: u32| choices.iter().position(|&c| c == now);
                vec![
                    section_block(
                        "Auto clips",
                        "For all supported games. Choose the events for each game in Game profiles.",
                        vec![toggle_row(
                            "auto-master",
                            "Save clips by themselves",
                            "When a kill, an ace or another event happens, ZeroClip saves it from the replay buffer.",
                            on,
                            true,
                            bind!(cx, |d, v: &bool| d.settings.auto_clips.enabled = *v),
                        )],
                    ),
                    section_block(
                        "Save length",
                        format!(
                            "Each auto clip is about {} long.",
                            crate::ui::clock(a.before_secs + a.after_secs)
                        ),
                        vec![
                            setting_row(
                                "Before the event",
                                "",
                                segmented(
                                    "auto-before",
                                    labels(&AutoClipSettings::BEFORE_CHOICES, "None", true),
                                    at(&AutoClipSettings::BEFORE_CHOICES, a.before_secs),
                                    on,
                                    bind!(cx, |d, i: &usize| {
                                        d.settings.auto_clips.before_secs =
                                            AutoClipSettings::BEFORE_CHOICES[*i]
                                    }),
                                ),
                            ),
                            setting_row(
                                "After the event",
                                "",
                                segmented(
                                    "auto-after",
                                    labels(&AutoClipSettings::AFTER_CHOICES, "None", true),
                                    at(&AutoClipSettings::AFTER_CHOICES, a.after_secs),
                                    on,
                                    bind!(cx, |d, i: &usize| {
                                        d.settings.auto_clips.after_secs =
                                            AutoClipSettings::AFTER_CHOICES[*i]
                                    }),
                                ),
                            ),
                        ],
                    ),
                    section_block(
                        "Close events",
                        "So a streak isn't five clips. Events this close together are saved as one longer clip.",
                        vec![setting_row(
                            "Join events within",
                            "",
                            segmented(
                                "auto-join",
                                labels(&AutoClipSettings::JOIN_CHOICES, "Off", false),
                                at(&AutoClipSettings::JOIN_CHOICES, a.join_secs),
                                on,
                                bind!(cx, |d, i: &usize| {
                                    d.settings.auto_clips.join_secs =
                                        AutoClipSettings::JOIN_CHOICES[*i]
                                }),
                            ),
                        )],
                    ),
                    section_block(
                        "When a clip saves",
                        "What ZeroClip does after an auto clip is saved.",
                        vec![
                            toggle_row(
                                "auto-toast",
                                "Show a toast",
                                "Says which event saved it, for example \u{201c}Ace\u{201d}.",
                                a.toast,
                                on,
                                bind!(cx, |d, v: &bool| d.settings.auto_clips.toast = *v),
                            ),
                            {
                                let set = bind!(cx, |d, v: &bool| d.settings.auto_clips.sound = *v);
                                let sound = a.sound;
                                setting_row(
                                    "Play a sound",
                                    "A three-note chime, different from the one for a manual clip.",
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_3()
                                        .child(
                                            button_ghost_icon(
                                                "auto-sound-test",
                                                "volume-2",
                                                "Preview",
                                            )
                                            .on_click(
                                                |_, _, _| {
                                                    zc_win::chime::play(
                                                        zc_win::chime::Chime::AutoClip,
                                                    )
                                                },
                                            ),
                                        )
                                        .child({
                                            let mut sw = toggle("auto-sound", sound, on)
                                                .aria_label("Play a sound");
                                            if on {
                                                sw = sw
                                                    .on_click(move |_, w, cx| set(&!sound, w, cx));
                                            }
                                            sw
                                        }),
                                )
                            },
                        ],
                    ),
                ]
            }

            SettingsSection::Hotkeys => {
                let mut rows = vec![
                    setting_row(
                        "Save clip",
                        "Write the rolling DVR buffer to a clip file.",
                        f_save,
                    ),
                    setting_row(
                        "Start or stop recording",
                        "Begin or finish a full-session recording.",
                        f_rec,
                    ),
                    setting_row(
                        "Screenshot",
                        "Capture a still image of the current frame.",
                        f_shot,
                    ),
                    setting_row(
                        "Bookmark",
                        "Drop a timestamp marker in the current footage.",
                        f_mark,
                    ),
                    setting_row(
                        "Push-to-talk",
                        "Hold to unmute your microphone in push-to-talk mode. Press Backspace while setting to clear.",
                        f_ptt,
                    ),
                ];
                for warning in &dup_warnings {
                    rows.push(warn_row(warning.clone()));
                }
                rows.push(toggle_row(
                    "toasts",
                    "Save confirmation toasts",
                    "Show a brief overlay card when a clip, recording, or screenshot is saved.",
                    d.settings.overlay_toasts,
                    true,
                    bind!(cx, |d, v: &bool| d.settings.overlay_toasts = *v),
                ));
                vec![section_block(
                    "Global hotkeys",
                    "Click a shortcut and press the keys or mouse side button you want. Press Esc to cancel.",
                    rows,
                )]
            }

            SettingsSection::Storage => {
                let st = &d.settings.storage;
                vec![
                    section_block(
                        "Output and files",
                        "Choose where recordings are saved and how folders are organized.",
                        vec![
                            setting_row(
                                "Output folder",
                                "Leave empty to use the default Videos folder.",
                                f_out,
                            ),
                            setting_row(
                                "Organize by game",
                                "Keep every file together or group into per-game subfolders.",
                                segmented(
                                    "layout",
                                    labels(["One folder", "Folder per game"]),
                                    Some(usize::from(
                                        d.settings.recording.layout == StorageLayout::PerGame,
                                    )),
                                    true,
                                    bind!(cx, |d, i: &usize| d.settings.recording.layout =
                                        if *i == 1 {
                                            StorageLayout::PerGame
                                        } else {
                                            StorageLayout::Single
                                        }),
                                ),
                            ),
                            setting_row(
                                "Container",
                                "Crash-safe fragmented MP4 so power loss never corrupts footage.",
                                // Fragmented MP4 is the only container written. A settings
                                // file that still says Matroska shows no chip selected, and
                                // Settings::problems blocks saving it.
                                segmented(
                                    "container",
                                    labels(["Fragmented MP4 (.mp4)"]),
                                    (d.settings.recording.container
                                        == ContainerFormat::FragmentedMp4)
                                        .then_some(0),
                                    true,
                                    bind!(cx, |d, _i: &usize| d.settings.recording.container =
                                        ContainerFormat::FragmentedMp4),
                                ),
                            ),
                        ],
                    ),
                    section_block(
                        "Disk writes",
                        "Throttle background disk flushing on spinning hard drives.",
                        vec![
                            toggle_row(
                                "pace",
                                "Pace hard-disk writes",
                                "Write gently on hard disks so games don't stutter.",
                                st.pace_hdd_writes,
                                true,
                                bind!(cx, |d, v: &bool| d.settings.storage.pace_hdd_writes = *v),
                            ),
                            setting_row(
                                "Hard-disk write speed",
                                "Sustained write rate limit when saving to an HDD.",
                                number_stepper(
                                    "hdd",
                                    f64::from(st.hdd_write_mb_per_sec),
                                    stepper(5., 500., 5., " MB/s", true),
                                    bind!(cx, |d, v: &f64| {
                                        d.settings.storage.hdd_write_mb_per_sec = *v as u32
                                    }),
                                ),
                            ),
                            setting_row(
                                "Write chunk size",
                                "Amount of footage flushed to disk per write operation.",
                                number_stepper(
                                    "chunk",
                                    f64::from(st.write_chunk_mib),
                                    stepper(1., 64., 1., " MiB", true),
                                    bind!(cx, |d, v: &f64| {
                                        d.settings.storage.write_chunk_mib = *v as u32
                                    }),
                                ),
                            ),
                        ],
                    ),
                ]
            }

            SettingsSection::Advanced => vec![
                // Tray and startup
                section_block(
                    "App behavior",
                    "Control window closing and Windows startup behavior.",
                    vec![
                        toggle_row(
                            "close-tray",
                            "Close to tray",
                            "Hide to the system tray instead of quitting. Use the tray menu to quit.",
                            d.settings.app.close_to_tray,
                            true,
                            bind!(cx, |d, v: &bool| d.settings.app.close_to_tray = *v),
                        ),
                        toggle_row(
                            "start-win",
                            "Start with Windows",
                            "Launch ZeroClip silently in the system tray when you sign in.",
                            d.settings.app.start_with_windows,
                            true,
                            bind!(cx, |d, v: &bool| d.settings.app.start_with_windows = *v),
                        ),
                    ],
                ),
                section_block(
                    "Updates",
                    format!("ZeroClip v{}.", env!("CARGO_PKG_VERSION")),
                    vec![
                        toggle_row(
                            "check-updates",
                            "Check for updates",
                            "Look for a newer release at startup and once a day. Installing is always your click, and never while recording.",
                            d.settings.updates.check,
                            true,
                            bind!(cx, |d, v: &bool| d.settings.updates.check = *v),
                        ),
                        update_now_row(&update_state, cx),
                    ],
                ),
                section_block(
                    "Editor",
                    "External tools used for lossless stream-copy trimming.",
                    vec![
                        setting_row(
                            "ffmpeg location",
                            "Full path to ffmpeg.exe (ffprobe.exe beside it). Leave empty to search next to ZeroClip, then PATH.",
                            f_ffmpeg,
                        ),
                        toggle_row(
                            "gpu-encode",
                            "Encode on GPU",
                            "Frame-exact cuts use your NVIDIA, AMD or Intel video encoder when one works, so the CPU stays free. Off uses the CPU (slower, slightly smaller files).",
                            d.settings.editor.gpu_encode,
                            true,
                            bind!(cx, |d, v: &bool| d.settings.editor.gpu_encode = *v),
                        ),
                        setting_row(
                            "CPU encode threads",
                            "Cap on CPU threads when encoding on the CPU. 0 lets the encoder use every core.",
                            number_stepper(
                                "encode-threads",
                                f64::from(d.settings.editor.encode_threads),
                                stepper(0., 64., 1., "", !d.settings.editor.gpu_encode),
                                bind!(cx, |d, v: &f64| d.settings.editor.encode_threads =
                                    *v as u32),
                            ),
                        ),
                        setting_row(
                            "ffmpeg download",
                            "ZeroClip doesn't ship ffmpeg. This fetches the pinned GPL build from its upstream publisher, beside ZeroClip.",
                            if ffmpeg_downloading {
                                button_icon_disabled(
                                    "ffmpeg-download",
                                    "download",
                                    "Downloading...",
                                )
                                .into_any_element()
                            } else {
                                button_icon("ffmpeg-download", "download", "Download ffmpeg")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(app) = this.app.upgrade() {
                                            app.update(cx, |app, cx| app.download_ffmpeg(cx));
                                        }
                                    }))
                                    .into_any_element()
                            },
                        ),
                    ],
                ),
            ],
        };

        let nav_items: Vec<AnyElement> = SettingsSection::ALL
            .into_iter()
            .map(|item| nav_item(item, self.section == item, wide, cx).into_any_element())
            .collect();

        let scroll_content = div()
            .id(("settings-scroll", self.section as usize))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(if wide { 24. } else { 16. }))
            .py_5()
            .child(
                div()
                    .w_full()
                    .max_w(px(CONTENT_MAX_W))
                    .flex()
                    .flex_col()
                    .gap_6()
                    .children(content_sections)
                    .child(div().h(px(8.))),
            );

        let body: AnyElement = if wide {
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_row()
                .child(
                    div()
                        .id("settings-nav-vertical")
                        .role(Role::TabList)
                        .aria_label("Settings sections")
                        .w(px(196.))
                        .flex_none()
                        .py_5()
                        .pl_6()
                        .pr_3()
                        .border_r_1()
                        .border_color(rgb(theme::BORDER_SUBTLE))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .children(nav_items),
                )
                .child(scroll_content)
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .id("settings-nav-horizontal")
                        .role(Role::TabList)
                        .aria_label("Settings sections")
                        .px_4()
                        .py_2()
                        .bg(rgb(theme::BG))
                        .border_b_1()
                        .border_color(rgb(theme::BORDER_SUBTLE))
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap_1()
                        .children(nav_items),
                )
                .child(scroll_content)
                .into_any_element()
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
                let k = &ev.keystroke;
                if k.modifiers.control && k.key == "s" && dirty {
                    cx.stop_propagation();
                    this.save_changes(cx);
                }
            }))
            .child(header)
            .child(body)
            .child(bar)
    }
}
