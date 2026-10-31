//! Tauri desktop shell: spawn `remotease serve`, health-poll its loopback
//! API, then open a webview on the embedded UI with the session token
//! pre-seeded into `localStorage` (the key `ui/src/api.ts` reads).
//!
//! Built only with `--features ui` — all `tauri::*` use lives here so the
//! library (`serve.rs`) compiles and tests headless.

use std::sync::Mutex;

use remotease_desktop::{
    error_data_url, find_binary, init_script, page_url, shutdown, spawn_serve, ServeChild,
};
use tauri::menu::{Menu, MenuItem};
use tauri::{Manager, RunEvent, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_window_state::StateFlags;

/// Managed `remotease serve` child — `Option` so every quit path can
/// `take()` it exactly once (shutdown is idempotent anyway).
type SharedChild = Mutex<Option<ServeChild>>;

#[derive(Clone)]
struct BackendConfig {
    exe: std::path::PathBuf,
    data_dir: std::path::PathBuf,
}

/// Shut down the managed `remotease serve` child if still running. Safe to call
/// from any quit path — window destroy, tray Quit, `ExitRequested` —
/// because a taken child is never killed twice.
fn shutdown_serve(app: &tauri::AppHandle) {
    let child = app
        .try_state::<SharedChild>()
        .and_then(|state| state.lock().ok().and_then(|mut slot| slot.take()));
    if let Some(mut child) = child {
        let _ = tauri::async_runtime::block_on(shutdown(&mut child));
    }
}

/// Focus the main window, recreating it from the managed child if it is
/// gone — the child still holds the bind URL and session token.
fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        return;
    }
    let creds = app.try_state::<SharedChild>().and_then(|state| {
        state.lock().ok().and_then(|slot| {
            slot.as_ref()
                .map(|child| (page_url(&child.url), init_script(&child.token)))
        })
    });
    if let Some((url, script)) = creds {
        if let Ok(url) = tauri::Url::parse(&url) {
            let _ = WebviewWindowBuilder::new(app, "main", WebviewUrl::External(url))
                .title("Remotease")
                .inner_size(1200.0, 800.0)
                .initialization_script(&script)
                .build();
        }
    }
}

fn refresh_gui(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.eval("window.location.reload()");
    } else {
        show_main_window(app);
    }
}

fn restart_backend(app: &tauri::AppHandle) {
    let config = app
        .try_state::<BackendConfig>()
        .map(|state| state.inner().clone());
    let Some(config) = config else { return };

    // Stop the old listener before opening the same data directory again.
    shutdown_serve(app);
    let result = tauri::async_runtime::block_on(spawn_serve(&config.exe, &config.data_dir));
    match result {
        Ok(child) => {
            app.try_state::<SharedChild>()
                .and_then(|state| state.lock().ok().map(|mut slot| *slot = Some(child)));
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.destroy();
            }
            show_main_window(app);
        }
        Err(_error) => {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.eval("document.body.innerHTML = '<main style=\"font:16px system-ui;padding:2rem\"><h2>Backend restart failed</h2><p>Choose Restart Backend to try again.</p></main>'");
            }
        }
    }
}

fn restart_all(app: &tauri::AppHandle) {
    restart_backend(app);
}

/// Show a plain-text error page instead of a blank window when the
/// platform binary or its server cannot be started.
fn error_window(app: &tauri::App, message: &str) -> Result<(), Box<dyn std::error::Error>> {
    let url = tauri::Url::parse(&error_data_url(message)).expect("percent-encoded data url");
    WebviewWindowBuilder::new(app, "error", WebviewUrl::External(url))
        .title("Remotease")
        .inner_size(720.0, 240.0)
        .build()?;
    Ok(())
}

