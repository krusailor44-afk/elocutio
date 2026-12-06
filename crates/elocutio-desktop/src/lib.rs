use std::io::stderr;
use std::sync::{Arc, OnceLock, RwLock};

use clap::Parser;
use serde::Serialize;
use tauri::Manager as _;
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};
use tokio::{runtime::Builder, sync::Mutex};
use tracing::{Level, error};
use tracing_subscriber::FmtSubscriber;

use crate::args::Args;
use crate::config::Config;
use crate::highlighter_service::HighlighterService;
use crate::os_broker::{AccessibilityPermissionStatus, DynBroker};
use crate::tray::set_up_tray_menu;

pub mod app_matrix;
mod app_matrix_consistency;
mod args;
mod auto_analyze;
mod coalesce;
pub mod color;
mod commands;
pub mod config;
pub mod context_ranker;
pub mod elo_overlay;
pub mod events;
pub mod feedback;
pub mod gate;
pub mod highlighter_service;
pub mod lint_kind_color;
pub mod llm_analysis;
pub mod llm_cache;
mod main_thread;
pub mod matrix;
pub mod network_log;
pub mod openrouter;
pub mod os_broker;
pub mod personalization_db;
pub mod preview;
pub mod quality;

#[cfg(all(target_os = "windows", target_env = "msvc"))]
#[unsafe(link_section = ".drectve")]
#[used]
static COMMON_CONTROLS_V6_MANIFEST: [u8; 168] = *b" /MANIFESTDEPENDENCY:\"type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'\" ";
pub mod rect;
pub mod rewrite;
mod tray;
pub mod undo;
pub mod updates;
pub mod usage;
pub mod voice;
pub mod widget_anchor;
mod windows;

#[cfg(target_os = "macos")]
pub use windows::sync_dock_visibility;

/// Policy callback passed to platform brokers to decide whether an app ID is enabled.
pub type IntegrationPolicy = Box<dyn FnMut(&str) -> bool + Send + Sync>;

/// Factory closure that creates a platform-specific [`os_broker::OsBroker`].
pub type BrokerFactory = Box<dyn Fn(IntegrationPolicy) -> DynBroker + Send + Sync>;

/// Platform-specific hooks provided by each desktop shell (`apps/macos`, `apps/windows`).
pub struct DesktopHooks {
    pub create_broker: BrokerFactory,
    pub is_elocutio: fn(&str) -> bool,
    pub warm_app_catalog: fn() -> Result<(), String>,
    pub cursor_position: fn() -> Option<egui::Pos2>,
    pub on_setup: fn(&tauri::AppHandle) -> tauri::Result<()>,
    pub on_window_destroyed: fn(&tauri::AppHandle, &str),
    pub on_exit: fn(),
    pub dock_icon_icns: Option<&'static [u8]>,
}

static DESKTOP_HOOKS: OnceLock<DesktopHooks> = OnceLock::new();

pub(crate) fn is_elocutio_app(app_id: &str) -> bool {
    DESKTOP_HOOKS
        .get()
        .is_some_and(|hooks| (hooks.is_elocutio)(app_id))
}

