#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use elocutio_desktop::DesktopHooks;
use elocutio_desktop::os_broker::OsBroker;

#[cfg(target_os = "windows")]
mod windows_broker;

#[cfg(target_os = "windows")]
fn create_windows_broker(
    policy: elocutio_desktop::IntegrationPolicy,
) -> elocutio_desktop::os_broker::DynBroker {
    Box::new(windows_broker::WindowsBroker::new(policy))
}

#[cfg(not(target_os = "windows"))]
fn create_windows_broker(
    _policy: elocutio_desktop::IntegrationPolicy,
) -> elocutio_desktop::os_broker::DynBroker {
    Box::new(elocutio_desktop::os_broker::NoopBroker)
}

fn is_elocutio(app_id: &str) -> bool {
    #[cfg(target_os = "windows")]
    {
        windows_broker::WindowsBroker::is_elocutio(app_id)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = app_id;
        false
    }
}

fn warm_app_catalog() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        windows_broker::WindowsBroker::warm_app_catalog()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(())
    }
}

fn cursor_position() -> Option<egui::Pos2> {
    #[cfg(target_os = "windows")]
    {
        windows_broker::cursor_position_now()
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

fn on_setup(_app: &tauri::AppHandle) -> tauri::Result<()> {
    Ok(())
}

fn on_window_destroyed(_app: &tauri::AppHandle, _label: &str) {}

fn on_exit() {}

pub fn main() {
    let hooks = DesktopHooks {
        create_broker: Box::new(create_windows_broker),
        is_elocutio,
        warm_app_catalog,
        cursor_position,
        on_setup,
        on_window_destroyed,
        on_exit,
        dock_icon_icns: None,
    };
    elocutio_desktop::run(tauri::generate_context!(), hooks);
}
