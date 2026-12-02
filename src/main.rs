//! ZeroClip — the desktop app.
//!
//! This crate is the composition root: it resolves paths, starts logging, loads
//! settings, builds the platform adapters ([`wiring`]) and hands them to the
//! engine, then runs the GPUI UI. All recording logic lives in `crates/`.

// Release builds are GUI apps: no console window. Debug builds keep the console
// so logs are visible while developing.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod game_names;
mod logging;
mod paths;
mod settings_store;
mod share_links;
mod tray;
mod ui;
mod update;
mod wiring;

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use gpui::{AppContext, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size};
use zc_core::settings::AppSettings;

const WINDOW_SAVE_DEBOUNCE: Duration = Duration::from_millis(250);

fn sync_window_size(app: &mut app::ZeroClipApp, window: &gpui::Window) -> bool {
    let WindowBounds::Windowed(b) = window.window_bounds() else {
        return false;
    };
    if window.is_fullscreen() {
        return false;
    }
    let w = f32::from(b.size.width).round().max(AppSettings::MIN_WINDOW_WIDTH);
    let h = f32::from(b.size.height).round().max(AppSettings::MIN_WINDOW_HEIGHT);
    if app.settings.app.window_width == Some(w) && app.settings.app.window_height == Some(h) {
        return false;
    }
    app.settings.app.window_width = Some(w);
    app.settings.app.window_height = Some(h);
    app.draft.settings.app.window_width = Some(w);
    app.draft.settings.app.window_height = Some(h);
    true
}

fn save_window_size(app: &app::ZeroClipApp) {
    settings_store::save_async(&app.paths.settings_file, &app.settings);
}

fn main() -> anyhow::Result<()> {
    let paths = paths::AppPaths::resolve()?;
    let (_log_guard, recorder) = logging::init(&paths.logs_dir)?;
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "ZeroClip starting");

    // Two copies would share the disk-ring DVR file and one would truncate the other's buffer.
    // Held until `main` returns. A failing guard must not block startup.
    let mut instance = zc_win::single_instance::acquire(zc_win::single_instance::INSTANCE_MUTEX);
    // After an update the old copy is still exiting: retry the guard for a few seconds.
    if std::env::args().any(|arg| arg == update::AFTER_UPDATE_FLAG) {
        for _ in 0..20 {
            if !matches!(instance, Ok(None)) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
            instance = zc_win::single_instance::acquire(zc_win::single_instance::INSTANCE_MUTEX);
        }
    }
    // Windows starts ZeroClip with `--tray` at sign-in: the window stays hidden.
    let start_hidden = std::env::args().any(|arg| arg == "--tray");
    let _instance = match instance {
        Ok(Some(guard)) => Some(guard),
        Ok(None) => {
            if start_hidden {
                tracing::info!("ZeroClip is already running; exiting duplicate --tray launch");
                return Ok(());
            }
            tracing::info!("ZeroClip is already running; focusing existing window");
            if !zc_win::main_window::focus_existing() {
                zc_win::single_instance::show_already_running();
            }
            return Ok(());
        }
        Err(error) => {
            tracing::warn!(%error, "single-instance guard failed; continuing without it");
            None
        }
    };

    // Only the copy holding the guard may delete the previous exe.
    update::cleanup_leftovers();

    let settings = settings_store::load(&paths.settings_file);

    let started = match app::start_engine(&paths, &settings) {
        Ok(started) => started,
        Err(error) => {
            tracing::error!(%error, "couldn't start ZeroClip");
            let _ = zc_win::notify::error("ZeroClip couldn't start", &format!("{error:#}"));
            drop(_log_guard);
            return Err(error);
        }
    };

    gpui_platform::application().with_assets(ui::icons::Icons).run(move |cx| {
        cx.bind_keys([gpui::KeyBinding::new("f11", ui::ToggleFullscreen, None)]);
        let display_bounds = cx
            .primary_display()
            .map(|d| (f32::from(d.bounds().size.width), f32::from(d.bounds().size.height)));
        let (win_w, win_h) = settings.app.resolved_window_size(display_bounds);
        let bounds = Bounds::centered(None, size(px(win_w), px(win_h)), cx);
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(
                    px(AppSettings::MIN_WINDOW_WIDTH),
                    px(AppSettings::MIN_WINDOW_HEIGHT),
                )),
                titlebar: Some(TitlebarOptions {
                    title: Some("ZeroClip".into()),
                    // No Windows title bar: the top bar draws its own (ui::top_bar).
                    appears_transparent: true,
                    ..Default::default()
                }),
                show: !start_hidden,
                ..Default::default()
            },
            |window, cx| {
                let app =
                    cx.new(|cx| app::ZeroClipApp::new(paths, settings, started, recorder, cx));
                let resize_gen = Rc::new(Cell::new(0_u64));
                let pending_disk = Rc::new(Cell::new(false));
                {
                    let resize_gen = Rc::clone(&resize_gen);
                    let pending_disk = Rc::clone(&pending_disk);
                    app.update(cx, |_, cx| {
                        cx.observe_window_bounds(window, move |app, window, cx| {
                            if !sync_window_size(app, window) {
                                return;
                            }
                            pending_disk.set(true);
                            let next_gen = resize_gen.get().wrapping_add(1);
                            resize_gen.set(next_gen);
                            let resize_gen = Rc::clone(&resize_gen);
                            let pending_disk = Rc::clone(&pending_disk);
                            cx.spawn(async move |this, cx| {
                                cx.background_executor().timer(WINDOW_SAVE_DEBOUNCE).await;
                                if resize_gen.get() == next_gen && pending_disk.take() {
                                    let _ = this.update(cx, |app, _| save_window_size(app));
                                }
                            })
                            .detach();
                        })
                        .detach();
                    });
                }
                // Close-to-tray: the app decides whether this close hides or quits.
                let weak = app.downgrade();
                window.on_window_should_close(cx, move |window, cx| {
                    weak.update(cx, |app, cx| {
                        if sync_window_size(app, window) || pending_disk.take() {
                            pending_disk.set(false);
                            save_window_size(app);
                        }
                        app.close_requested(cx)
                    })
                    .unwrap_or(true)
                });
                app
            },
        );
        if let Err(error) = opened {
            tracing::error!(%error, "couldn't open the window");
            let _ = zc_win::notify::error("ZeroClip couldn't start", &format!("{error:#}"));
            cx.quit();
        }
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
    });
    settings_store::flush();
    Ok(())
}
