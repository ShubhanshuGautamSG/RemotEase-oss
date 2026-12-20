//! Tauri desktop shell: spawn `remotease serve`, health-poll its loopback
//! API, then open a webview on the embedded UI with the session token
//! pre-seeded into `localStorage` (the key `ui/src/api.ts` reads).
//!
//! Built only with `--features ui` — all `tauri::*` use lives here so the
//! library (`serve.rs`) compiles and tests headless.

use std::sync::Mutex;

use remotease_desktop::{
    download_notice, error_page_url, find_binary, init_script, navigation_action,
    new_window_target, notice_script, page_url, shutdown, spawn_serve, unique_download_path,
    LinkAction, ServeChild, QUIT_URL, RETRY_URL,
};
use tauri::menu::{Menu, MenuItem};
use tauri::webview::NewWindowResponse;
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

/// Open `url` in the system browser; failure (no `xdg-open`, say) is only
/// logged — the page that asked has no way to act on it.
fn open_in_browser(url: &str) {
    if let Err(e) = open::that_detached(url) {
        eprintln!("could not open {url} in the system browser: {e}");
    }
}

/// `window.open` / `target="_blank"` requests: the webview would otherwise
/// drop them silently (no Open IDE, no docs links), so open real URLs in the
/// system browser and deny the in-app window.
fn on_new_window(
    url: tauri::Url,
    _features: tauri::webview::NewWindowFeatures,
) -> NewWindowResponse<tauri::Wry> {
    if let Some(target) = new_window_target(url.as_str()) {
        open_in_browser(&target);
    }
    NewWindowResponse::Deny
}

/// Keep the app window on the app: other `http(s)` navigations go to the
/// system browser instead.
fn navigation_policy(app_url: String) -> impl Fn(&tauri::Url) -> bool + Send + 'static {
    move |url| match navigation_action(&app_url, url.as_str()) {
        LinkAction::Allow => true,
        LinkAction::OpenExternal => {
            open_in_browser(url.as_str());
            false
        }
        LinkAction::Block => false,
    }
}

