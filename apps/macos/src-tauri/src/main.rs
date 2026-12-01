#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use elocutio_desktop::DesktopHooks;
use elocutio_desktop::os_broker::OsBroker;

#[cfg(target_os = "macos")]
pub mod apple_fm_bridge;
#[cfg(target_os = "macos")]
mod mac_broker;
#[cfg(target_os = "macos")]
mod pasteboard;

#[cfg(target_os = "macos")]
fn create_macos_broker(
    policy: elocutio_desktop::IntegrationPolicy,
) -> elocutio_desktop::os_broker::DynBroker {
    Box::new(mac_broker::MacBroker::new(policy))
}

#[cfg(not(target_os = "macos"))]
fn create_macos_broker(
    _policy: elocutio_desktop::IntegrationPolicy,
) -> elocutio_desktop::os_broker::DynBroker {
    Box::new(elocutio_desktop::os_broker::NoopBroker)
}

fn is_elocutio(app_id: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        mac_broker::MacBroker::is_elocutio(app_id)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app_id;
        false
    }
}

fn warm_app_catalog() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        mac_broker::MacBroker::warm_app_catalog()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(())
    }
}

fn on_setup(app: &tauri::AppHandle) -> tauri::Result<()> {
    #[cfg(target_os = "macos")]
    {
        apple_fm_bridge::start();
        elocutio_desktop::sync_dock_visibility(app, None)?;
    }
    #[cfg(not(target_os = "macos"))]
    let _ = app;
    Ok(())
}

fn on_window_destroyed(app: &tauri::AppHandle, label: &str) {
    #[cfg(target_os = "macos")]
    if let Err(err) = elocutio_desktop::sync_dock_visibility(app, Some(label)) {
        tracing::error!("Could not update Dock visibility: {err}");
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (app, label);
}

fn on_exit() {
    #[cfg(target_os = "macos")]
    mac_broker::release_accessibility_activation_on_exit();
}

pub fn main() {
    let hooks = DesktopHooks {
        create_broker: Box::new(create_macos_broker),
        is_elocutio,
        warm_app_catalog,
        cursor_position: || None,
        on_setup,
        on_window_destroyed,
        on_exit,
        dock_icon_icns: Some(include_bytes!("../icons/icon.icns")),
    };
    elocutio_desktop::run(tauri::generate_context!(), hooks);
}
