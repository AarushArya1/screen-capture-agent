//! Orcapo Agent tray app (Tauri v2).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::Mutex;

use orcapo_agent::buffer::Buffer;
use orcapo_agent::capture::{self, Capture, CaptureHandle, Command, Status};
use orcapo_agent::collectors::browser_ipc::{self, BrowserFeed};
use orcapo_agent::collectors::idle::SystemIdleSource;
use orcapo_agent::collectors::window::SystemWindowSource;
use orcapo_agent::policy::{self, Inactive};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder, Wry};

/// How long quitting waits for the capture thread to save open events.
const SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Capture thread handle, taken on exit.
struct AppState {
    capture: Mutex<Option<CaptureHandle>>,
}

fn status_text(s: &Status) -> String {
    if let Some(err) = &s.error {
        return if err.ends_with("not recording") {
            err.clone()
        } else {
            format!("Not recording: {err}")
        };
    }
    if s.paused {
        return match s.paused_until {
            Some(t) => format!(
                "Capture paused until {}",
                t.with_timezone(&chrono::Local).format("%H:%M")
            ),
            None => "Capture paused".into(),
        };
    }
    match s.inactive {
        Some(Inactive::OutsideWorkHours) => return "Outside work hours (not recording)".into(),
        Some(Inactive::DisabledByPolicy) => {
            return "Capture turned off by your organization".into()
        }
        None => {}
    }
    if s.titles_permitted == Some(false) {
        return "Recording apps only (titles need Screen Recording permission)".into();
    }
    if cfg!(feature = "dev-all-hours") {
        return "Capture on (developer build: all hours)".into();
    }
    "Capture on".into()
}

fn send(app: &AppHandle, cmd: Command) {
    let state = app.state::<AppState>();
    let guard = state.capture.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(h) = guard.as_ref() {
        let _ = h.commands.send(cmd);
    }
}

fn show_about(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("about") {
        let _ = w.set_focus();
        return;
    }
    let built = WebviewWindowBuilder::new(app, "about", WebviewUrl::App("index.html".into()))
        .title("About Orcapo Agent")
        .inner_size(460.0, 520.0)
        .resizable(false)
        .build();
    if let Err(e) = built {
        tracing::error!(error = %e, "cannot open about window");
    }
}

fn setup(app: &mut tauri::App<Wry>) -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(target_os = "macos")]
    app.set_activation_policy(tauri::ActivationPolicy::Accessory);

    let data_dir = app.path().app_data_dir()?;
    std::fs::create_dir_all(&data_dir)?;
    let buffer = Buffer::open(&data_dir.join("buffer.sqlite3"))?;
    tracing::info!(device_id = %buffer.device_id()?, "agent starting");

    let status_item = MenuItem::with_id(app, "status", "Starting…", false, None::<&str>)?;
    let pause_item = MenuItem::with_id(app, "pause", "Pause capture", true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[
            &status_item,
            &PredefinedMenuItem::separator(app)?,
            &pause_item,
            &MenuItem::with_id(app, "about", "About Orcapo Agent", true, None::<&str>)?,
            &PredefinedMenuItem::separator(app)?,
            &MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?,
        ],
    )?;

    TrayIconBuilder::with_id("main")
        .icon_templated(tauri::include_image!("icons/tray.png"))
        .tooltip("Orcapo Agent")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "pause" => {
                let paused = app
                    .state::<AppState>()
                    .capture
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
                    .map(|h| h.status.lock().unwrap_or_else(|p| p.into_inner()).paused)
                    .unwrap_or(false);
                send(
                    app,
                    if paused {
                        Command::Resume
                    } else {
                        Command::Pause
                    },
                );
            }
            "about" => show_about(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .build(app)?;

    // The uploader will refresh the cached policy from the ingest API; until
    // then it is the cached copy, or the §7 defaults if none was stored.
    let policy = policy::load_cached(&buffer);
    #[cfg(feature = "dev-all-hours")]
    let policy = {
        tracing::warn!("developer build: work hours ignored, recording at all hours");
        policy.map(policy::Policy::recording_all_hours)
    };
    let mut capture = Capture::new(SystemWindowSource, SystemIdleSource, policy, buffer);
    // Browser extension, via the native messaging host (PROTOCOL.md). If the
    // endpoint can't be opened, capture carries on with window events only.
    let feed = BrowserFeed::new();
    match orcapo_native_host::endpoint().and_then(|ep| browser_ipc::listen(feed.clone(), &ep)) {
        Ok(_) => {
            tracing::info!("listening for the browser extension");
            capture = capture.with_browser(feed);
        }
        Err(e) => tracing::warn!(error = %e, "browser extension unavailable; window events only"),
    }
    // Tray updates are posted to the UI thread instead of made from the
    // capture thread: menu calls from another thread block until the UI
    // thread runs them, which deadlocked against the exit handler.
    let ui = app.handle().clone();
    let handle = capture::spawn(capture, move |s| {
        let text = status_text(s);
        let pause_label = if s.paused {
            "Resume capture"
        } else {
            "Pause capture"
        };
        let (status_item, pause_item) = (status_item.clone(), pause_item.clone());
        let _ = ui.run_on_main_thread(move || {
            let _ = status_item.set_text(text);
            let _ = pause_item.set_text(pause_label);
        });
    })?;
    app.manage(AppState {
        capture: Mutex::new(Some(handle)),
    });
    Ok(())
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let app = tauri::Builder::default()
        .setup(setup)
        .build(tauri::generate_context!())
        .expect("failed to build Orcapo Agent");

    app.run(|app, event| match event {
        // Closing the about window must not quit the agent.
        RunEvent::ExitRequested {
            api, code: None, ..
        } => api.prevent_exit(),
        RunEvent::Exit => {
            let state = app.state::<AppState>();
            let handle = state
                .capture
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
            if let Some(h) = handle {
                h.stop(SHUTDOWN_TIMEOUT);
            }
        }
        _ => {}
    });
}