pub(crate) fn create_broker(policy: IntegrationPolicy) -> DynBroker {
    if let Some(hooks) = DESKTOP_HOOKS.get() {
        (hooks.create_broker)(policy)
    } else {
        Box::new(os_broker::NoopBroker)
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn hook_cursor_position() -> Option<egui::Pos2> {
    DESKTOP_HOOKS
        .get()
        .and_then(|hooks| (hooks.cursor_position)())
}

#[cfg(target_os = "macos")]
pub(crate) fn dock_icon_icns() -> Option<&'static [u8]> {
    DESKTOP_HOOKS.get().and_then(|hooks| hooks.dock_icon_icns)
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct IntegrationView {
    pub bundle_id: String,
    pub enabled: bool,
    pub display_name: String,
}

/// Returns the primary action shortcut modifiers and user-facing Rewrite Selection hint.
///
/// Windows avoids `ALT | SUPER`, which conflicts with Windows Shell and Copilot/OS bindings.
pub fn platform_action_shortcut_spec(is_macos: bool) -> (Modifiers, &'static str) {
    if is_macos {
        (Modifiers::ALT | Modifiers::SUPER, "⌥⌘E")
    } else {
        (
            Modifiers::CONTROL | Modifiers::ALT | Modifiers::SHIFT,
            "Ctrl+Alt+Shift+E",
        )
    }
}

/// Returns the modifier chord for global card-navigation shortcuts.
///
/// On Windows, bare `Ctrl+Alt` collides with `AltGr` on international keyboard layouts, and
/// `Ctrl+Alt+Shift` is reserved for action shortcuts (`E`/`A`/`Z`), so `Alt+Shift` is used.
pub fn platform_card_shortcut_modifiers(is_macos: bool) -> Modifiers {
    if is_macos {
        Modifiers::CONTROL | Modifiers::ALT
    } else {
        Modifiers::ALT | Modifiers::SHIFT
    }
}

/// Registers the system-wide Rewrite Selection, Analyze Field, Undo, and card shortcuts.
fn register_shortcuts(app: &tauri::AppHandle) {
    let (action_mods, rewrite_hint) = platform_action_shortcut_spec(cfg!(target_os = "macos"));

    let shortcut = Shortcut::new(Some(action_mods), Code::KeyE);
    let hint = rewrite_hint.to_string();
    let result = app
        .global_shortcut()
        .on_shortcut(shortcut, move |app, _shortcut, event| {
            if event.state() != ShortcutState::Pressed {
                return;
            }

            let app = app.clone();
            let hint = hint.clone();
            tauri::async_runtime::spawn(async move {
                if crate::rewrite::load_pending().ok().flatten().is_some() {
                    match crate::rewrite::apply_pending(&app).await {
                        Ok(message) => crate::rewrite::notify(&app, "Elocutio", &message),
                        Err(error) => crate::rewrite::notify(&app, "Rewrite failed", &error),
                    }
                } else {
                    match crate::rewrite::preview_selection(&app).await {
                        Ok(pending) => crate::rewrite::notify(
                            &app,
                            "Elocutio rewrite ready",
                            &format!(
                                "Press {hint} again to apply. {} → {} characters.",
                                pending.original.chars().count(),
                                pending.rewritten.chars().count()
                            ),
                        ),
                        Err(error) => crate::rewrite::notify(&app, "Rewrite failed", &error),
                    }
                }
            });
        });

    if let Err(error) = result {
        eprintln!("Could not register the Rewrite Selection shortcut: {error}");
    }

    let analyze_shortcut = Shortcut::new(Some(action_mods), Code::KeyA);
    let analyze_result =
        app.global_shortcut()
            .on_shortcut(analyze_shortcut, |app, _shortcut, event| {
                if event.state() != ShortcutState::Pressed {
                    return;
                }

                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    let result = crate::llm_analysis::analyze_focused_field(&app).await;
                    crate::llm_analysis::notify_result(&app, result);
                });
            });

    if let Err(error) = analyze_result {
        eprintln!("Could not register the Analyze Field shortcut: {error}");
    }

    let undo_shortcut = Shortcut::new(Some(action_mods), Code::KeyZ);
    let undo_result = app
        .global_shortcut()
        .on_shortcut(undo_shortcut, |app, _shortcut, event| {
            if event.state() != ShortcutState::Pressed {
                return;
            }

            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                match crate::undo::undo_last_edit(&app).await {
                    Ok(message) => crate::rewrite::notify(&app, "Elocutio undo", &message),
                    Err(error) => crate::rewrite::notify(&app, "Nothing to undo", &error),
                }
            });
        });

    if let Err(error) = undo_result {
        eprintln!("Could not register the Elocutio Undo shortcut: {error}");
    }

    register_card_shortcuts(app);
}

fn register_card_shortcuts(app: &tauri::AppHandle) {
    use crate::config::CardCommand;

    let card_mods = platform_card_shortcut_modifiers(cfg!(target_os = "macos"));
    let bindings: [(Modifiers, Code, CardCommand, &str); 6] = [
        (card_mods, Code::KeyG, CardCommand::Focus, "focus the card"),
        (
            card_mods,
            Code::KeyN,
            CardCommand::NextSuggestion,
            "next suggestion",
        ),
        (
            card_mods,
            Code::KeyB,
            CardCommand::PreviousSuggestion,
            "previous suggestion",
        ),
        (
            card_mods,
            Code::KeyA,
            CardCommand::Accept,
            "accept the suggestion",
        ),
        (
            card_mods,
            Code::KeyD,
            CardCommand::Dismiss,
            "dismiss the suggestion",
        ),
        (card_mods, Code::KeyK, CardCommand::Close, "close the card"),
    ];

    for (modifiers, code, command, label) in bindings {
        let shortcut = Shortcut::new(Some(modifiers), code);
        let result = app
            .global_shortcut()
            .on_shortcut(shortcut, move |app, _shortcut, event| {
                if event.state() != ShortcutState::Pressed {
                    return;
                }
                request_card_command(app, command);
            });
        if let Err(error) = result {
            eprintln!("Could not register the shortcut to {label}: {error}");
            #[cfg(target_os = "windows")]
            crate::rewrite::notify(
                app,
                "Shortcut unavailable",
                &format!("Could not register the shortcut to {label}: {error}"),
            );
        }
    }
}

