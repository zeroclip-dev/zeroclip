//! The system tray (notification area) icon and its menu.
//!
//! The icon and menu come from the `tray-icon` crate, which calls
//! [`Shell_NotifyIconW`](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/nf-shellapi-shell_notifyiconw)
//! underneath. The icon must be created on the main thread, inside the running event loop; the
//! app does that in `ZeroClipApp::new`, and keeps the [`Tray`] alive for as long as the app runs.
//!
//! Menu and icon events arrive on the main thread too. Their handlers only queue a
//! [`TrayCommand`] and call the wake callback, so the UI handles them on its own schedule.

use std::cell::Cell;
use std::sync::{Arc, mpsc};

use anyhow::Context as _;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

/// What the user asked for from the tray.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayCommand {
    /// Bring the window back (menu item, or a left click on the icon).
    Show,
    /// Save the last clip now, as the save hotkey does.
    SaveClip,
    /// Quit ZeroClip, even when close-to-tray is on.
    Quit,
}

/// The tray icon, its menu, and the queue of commands from them.
pub struct Tray {
    /// Kept alive: dropping the icon removes it from the notification area.
    icon: TrayIcon,
    plain: Icon,
    /// The app icon with a red dot; `None` if resource 2 didn't load (the plain icon stays).
    recording: Option<Icon>,
    /// The last state passed to [`Tray::set_recording`], so the shell is only told on a change.
    is_recording: Cell<bool>,
    pub commands: mpsc::Receiver<TrayCommand>,
}

/// Creates the tray icon. `wake` runs on the main thread after each command is queued, so the UI
/// can drain [`Tray::commands`] promptly even while its window is hidden.
///
/// # Errors
/// The menu or the icon could not be created.
pub fn create(wake: Arc<dyn Fn() + Send + Sync>) -> anyhow::Result<Tray> {
    let show = MenuItem::new("Show ZeroClip", true, None);
    let save = MenuItem::new("Save clip", true, None);
    let quit = MenuItem::new("Quit", true, None);
    let menu = Menu::new();
    menu.append(&show).context("adding the Show menu item")?;
    menu.append(&save).context("adding the Save clip menu item")?;
    menu.append(&PredefinedMenuItem::separator()).context("adding the separator")?;
    menu.append(&quit).context("adding the Quit menu item")?;

    let (tx, rx) = mpsc::channel();

    let (show_id, save_id, quit_id) = (show.id().clone(), save.id().clone(), quit.id().clone());
    let menu_tx = tx.clone();
    let menu_wake = Arc::clone(&wake);
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        let command = if event.id == show_id {
            TrayCommand::Show
        } else if event.id == save_id {
            TrayCommand::SaveClip
        } else if event.id == quit_id {
            TrayCommand::Quit
        } else {
            return;
        };
        let _ = menu_tx.send(command);
        menu_wake();
    }));

    // A left click opens the window; the right click shows the menu (`with_menu_on_left_click`).
    let click_tx = tx;
    let click_wake = wake;
    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = event
        {
            let _ = click_tx.send(TrayCommand::Show);
            click_wake();
        }
    }));

    let plain = app_icon()?;
    // Resource 2: the same icon with a red dot, shown while capturing.
    let recording = match Icon::from_resource(2, None) {
        Ok(icon) => Some(icon),
        Err(error) => {
            tracing::warn!(%error, "the recording tray icon couldn't load");
            None
        }
    };
    let icon = TrayIconBuilder::new()
        .with_tooltip("ZeroClip")
        .with_icon(plain.clone())
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .build()
        .context("building the tray icon")?;
    Ok(Tray { icon, plain, recording, is_recording: Cell::new(false), commands: rx })
}

impl Tray {
    /// Shows the red-dot icon while ZeroClip is capturing, the plain icon otherwise. Cheap to
    /// call on every status update: the shell is only touched when the state changes.
    pub fn set_recording(&self, on: bool) {
        if self.is_recording.get() == on {
            return;
        }
        self.is_recording.set(on);
        let icon = if on { self.recording.as_ref() } else { None }.unwrap_or(&self.plain);
        if let Err(error) = self.icon.set_icon(Some(icon.clone())) {
            tracing::warn!(%error, "couldn't update the tray icon");
        }
        let tooltip = if on { "ZeroClip · capturing" } else { "ZeroClip" };
        if let Err(error) = self.icon.set_tooltip(Some(tooltip)) {
            tracing::warn!(%error, "couldn't update the tray tooltip");
        }
    }
}

/// The app icon embedded by `build.rs` (resource 1), so the tray matches the window and the exe.
fn app_icon() -> anyhow::Result<Icon> {
    Icon::from_resource(1, None).context("loading the app icon for the tray")
}
