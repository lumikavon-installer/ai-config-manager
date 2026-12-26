#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod agent_server;
#[cfg(windows)]
mod autostart;
mod model_commands;
use ai_config_core::rest as rest_api;
mod settings;
mod sync_scheduler;
use ai_config_core::sync::{
    default_git_branch, ApplicationRegistration, ArchiveResult, CreateRepositoryRequest,
    CreateRepositoryResult, NativeSyncSecrets, RepositoryTestRequest, RepositoryTestResult,
    SyncPolicy, SyncProvider, SyncRecord, SyncStore, SyncView, MAX_ARCHIVE_BYTES,
};
use ai_config_core::{
    ConfigView, EndpointKind, Error, HistoryEntry, NativeVault, ProbeResult, SaveRequest, Store,
};
use serde::Serialize;
use settings::{Settings, SettingsState};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use tauri::{
    menu::{Menu, MenuItem},
    tray::TrayIconBuilder,
    Emitter, Manager, State,
};
#[cfg(not(windows))]
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_dialog::DialogExt;
use zeroize::Zeroizing;

type Core = Arc<Store>;
type Sync = Arc<SyncStore>;
type Preferences = Arc<Mutex<SettingsState>>;
fn error(code: &str, message: &str) -> Error {
    Error {
        code: code.into(),
        message: message.into(),
    }
}
async fn blocking<T, F>(work: F) -> Result<T, Error>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, Error> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|_| error("WORKER_FAILED", "Background operation failed"))?
}
#[tauri::command]
async fn config_read(store: State<'_, Core>) -> Result<ConfigView, Error> {
    let store = store.inner().clone();
    blocking(move || store.load()).await
}
#[tauri::command]
async fn config_save(store: State<'_, Core>, request: SaveRequest) -> Result<ConfigView, Error> {
    let store = store.inner().clone();
    blocking(move || store.save(request)).await
}
#[tauri::command]
async fn config_check(store: State<'_, Core>) -> Result<(), Error> {
    let store = store.inner().clone();
    blocking(move || store.validate_secret()).await
}
#[tauri::command]
async fn config_test(store: State<'_, Core>) -> Result<ProbeResult, Error> {
    let store = store.inner().clone();
    blocking(move || store.test_endpoint()).await
}
#[tauri::command]
async fn endpoint_read(store: State<'_, Core>, kind: EndpointKind) -> Result<ConfigView, Error> {
    let store = store.inner().clone();
    blocking(move || store.load_endpoint(kind)).await
}
#[tauri::command]
async fn endpoint_save(
    store: State<'_, Core>,
    kind: EndpointKind,
    request: SaveRequest,
) -> Result<ConfigView, Error> {
    let store = store.inner().clone();
    blocking(move || store.save_endpoint(kind, request, "desktop")).await
}
#[tauri::command]
async fn endpoint_check(store: State<'_, Core>, kind: EndpointKind) -> Result<(), Error> {
    let store = store.inner().clone();
    blocking(move || store.validate_endpoint(kind)).await
}
#[tauri::command]
async fn endpoint_test(store: State<'_, Core>, kind: EndpointKind) -> Result<ProbeResult, Error> {
    let store = store.inner().clone();
    blocking(move || store.test_endpoint_kind(kind)).await
}
#[tauri::command]
async fn history_list(store: State<'_, Core>) -> Result<Vec<HistoryEntry>, Error> {
    let store = store.inner().clone();
    blocking(move || store.history()).await
}
#[tauri::command]
async fn sync_read(sync: State<'_, Sync>) -> Result<SyncView, Error> {
    let sync = sync.inner().clone();
    blocking(move || Ok(sync.view())).await
}
#[tauri::command]
async fn sync_save_settings(
    sync: State<'_, Sync>,
    repo: String,
    github_token: Option<String>,
    encryption_secret: Option<String>,
    provider: Option<SyncProvider>,
    git_branch: Option<String>,
) -> Result<SyncView, Error> {
    let sync = sync.inner().clone();
    blocking(move || {
        sync.save_repository_settings(
            provider.unwrap_or_default(),
            &repo,
            &git_branch.unwrap_or_else(default_git_branch),
            github_token,
            encryption_secret,
        )
    })
    .await
}
#[tauri::command]
async fn sync_test_repository(
    sync: State<'_, Sync>,
    request: RepositoryTestRequest,
) -> Result<RepositoryTestResult, Error> {
    let sync = sync.inner().clone();
    blocking(move || sync.test_repository(request)).await
}
#[tauri::command]
async fn sync_create_repository(
    sync: State<'_, Sync>,
    request: CreateRepositoryRequest,
) -> Result<CreateRepositoryResult, Error> {
    let sync = sync.inner().clone();
    blocking(move || sync.create_github_repository(request)).await
}
#[tauri::command]
async fn sync_add_item(
    sync: State<'_, Sync>,
    label: Option<String>,
    path: String,
    enabled: bool,
) -> Result<SyncView, Error> {
    let sync = sync.inner().clone();
    blocking(move || sync.add_item(label, &path, enabled)).await
}
#[tauri::command]
async fn sync_remove_item(sync: State<'_, Sync>, id: String) -> Result<SyncView, Error> {
    let sync = sync.inner().clone();
    blocking(move || sync.remove_item(&id)).await
}
#[tauri::command]
async fn sync_set_item_enabled(
    sync: State<'_, Sync>,
    id: String,
    enabled: bool,
) -> Result<SyncView, Error> {
    let sync = sync.inner().clone();
    blocking(move || sync.set_item_enabled(&id, enabled)).await
}
#[tauri::command]
async fn sync_run(app: tauri::AppHandle, sync: State<'_, Sync>) -> Result<SyncView, Error> {
    let sync = sync.inner().clone();
    blocking(move || {
        let result = sync.run_sync();
        let _ = app.emit("config-changed", ());
        result
    })
    .await
}
#[tauri::command]
async fn sync_run_application(
    app: tauri::AppHandle,
    sync: State<'_, Sync>,
    app_id: String,
) -> Result<SyncView, Error> {
    let sync = sync.inner().clone();
    blocking(move || {
        let result = sync.run_application(&app_id, ai_config_core::sync::SyncTrigger::Manual);
        let _ = app.emit("sync-changed", ());
        result
    })
    .await
}
#[tauri::command]
async fn sync_set_application_auto_sync(
    app: tauri::AppHandle,
    sync: State<'_, Sync>,
    app_id: String,
    enabled: bool,
) -> Result<SyncView, Error> {
    let sync = sync.inner().clone();
    blocking(move || {
        let result = sync.set_application_auto_sync(&app_id, enabled);
        let _ = app.emit("sync-changed", ());
        result
    })
    .await
}
#[tauri::command]
async fn sync_register_application(
    sync: State<'_, Sync>,
    request: ApplicationRegistration,
) -> Result<SyncView, Error> {
    let sync = sync.inner().clone();
    blocking(move || sync.register_application(request)).await
}
#[tauri::command]
async fn sync_save_policy(sync: State<'_, Sync>, policy: SyncPolicy) -> Result<SyncView, Error> {
    let sync = sync.inner().clone();
    blocking(move || sync.save_policy(policy)).await
}
#[tauri::command]
async fn sync_history(sync: State<'_, Sync>) -> Result<Vec<SyncRecord>, Error> {
    let sync = sync.inner().clone();
    blocking(move || sync.history()).await
}
#[tauri::command]
async fn sync_cleanup(sync: State<'_, Sync>) -> Result<SyncView, Error> {
    let sync = sync.inner().clone();
    blocking(move || sync.cleanup()).await
}
#[tauri::command]
async fn sync_export_archive(
    app: tauri::AppHandle,
    sync: State<'_, Sync>,
    password: String,
) -> Result<Option<ArchiveResult>, Error> {
    let sync = sync.inner().clone();
    let password = Zeroizing::new(password);
    blocking(move || {
        let Some(path) = app
            .dialog()
            .file()
            .add_filter("ZIP archive", &["zip"])
            .set_file_name("ai-config-manager-configs.zip")
            .blocking_save_file()
        else {
            return Ok(None);
        };
        let path = path.into_path().map_err(|_| {
            error(
                "SYNC_ARCHIVE",
                "Could not access the selected archive path.",
            )
        })?;
        if !path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
        {
            return Err(error("SYNC_ARCHIVE", "Choose a .zip archive path."));
        }
        let output = sync.export_archive(&password)?;
        let write = || -> std::io::Result<()> {
            let mut file = tempfile::NamedTempFile::new_in(
                path.parent().ok_or(std::io::ErrorKind::InvalidInput)?,
            )?;
            file.write_all(&output.archive)?;
            file.as_file().sync_all()?;
            file.persist(&path)?;
            Ok(())
        };
        write().map_err(|_| error("IO", "Could not write the selected archive."))?;
        Ok(Some(output.result))
    })
    .await
}
#[tauri::command]
async fn sync_import_archive(
    app: tauri::AppHandle,
    sync: State<'_, Sync>,
    password: String,
) -> Result<Option<ArchiveResult>, Error> {
    let sync = sync.inner().clone();
    let password = Zeroizing::new(password);
    blocking(move || {
        let Some(path) = app
            .dialog()
            .file()
            .add_filter("Encrypted backups", &["zip", "json"])
            .blocking_pick_file()
        else {
            return Ok(None);
        };
        let path = path
            .into_path()
            .map_err(|_| error("SYNC_ARCHIVE", "Could not access the selected backup path."))?;
        let json_backup = path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("json"));
        let read_error = || error("IO", "Could not read the selected backup.");
        if !std::fs::metadata(&path)
            .map_err(|_| read_error())?
            .is_file()
        {
            return Err(read_error());
        }
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .map_err(|_| read_error())?
            .take(MAX_ARCHIVE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| read_error())?;
        if bytes.len() > MAX_ARCHIVE_BYTES {
            return Err(error(
                "SYNC_FILE_TOO_LARGE",
                "The backup exceeds the supported size.",
            ));
        }
        let result = if json_backup {
            sync.import_backup(&bytes, &password)
        } else {
            sync.import_archive(&bytes, &password)
        }?;
        let _ = app.emit("sync-changed", ());
        if result.item_count > 0 || !result.issues.is_empty() {
            let _ = app.emit("config-changed", ());
        }
        Ok(Some(result))
    })
    .await
}
fn app_name(language: &str) -> &'static str {
    if language == "en" {
        "AI Config Manager"
    } else {
        "AI配置管理器"
    }
}
fn update_visible_language(app: &tauri::AppHandle, language: &str) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.set_title(app_name(language));
    }
    if let Some(tray) = app.tray_by_id("main-tray") {
        let _ = tray.set_tooltip(Some(app_name(language)));
    }
}
#[derive(Serialize)]
struct SettingsView {
    #[serde(flatten)]
    settings: Settings,
    autostart: bool,
    autostart_known: bool,
    version: String,
    platform: String,
    tray_available: bool,
    warnings: Vec<String>,
    sync: Option<SyncView>,
}
fn settings_view(app: &tauri::AppHandle) -> Result<SettingsView, Error> {
    let state = app.state::<Preferences>();
    let state = state
        .lock()
        .map_err(|_| error("SETTINGS_LOCK", "Preferences are busy"))?;
    let mut warnings = state.warnings.clone();
    let (autostart, autostart_known) = match autostart_enabled(app) {
        Ok(value) => (value, true),
        Err(_) => {
            warnings.push("AUTOSTART_UNKNOWN: Cannot read OS login registration; displayed status is not confirmed.".into());
            (false, false)
        }
    };
    let sync = app
        .try_state::<Arc<SyncStore>>()
        .map(|sync| sync.inner().view());
    Ok(SettingsView {
        settings: state.settings.clone(),
        autostart,
        autostart_known,
        version: app.package_info().version.to_string(),
        platform: std::env::consts::OS.into(),
        tray_available: state.tray_available,
        warnings,
        sync,
    })
}
fn autostart_enabled(_app: &tauri::AppHandle) -> Result<bool, String> {
    #[cfg(windows)]
    let result = autostart::is_enabled();
    #[cfg(not(windows))]
    let result = _app.autolaunch().is_enabled();
    result.map_err(|error| error.to_string())
}