fn request_card_command(app: &tauri::AppHandle, command: crate::config::CardCommand) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<Arc<Mutex<Config>>>();
        let mut config = state.lock().await;
        config.card_command = Some(command);
        drop(config);
        elo_overlay::request_refresh();
    });
}

fn warm_app_search_cache() {
    tauri::async_runtime::spawn_blocking(move || {
        let result = DESKTOP_HOOKS
            .get()
            .map_or(Ok(()), |hooks| (hooks.warm_app_catalog)());

        if let Err(error) = result {
            eprintln!("failed to warm app search cache: {error}");
        }
    });
}

fn watch_highlighter(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        const WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
        const MAX_RESTARTS: u32 = 5;
        const RESTART_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(30);

        let mut restarts: u32 = 0;
        let mut last_restart = std::time::Instant::now() - RESTART_COOLDOWN;

        loop {
            tokio::time::sleep(WATCH_INTERVAL).await;

            let service = app.state::<HighlighterService>();
            if service.is_running() {
                continue;
            }

            let enabled = {
                let config = app.state::<Arc<Mutex<Config>>>();
                let config = config.lock().await;
                config.highlighter_service_enabled
            };
            if !enabled {
                continue;
            }

            let granted = {
                let broker = app.state::<RwLock<DynBroker>>();
                broker
                    .read()
                    .map(|broker| {
                        broker.accessibility_permission_status()
                            == AccessibilityPermissionStatus::Granted
                    })
                    .unwrap_or(false)
            };
            if !granted {
                continue;
            }

            if restarts >= MAX_RESTARTS {
                continue;
            }
            if last_restart.elapsed() < RESTART_COOLDOWN {
                continue;
            }

            restarts += 1;
            last_restart = std::time::Instant::now();
            tracing::warn!(restarts, "highlighter stopped; restarting it");
            if let Err(error) = service.start() {
                tracing::warn!(%error, "could not restart the highlighter");
            }
        }
    });
}

/// Initializes logging, parses CLI flags, and runs the shared Tauri desktop shell.
pub fn run(context: tauri::Context, hooks: DesktopHooks) {
    let subscriber = FmtSubscriber::builder()
        .map_writer(move |_| stderr)
        .with_ansi(false)
        .with_max_level(if cfg!(debug_assertions) {
            Level::INFO
        } else {
            Level::WARN
        })
        .finish();

    let _ = tracing::subscriber::set_global_default(subscriber);

    let _args = Args::parse();
    let _ = DESKTOP_HOOKS.set(hooks);
    run_tauri(context);
}