/// Save downloads (backup archive, backlog export) to the user's Downloads
/// folder under a name that never overwrites an earlier file, and say so in
/// the page. Without this the webview wrote them into whatever directory the
/// app was launched from, silently.
fn on_download(
    app: tauri::AppHandle,
) -> impl Fn(tauri::Webview, tauri::webview::DownloadEvent<'_>) -> bool + Send + Sync + 'static {
    use tauri::webview::DownloadEvent;
    // Destination chosen per request, for platforms (macOS) whose completion
    // event carries no path.
    let chosen: Mutex<std::collections::HashMap<String, std::path::PathBuf>> = Mutex::default();
    move |webview, event| {
        match event {
            DownloadEvent::Requested { url, destination } => {
                let dir = app
                    .path()
                    .download_dir()
                    .or_else(|_| app.path().home_dir())
                    .unwrap_or_else(|_| std::path::PathBuf::from("."));
                let _ = std::fs::create_dir_all(&dir);
                *destination = unique_download_path(&dir, destination, |p| p.exists());
                if let Ok(mut map) = chosen.lock() {
                    map.insert(url.to_string(), destination.clone());
                }
            }
            DownloadEvent::Finished { url, path, success } => {
                let remembered = chosen
                    .lock()
                    .ok()
                    .and_then(|mut map| map.remove(url.as_str()));
                let message = download_notice(success, path.as_deref(), remembered.as_deref());
                let _ = webview.eval(notice_script(&message));
            }
            _ => {}
        }
        true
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
    // Never started (error page showing): bring that forward instead.
    if let Some(window) = app.get_webview_window("error") {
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
        if let Ok(parsed) = tauri::Url::parse(&url) {
            let _ = WebviewWindowBuilder::new(app, "main", WebviewUrl::External(parsed))
                .title("Remotease")
                .inner_size(1200.0, 800.0)
                .initialization_script(&script)
                .on_navigation(navigation_policy(url))
                .on_new_window(on_new_window)
                .on_download(on_download(app.clone()))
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

/// Show the start-up error page (message, Retry, Quit) instead of a blank
/// window when the platform binary or its server cannot be started. A second
/// failure reuses the open window rather than stacking another.
fn error_window(app: &tauri::AppHandle, message: &str) -> Result<(), Box<dyn std::error::Error>> {
    let url = tauri::Url::parse(&error_page_url(message)).expect("percent-encoded data url");
    if let Some(window) = app.get_webview_window("error") {
        window.navigate(url)?;
        let _ = window.show();
        let _ = window.set_focus();
        return Ok(());
    }
    let handle = app.clone();
    WebviewWindowBuilder::new(app, "error", WebviewUrl::External(url))
        .title("Remotease")
        .inner_size(720.0, 360.0)
        // The Retry/Quit links are custom-scheme navigations the page
        // cannot perform itself; handle them here and never navigate.
        .on_navigation(move |target| match target.scheme() {
            "data" | "about" => true,
            scheme => {
                if target.as_str() == RETRY_URL {
                    // The navigation callback must return before start-up
                    // runs (it blocks, and on Windows the new webview cannot
                    // finish while WebView2 is inside this callback).
                    // `run_on_main_thread` runs inline when already on the
                    // main thread, so post it from a throwaway thread: that
                    // always queues onto the event loop. The work itself
                    // still runs on the main thread, which the serve child's
                    // parent-death signal requires.
                    let again = handle.clone();
                    std::thread::spawn(move || {
                        let queued = again.clone();
                        let _ = again.run_on_main_thread(move || start(&queued));
                    });
                } else if target.as_str() == QUIT_URL {
                    shutdown_serve(&handle);
                    handle.exit(0);
                } else {
                    eprintln!("blocked navigation to {scheme}: from the error page");
                }
                false
            }
        })
        .build()?;
    Ok(())
}

/// Attach the Show/Quit menu to the tray icon `tauri.conf.json` creates
/// (`app.trayIcon`, default id "main").
fn setup_tray(app: &tauri::AppHandle) -> Result<(), Box<dyn std::error::Error>> {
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

/// Find the binary, start `remotease serve`, and open the app window — or
/// the error page if any of that fails. Runs at launch and again from the
/// error page's Retry; always on the main thread (the serve child is tied to
/// the thread that spawned it, see `serve.rs`).
fn start(app: &tauri::AppHandle) {
    if let Err(e) = try_start(app) {
        let _ = error_window(app, &format!("{e:#}"));
    }
}

fn try_start(app: &tauri::AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    // Packaged builds carry `remotease` as a bundled sidecar under
    // the resource dir; dev/unpacked installs fall back to a binary
    // next to us, then PATH.
    let bundled = app.path().resource_dir().ok();
    let Some(exe) = find_binary(bundled.as_deref()) else {
        return Err(
            "remotease binary not found — reinstall the desktop app or install remotease on PATH"
                .into(),
        );
    };

    // Same data dir `remotease serve` uses by default, so an existing
    // install's store/plugins keep working unchanged.
    let data_dir = app
        .path()
        .home_dir()
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
        .join(".remotease");

    let child = tauri::async_runtime::block_on(spawn_serve(&exe, &data_dir))
        .map_err(|e| format!("remotease serve failed to start: {e:#}"))?;
    let Ok(url) = tauri::Url::parse(&child.url) else {
        return Err(format!(
            "remotease serve announced an unreadable bind url: {}",
            child.url
        )
        .into());
    };
    let script = init_script(&child.token);
    let policy = navigation_policy(url.to_string());
    // First start manages the state; a retry after a half-finished start
    // reuses it (`manage` would silently keep the old, dead child).
    if let Some(state) = app.try_state::<SharedChild>() {
        if let Ok(mut slot) = state.lock() {
            *slot = Some(child);
        }
    } else {
        app.manage(SharedChild::new(Some(child)));
    }
    if app.try_state::<BackendConfig>().is_none() {
        app.manage(BackendConfig { exe, data_dir });
    }
    let window = WebviewWindowBuilder::new(app, "main", WebviewUrl::External(url))
        .title("Remotease")
        .inner_size(1200.0, 800.0)
        .initialization_script(&script)
        .on_navigation(policy)
        .on_new_window(on_new_window)
        .on_download(on_download(app.clone()))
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

    // The error page is done with once the app is up (Retry succeeded).
    if let Some(error) = app.get_webview_window("error") {
        let _ = error.destroy();
    }
    setup_tray(app)?;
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
            start(app.handle());
            Ok(())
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