/// Attach the Show/Quit menu to the tray icon `tauri.conf.json` creates
/// (`app.trayIcon`, default id "main").
fn setup_tray(app: &tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let show = MenuItem::with_id(app, "show", "Show Remotease", true, None::<&str>)?;
    let refresh_gui_item =
        MenuItem::with_id(app, "refresh-gui", "Refresh GUI", true, None::<&str>)?;
    let restart_backend_item = MenuItem::with_id(
        app,
        "restart-backend",
        "Restart Backend",
        true,
        None::<&str>,
    )?;
    let restart_all_item =
        MenuItem::with_id(app, "restart-all", "Restart All", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[
            &show,
            &refresh_gui_item,
            &restart_backend_item,
            &restart_all_item,
            &quit,
        ],
    )?;

    let Some(tray) = app.tray_by_id("main") else {
        // No tray was created (headless run, config icon missing) — the
        // window still works; there is just no Show/Quit menu.
        return Ok(());
    };
    // Linux needs a menu for the icon to be visible at all; on other
    // platforms it is the right-click menu.
    tray.set_menu(Some(menu))?;
    tray.on_menu_event(|app, event| match event.id().0.as_str() {
        "show" => show_main_window(app),
        "refresh-gui" => refresh_gui(app),
        "restart-backend" => restart_backend(app),
        "restart-all" => restart_all(app),
        "quit" => {
            shutdown_serve(app);
            app.exit(0);
        }
        _ => {}
    });
    Ok(())
}

fn main() {
    tauri::Builder::default()
        // Must be the FIRST plugin registered: plugins initialize before
        // `setup` in registration order, so its instance lock is claimed
        // before `setup` spawns `remotease serve` — a second launch only
        // forwards its argv to this instance and exits, never starting a
        // second server. Forwarded args are ignored; the app just comes
        // to the front (recreating the window off the managed child if
        // needed).
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            show_main_window(app);
        }))
        .plugin(
            tauri_plugin_window_state::Builder::new()
                // Persist size/position/maximized — but never VISIBLE:
                // a window hidden when the state was written must not
                // come back invisible on the next launch. The fixed-size
                // error page is not worth tracking.
                .with_state_flags(StateFlags::all() & !StateFlags::VISIBLE)
                .with_denylist(&["error"])
                .build(),
        )
        // Scaffolding only: `plugins.updater` in tauri.conf.json is
        // `active: false` until signing keys land in release CI — nothing
        // invokes the updater commands before then.
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            // Packaged builds carry `remotease` as a bundled sidecar under
            // the resource dir; dev/unpacked installs fall back to a binary
            // next to us, then PATH.
            let bundled = app.path().resource_dir().ok();
            let Some(exe) = find_binary(bundled.as_deref()) else {
                return error_window(
                    app,
                    "remotease binary not found — reinstall the desktop app or install remotease on PATH",
                );
            };

            // Same data dir `remotease serve` uses by default, so an existing
            // install's store/plugins keep working unchanged.
            let data_dir = app
                .path()
                .home_dir()
                .unwrap_or_else(|_| std::path::PathBuf::from("."))
                .join(".remotease");

            match tauri::async_runtime::block_on(spawn_serve(&exe, &data_dir)) {
                Ok(child) => {
                    let Ok(url) = tauri::Url::parse(&child.url) else {
                        return error_window(
                            app,
                            &format!("remotease serve announced an unreadable bind url: {}", child.url),
                        );
                    };
                    let script = init_script(&child.token);
                    app.manage(SharedChild::new(Some(child)));
                    app.manage(BackendConfig { exe, data_dir });
                    let window =
                        WebviewWindowBuilder::new(app, "main", WebviewUrl::External(url))
                            .title("Remotease")
                            .inner_size(1200.0, 800.0)
                            .initialization_script(&script)
                            .build()?;

                    // Closing the window leaves the backend available to
                    // installed PWAs and the tray menu.
                    let close_window = window.clone();
                    window.on_window_event({
                        move |event| {
                            if let WindowEvent::CloseRequested { api, .. } = event {
                                api.prevent_close();
                                let _ = close_window.hide();
                            }
                        }
                    });

                    setup_tray(app)?;
                    Ok(())
                }
                Err(e) => error_window(
                    app,
                    &format!("remotease serve failed to start: {e:#}"),
                ),
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building remotease desktop")
        .run(|app, event| {
            // Belt and suspenders: any quit path that skips the window
            // handler or tray Quit still reaps the serve child.
            if matches!(event, RunEvent::ExitRequested { .. } | RunEvent::Exit) {
                shutdown_serve(app);
            }
        });
}