fn run_tauri(context: tauri::Context) {
    let async_runtime = Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to build config runtime");

    let is_first_launch = match Config::main_config_exists() {
        Ok(exists) => !exists,
        Err(error) => {
            eprintln!("failed to check config existence: {error}");
            false
        }
    };

    let mut config = if is_first_launch {
        let config = Config::new();

        if let Err(error) = async_runtime.block_on(config.save_to_system()) {
            eprintln!("failed to save initial config: {error}");
        }

        config
    } else {
        match async_runtime.block_on(Config::load_from_system()) {
            Ok(config) => config,
            Err(error) => {
                eprintln!("failed to load config, using defaults: {error}");
                Config::new()
            }
        }
    };

    if config.merge_curated_integrations()
        && let Err(error) = async_runtime.block_on(config.save_to_system())
    {
        eprintln!("failed to save merged integrations: {error}");
    }

    if let Err(error) = personalization_db::sync_and_status(&config) {
        eprintln!("failed to sync personalization sqlite db on startup: {error}");
    }

    let broker = create_broker(Box::new(|_| false));

    let accessibility_status = broker.accessibility_permission_status();
    let should_start_highlighter = config.highlighter_service_enabled
        && accessibility_status == AccessibilityPermissionStatus::Granted;
    let onboarding_completed = config.onboarding_completed;
    tracing::info!(
        ?accessibility_status,
        should_start_highlighter,
        "Elocutio desktop starting"
    );
    let config = Arc::new(Mutex::new(config));

    let builder = tauri::Builder::default()
        .manage(config.clone())
        .manage(RwLock::new(broker))
        .manage(async_runtime);

    #[cfg(target_os = "windows")]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
        if !should_skip_show_on_second_instance(&argv)
            && let Err(error) = windows::show_settings_window(app)
        {
            tracing::warn!("Could not show settings window from second instance: {error}");
        }
    }));

    #[cfg(target_os = "windows")]
    let autostart_args: Option<Vec<&'static str>> = Some(vec!["--autostart"]);
    #[cfg(not(target_os = "windows"))]
    let autostart_args: Option<Vec<&'static str>> = None;

    builder
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            autostart_args,
        ))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_os::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .invoke_handler(commands::application_message_handler())
        .setup(move |app| {
            let suggestion_count = std::sync::Arc::new(crate::config::SuggestionCount::default());
            let highlighter_service = HighlighterService::new(suggestion_count.clone());
            elo_overlay::start(app.handle().clone(), config, suggestion_count);
            if should_start_highlighter {
                match highlighter_service.start() {
                    Ok(started) => tracing::info!(started, "elo overlay service started"),
                    Err(err) => error!("Unable to start elo overlay: {err}"),
                }
            }
            app.manage(highlighter_service);

            set_up_tray_menu(app.handle())?;
            register_shortcuts(app.handle());
            if let Some(hooks) = DESKTOP_HOOKS.get() {
                (hooks.on_setup)(app.handle())?;
            }
            auto_analyze::start(app.handle().clone());
            warm_app_search_cache();
            watch_highlighter(app.handle().clone());

            let _ = is_first_launch;
            let _ = onboarding_completed;
            #[cfg(target_os = "windows")]
            {
                let _ = windows::sync_windows_autostart_run_entry(&app.package_info().name, false);
                if !Args::parse().should_start_hidden() {
                    windows::show_settings_window(app.handle())?;
                }
            }
            #[cfg(not(target_os = "windows"))]
            windows::show_settings_window(app.handle())?;

            Ok(())
        })
        .build(context)
        .expect("error while building tauri application")
        .run(|app, event| {
            if let tauri::RunEvent::WindowEvent {
                label,
                event: tauri::WindowEvent::CloseRequested { api, .. },
                ..
            } = &event
                && windows::should_hide_window_on_close(cfg!(target_os = "windows"), label)
            {
                api.prevent_close();
                if let Some(window) = app.get_webview_window(label) {
                    let _ = window.hide();
                }
            }

            if let tauri::RunEvent::WindowEvent {
                label,
                event: tauri::WindowEvent::Destroyed,
                ..
            } = &event
                && let Some(hooks) = DESKTOP_HOOKS.get()
            {
                (hooks.on_window_destroyed)(app, label);
            }

            if let tauri::RunEvent::Exit = event {
                elo_overlay::shutdown();
                if let Some(hooks) = DESKTOP_HOOKS.get() {
                    (hooks.on_exit)();
                }
            }

            if let tauri::RunEvent::ExitRequested {
                code: None, api, ..
            } = event
            {
                api.prevent_exit();
            }
        });
}

#[cfg(target_os = "windows")]
fn should_skip_show_on_second_instance(argv: &[String]) -> bool {
    argv.iter().any(|arg| arg == "--autostart")
}

#[cfg(test)]
mod shortcut_tests {
    use super::{platform_action_shortcut_spec, platform_card_shortcut_modifiers};
    use tauri_plugin_global_shortcut::Modifiers;

    #[test]
    fn windows_action_shortcut_avoids_super_key() {
        let (mods, hint) = platform_action_shortcut_spec(false);
        assert!(!mods.contains(Modifiers::SUPER));
        assert_eq!(mods, Modifiers::CONTROL | Modifiers::ALT | Modifiers::SHIFT);
        assert_eq!(hint, "Ctrl+Alt+Shift+E");
    }

    #[test]
    fn macos_action_shortcut_uses_alt_super() {
        let (mods, hint) = platform_action_shortcut_spec(true);
        assert_eq!(mods, Modifiers::ALT | Modifiers::SUPER);
        assert_eq!(hint, "⌥⌘E");
    }

    #[test]
    fn windows_card_shortcuts_avoid_altgr_and_action_chords() {
        let card_mods = platform_card_shortcut_modifiers(false);
        let (action_mods, _) = platform_action_shortcut_spec(false);
        assert_ne!(card_mods, Modifiers::CONTROL | Modifiers::ALT);
        assert!(!card_mods.contains(Modifiers::SUPER));
        assert_ne!(card_mods, action_mods);
    }

    #[test]
    fn macos_card_shortcuts_keep_control_alt() {
        assert_eq!(
            platform_card_shortcut_modifiers(true),
            Modifiers::CONTROL | Modifiers::ALT
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn second_instance_shows_window_unless_autostart_arg_passed() {
        assert!(!super::should_skip_show_on_second_instance(&[]));
        assert!(!super::should_skip_show_on_second_instance(&[
            "elocutio.exe".to_string()
        ]));
        assert!(super::should_skip_show_on_second_instance(&[
            "elocutio.exe".to_string(),
            "--autostart".to_string()
        ]));
    }
}