fn update_autostart(_app: &tauri::AppHandle, enabled: bool) -> Result<(), String> {
    #[cfg(windows)]
    let result = autostart::set_enabled(enabled);
    #[cfg(not(windows))]
    let result = if enabled {
        _app.autolaunch().enable()
    } else {
        _app.autolaunch().disable()
    };
    result.map_err(|error| error.to_string())
}

fn initialize_autostart(
    _app: &tauri::AppHandle,
    preferences: &mut SettingsState,
) -> Result<(), String> {
    #[cfg(windows)]
    {
        autostart::initialize(preferences).map_err(|error| error.to_string())
    }
    #[cfg(not(windows))]
    {
        if preferences.blocked.is_some() {
            return Ok(());
        }
        if !preferences.settings.autostart_default_applied || autostart_enabled(_app)? {
            update_autostart(_app, true)?;
            if !autostart_enabled(_app)? {
                return Err("The OS did not enable the startup entry".into());
            }
            preferences.record_autostart_choice()?;
        }
        Ok(())
    }
}

#[tauri::command]
async fn settings_read(app: tauri::AppHandle) -> Result<SettingsView, Error> {
    blocking(move || settings_view(&app)).await
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsUpdate {
    silent_start: bool,
    close_to_tray: bool,
    language: String,
}
#[tauri::command]
async fn settings_save(
    app: tauri::AppHandle,
    settings: SettingsUpdate,
) -> Result<SettingsView, Error> {
    let other = app.clone();
    blocking(move || {
        let preferences = other.state::<Preferences>();
        let mut state = preferences
            .lock()
            .map_err(|_| error("SETTINGS_LOCK", "Preferences are busy"))?;
        let mut next = state.settings.clone();
        next.silent_start = settings.silent_start;
        next.close_to_tray = settings.close_to_tray;
        next.language = settings.language;
        state.save(next).map_err(|m| error("SETTINGS_SAVE", &m))
    })
    .await?;
    // Native menu mutation is marshalled by Tauri to the UI thread.
    let language = app
        .state::<Preferences>()
        .lock()
        .map_err(|_| error("SETTINGS_LOCK", "Preferences are busy"))?
        .settings
        .language
        .clone();
    update_visible_language(&app, &language);
    if let Some(tray) = app.tray_by_id("main-tray") {
        let refreshed =
            tray_menu(&app, &language).and_then(|menu| tray.set_menu(Some(menu)).map(|_| ()));
        if refreshed.is_err() {
            // The preferences are already committed. Record why the visible tray
            // still shows the previous language instead of only returning an error
            // that disappears with the next navigation.
            if let Ok(mut state) = app.state::<Preferences>().lock() {
                if !state
                    .warnings
                    .iter()
                    .any(|w| w.starts_with("TRAY_MENU_STALE"))
                {
                    state.warnings.push("TRAY_MENU_STALE: Preferences were saved, but the tray menu could not be rebuilt. Tray labels may still show the previous language until the app restarts.".into());
                }
            }
            return Err(error(
                "TRAY_MENU",
                "Preferences saved, but tray menu could not be refreshed",
            ));
        }
    }
    blocking(move || settings_view(&app)).await
}
#[tauri::command]
async fn autostart_set(app: tauri::AppHandle, enabled: bool) -> Result<bool, Error> {
    blocking(move || {
        let state = app.state::<Preferences>();
        let mut preferences = state
            .lock()
            .map_err(|_| error("SETTINGS_LOCK", "Preferences are busy"))?;
        update_autostart(&app, enabled)
            .map_err(|_| error("AUTOSTART_UPDATE", "Could not update OS login registration"))?;
        let actual = autostart_enabled(&app)
            .map_err(|_| error("AUTOSTART_QUERY", "Could not verify OS login registration"))?;
        if actual != enabled {
            return Err(error(
                "AUTOSTART_MISMATCH",
                "OS login registration did not match the requested setting",
            ));
        }
        if preferences.record_autostart_choice().is_err() {
            preferences.warnings.push("AUTOSTART_DEFAULT_SAVE: The explicit launch-at-login choice is active, but the preference could not be saved.".into());
        }
        Ok(actual)
    })
    .await
}
#[tauri::command]
fn window_hide(app: tauri::AppHandle) -> Result<(), Error> {
    let available = app
        .state::<Preferences>()
        .lock()
        .map_err(|_| error("SETTINGS_LOCK", "Preferences are busy"))?
        .tray_available;
    if !available {
        return Err(error(
            "TRAY_UNAVAILABLE",
            "Cannot hide this window because the system tray is unavailable",
        ));
    }
    app.get_webview_window("main")
        .ok_or_else(|| error("WINDOW_MISSING", "Main window is missing"))?
        .hide()
        .map_err(|_| error("WINDOW_HIDE", "Could not hide window"))
}
fn show(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}
#[derive(Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum WindowAction {
    Minimize,
    ToggleMaximize,
    Close,
    StartDragging,
    IsMaximized,
}
#[tauri::command]
fn window_control(window: tauri::WebviewWindow, action: WindowAction) -> Result<bool, Error> {
    let result = match action {
        WindowAction::Minimize => window.minimize(),
        WindowAction::ToggleMaximize => window.is_maximized().and_then(|maximized| {
            if maximized {
                window.unmaximize()
            } else {
                window.maximize()
            }
        }),
        // Use the normal close request so close-to-tray remains authoritative.
        WindowAction::Close => window.close(),
        WindowAction::StartDragging => window.start_dragging(),
        WindowAction::IsMaximized => Ok(()),
    };
    result.map_err(|_| error("WINDOW_CONTROL", "Could not update the window"))?;
    if matches!(
        action,
        WindowAction::Close | WindowAction::Minimize | WindowAction::StartDragging
    ) {
        return Ok(false);
    }
    window
        .is_maximized()
        .map_err(|_| error("WINDOW_CONTROL", "Could not read the window state"))
}
fn tray_menu(app: &tauri::AppHandle, lang: &str) -> tauri::Result<Menu<tauri::Wry>> {
    let labels = if lang == "en" {
        ["Show", "Hide", "Settings", "Quit"]
    } else {
        ["显示窗口", "隐藏窗口", "设置", "退出"]
    };
    let show = MenuItem::with_id(app, "show", labels[0], true, None::<&str>)?;
    let hide = MenuItem::with_id(app, "hide", labels[1], true, None::<&str>)?;
    let settings = MenuItem::with_id(app, "settings", labels[2], true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", labels[3], true, None::<&str>)?;
    Menu::with_items(app, &[&show, &hide, &settings, &quit])
}
// Linux may create a tray handle even when the desktop has no tray host.
// A conservative host check prevents an unreachable silent application.
fn tray_host_available() -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(connection) = zbus::blocking::Connection::session() else {
            return false;
        };
        let Ok(proxy) = zbus::blocking::Proxy::new(
            &connection,
            "org.kde.StatusNotifierWatcher",
            "/StatusNotifierWatcher",
            "org.kde.StatusNotifierWatcher",
        ) else {
            return false;
        };
        proxy
            .get_property::<bool>("IsStatusNotifierHostRegistered")
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}
fn main() {
    let context = tauri::generate_context!();
    #[cfg(windows)]
    {
        let argument = std::env::args_os().nth(1);
        if argument.as_deref() == Some(autostart::BOOTSTRAP_ARG.as_ref()) {
            if autostart::provision(&context.config().identifier).is_err() {
                std::process::exit(1);
            }
            return;
        }
        if argument.as_deref() == Some(autostart::UNINSTALL_ARG.as_ref()) {
            if autostart::uninstall().is_err() {
                std::process::exit(1);
            }
            return;
        }
    }
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, arguments, _| {
            if !arguments
                .iter()
                .skip(1)
                .any(|argument| argument == "--silent")
            {
                show(app);
            }
        }))
        // Visibility is controlled by silent-start and tray availability, not by
        // the last session's hidden/minimized state.
        .plugin(
            tauri_plugin_window_state::Builder::new()
                .with_state_flags(
                    tauri_plugin_window_state::StateFlags::SIZE
                        | tauri_plugin_window_state::StateFlags::POSITION
                        | tauri_plugin_window_state::StateFlags::MAXIMIZED,
                )
                .build(),
        )
        .plugin(tauri_plugin_dialog::init());
    #[cfg(not(windows))]
    let builder = builder.plugin(tauri_plugin_autostart::init(
        tauri_plugin_autostart::MacosLauncher::LaunchAgent,
        Some(vec!["--silent"]),
    ));
    let app = builder
        .setup(|app| {
            let store = Arc::new(Store::new(Store::default_path()?, Arc::new(NativeVault::new())));
            app.manage(store.clone());
            let app_config = app.path().app_config_dir()?;
            let sync = Arc::new(SyncStore::new(
                app_config.join("sync.json"),
                store.clone(),
                Arc::new(NativeSyncSecrets::new()),
            ));
            app.manage(sync.clone());
            // The agent uses the stores directly and does not need preferences or the tray.
            let agent = agent_server::AgentServer::start(app.handle().clone(), store, sync.clone());
            app.manage(sync_scheduler::SyncScheduler::start(app.handle().clone(), sync));
            let path = app_config.join("settings.json");
            let mut preferences = SettingsState::load(path);
            if initialize_autostart(app.handle(), &mut preferences).is_err() {
                preferences.warnings.push("AUTOSTART_DEFAULT_FAILED: Launch-at-login could not be initialized. Check the current registration in Settings.".into());
            }
            update_visible_language(app.handle(), &preferences.settings.language);
            let menu = tray_menu(app.handle(), &preferences.settings.language);
            let tray = menu.and_then(|menu| {
                TrayIconBuilder::with_id("main-tray")
                    .icon(tauri::image::Image::from_bytes(include_bytes!("../icons/32x32.png"))?)
                    .tooltip(app_name(&preferences.settings.language)).menu(&menu).show_menu_on_left_click(true)
                    .on_menu_event(|app, event| match event.id.as_ref() {
                        "show" => show(app), "hide" => { let _ = window_hide(app.clone()); },
                        "settings" => { show(app); let _ = app.emit("navigate", "settings"); },
                        "quit" => app.exit(0), _ => {}
                    }).build(app)
            });
            preferences.tray_available = tray.is_ok() && tray_host_available();
            if !preferences.tray_available { preferences.warnings.push("TRAY_UNAVAILABLE: System tray creation or host detection failed; silent start and hide-to-tray are disabled for this session.".into()); }
            if let Ok(agent) = agent {
                app.manage(agent);
            } else {
                preferences.warnings.push("AGENT_UNAVAILABLE: The local agent socket could not be started; the CLI and Skill will use the configuration file directly.".into());
            }
            let silent_argument = std::env::args_os().skip(1).any(|argument| argument == "--silent");
            let visible = preferences.show_on_startup(silent_argument);
            app.manage(Arc::new(Mutex::new(preferences)));
            if visible { show(app.handle()); }
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let state = window.app_handle().state::<Preferences>();
                let close_to_tray = state
                    .lock()
                    .is_ok_and(|state| state.settings.close_to_tray && state.tray_available);
                if close_to_tray && window.hide().is_ok() {
                    api.prevent_close();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            config_read,
            config_save,
            config_check,
            config_test,
            endpoint_read,
            endpoint_save,
            endpoint_check,
            endpoint_test,
            model_commands::chat_models,
            model_commands::chat_model_save,
            model_commands::chat_model_remove,
            model_commands::chat_model_set_default,
            model_commands::model_test,
            model_commands::model_test_all,
            history_list,
            settings_read,
            settings_save,
            sync_read,
            sync_save_settings,
            model_commands::sync_save_backup_targets,
            sync_add_item,
            sync_remove_item,
            sync_set_item_enabled,
            sync_run,
            sync_run_application,
            sync_set_application_auto_sync,
            sync_test_repository,
            sync_create_repository,
            sync_register_application,
            sync_save_policy,
            sync_history,
            sync_cleanup,
            sync_export_archive,
            sync_import_archive,
            autostart_set,
            window_hide,
            window_control
        ])
        .build(context)
        .expect("AI配置管理器 could not start");
    app.run(|app, event| {
        if matches!(event, tauri::RunEvent::Exit) {
            if let Some(scheduler) = app.try_state::<sync_scheduler::SyncScheduler>() {
                scheduler.stop();
            }
            if let Some(server) = app.try_state::<agent_server::AgentServer>() {
                server.stop();
            }
        }
    });
}
