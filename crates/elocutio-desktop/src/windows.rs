//! Functions to manage the main windows involved in Elocutio

use std::path::Path;

use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use tauri_plugin_opener::OpenerExt;
use tracing::error;

#[cfg(target_os = "windows")]
const WINDOWS_RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const WINDOWS_AUTOSTART_ARG: &str = "--autostart";

/// Formats a Windows `HKCU\...\Run` command with `exe_path` wrapped in double quotes so
/// user-profile or install paths containing spaces launch cleanly.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn format_windows_autostart_command(exe_path: &Path) -> String {
    let raw = exe_path.to_string_lossy();
    let trimmed = raw.trim().trim_matches('"');
    format!("\"{trimmed}\" {WINDOWS_AUTOSTART_ARG}")
}

/// Returns whether an executable path points inside a Cargo debug target folder.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn is_debug_build_exe_path(exe_path: &Path) -> bool {
    let lower = exe_path.to_string_lossy().to_ascii_lowercase();
    lower.contains(r"\target\debug\") || lower.contains("/target/debug/")
}

/// Returns whether an existing Windows `Run` value is missing, unquoted, missing `--autostart`,
/// or points to a stale/different/debug executable path than `expected_exe`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn windows_autostart_value_needs_repair(
    existing_value: Option<&str>,
    expected_exe: &Path,
) -> bool {
    let Some(existing) = existing_value.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let expected = format_windows_autostart_command(expected_exe);
    !existing.starts_with('"') || !existing.eq_ignore_ascii_case(&expected)
}

#[cfg(target_os = "windows")]
struct RegKeyGuard(windows::Win32::System::Registry::HKEY);

#[cfg(target_os = "windows")]
impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = windows::Win32::System::Registry::RegCloseKey(self.0);
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn to_wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(target_os = "windows")]
fn read_windows_run_entry(value_name: &str) -> Result<Option<String>, String> {
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, REG_VALUE_TYPE, RegOpenKeyExW, RegQueryValueExW,
    };
    use windows::core::PCWSTR;

    let subkey = to_wide_nul(WINDOWS_RUN_SUBKEY);
    let mut hkey = HKEY::default();
    let open_err = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_QUERY_VALUE,
            &mut hkey,
        )
    };
    if open_err == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if open_err != ERROR_SUCCESS {
        return Err(format!("RegOpenKeyExW failed: {:?}", open_err));
    }
    let _guard = RegKeyGuard(hkey);

    let name_wide = to_wide_nul(value_name);
    let mut reg_type = REG_VALUE_TYPE::default();
    let mut byte_len: u32 = 0;
    let query_len_err = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(name_wide.as_ptr()),
            None,
            Some(&mut reg_type),
            None,
            Some(&mut byte_len),
        )
    };
    if query_len_err == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if query_len_err != ERROR_SUCCESS {
        return Err(format!(
            "RegQueryValueExW length failed: {:?}",
            query_len_err
        ));
    }
    if byte_len == 0 {
        return Ok(Some(String::new()));
    }

    let word_len = (byte_len as usize).div_ceil(2);
    let mut wide_buf = vec![0u16; word_len];
    let mut actual_bytes = (wide_buf.len() * 2) as u32;
    let query_err = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(name_wide.as_ptr()),
            None,
            Some(&mut reg_type),
            Some(wide_buf.as_mut_ptr() as *mut u8),
            Some(&mut actual_bytes),
        )
    };
    if query_err != ERROR_SUCCESS {
        return Err(format!("RegQueryValueExW failed: {:?}", query_err));
    }
    let used_words = ((actual_bytes as usize) / 2).min(wide_buf.len());
    let text = String::from_utf16_lossy(&wide_buf[..used_words])
        .trim_end_matches('\0')
        .to_string();
    Ok(Some(text))
}

#[cfg(target_os = "windows")]
fn write_windows_run_entry(value_name: &str, command: &str) -> Result<(), String> {
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCreateKeyExW,
        RegSetValueExW,
    };
    use windows::core::PCWSTR;

    let subkey = to_wide_nul(WINDOWS_RUN_SUBKEY);
    let mut hkey = HKEY::default();
    let create_err = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
    };
    if create_err != ERROR_SUCCESS {
        return Err(format!("RegCreateKeyExW failed: {:?}", create_err));
    }
    let _guard = RegKeyGuard(hkey);

    let name_wide = to_wide_nul(value_name);
    let value_wide = to_wide_nul(command);
    let value_bytes = unsafe {
        std::slice::from_raw_parts(value_wide.as_ptr() as *const u8, value_wide.len() * 2)
    };
    let set_err = unsafe {
        RegSetValueExW(
            hkey,
            PCWSTR(name_wide.as_ptr()),
            Some(0),
            REG_SZ,
            Some(value_bytes),
        )
    };
    if set_err != ERROR_SUCCESS {
        return Err(format!("RegSetValueExW failed: {:?}", set_err));
    }
    Ok(())
}

/// Ensures `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\<value_name>` stores a properly
/// quoted `"<exe_path>" --autostart` command in release builds. In `debug_assertions` or when
/// running out of `target\debug\`, never registers or overwrites the release startup entry.
#[cfg(target_os = "windows")]
pub fn sync_windows_autostart_run_entry(
    value_name: &str,
    force_enable: bool,
) -> Result<bool, String> {
    let exe_path = std::env::current_exe().map_err(|e| e.to_string())?;
    if cfg!(debug_assertions) || is_debug_build_exe_path(&exe_path) {
        return Ok(false);
    }

    let existing = read_windows_run_entry(value_name)?;
    if existing.is_none() && !force_enable {
        return Ok(false);
    }

    if windows_autostart_value_needs_repair(existing.as_deref(), &exe_path) {
        let quoted_cmd = format_windows_autostart_command(&exe_path);
        write_windows_run_entry(value_name, &quoted_cmd)?;
    }

    Ok(true)
}

/// Synchronize macOS Dock visibility with the application's open windows.
///
/// Minimized windows still count as open. Exclude a destroyed window explicitly because
/// it may still be registered when its destruction event is delivered. Highlighter
/// windows belong to a separate process and do not affect this policy.
#[cfg(target_os = "macos")]
pub fn sync_dock_visibility(app: &AppHandle, destroyed_label: Option<&str>) -> tauri::Result<()> {
    let windows = app.webview_windows();
    let policy = activation_policy_for_windows(windows.keys().map(String::as_str), destroyed_label);
    let restore_icon = matches!(policy, tauri::ActivationPolicy::Regular);
    app.set_activation_policy(policy)?;

    if restore_icon {
        let _ = app
            .run_on_main_thread(restore_dock_icon)
            .inspect_err(|err| error!("Could not schedule Dock icon restoration: {err}"));
    }

    Ok(())
}

/// Reapply the bundled icon after restoring the app's Dock presence.
///
/// Tauri assigns the development-mode icon only at startup; recreating the Dock
/// entry can lose that image. Run this on the main thread after selecting Regular
/// policy, loading the embedded icon rather than relying on cached native state.
#[cfg(target_os = "macos")]
fn restore_dock_icon() {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    let Some(mtm) = MainThreadMarker::new() else {
        error!("Dock icon restoration must run on the main thread");
        return;
    };
    let Some(icon_bytes) = crate::dock_icon_icns() else {
        return;
    };
    let data = NSData::with_bytes(icon_bytes);
    let Some(image) = NSImage::initWithData(mtm.alloc(), &data) else {
        error!("Could not decode the bundled Dock icon");
        return;
    };

    // SAFETY: The setter receives a non-nil image, and AppKit is accessed on the main thread.
    unsafe { NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&image)) };
}

/// Select the activation policy from open window labels, ignoring a destroyed window
/// and the background `elo-overlay` window.
#[cfg(target_os = "macos")]
fn activation_policy_for_windows<'a>(
    mut labels: impl Iterator<Item = &'a str>,
    destroyed_label: Option<&str>,
) -> tauri::ActivationPolicy {
    if labels.any(|label| label != "elo-overlay" && Some(label) != destroyed_label) {
        tauri::ActivationPolicy::Regular
    } else {
        tauri::ActivationPolicy::Accessory
    }
}

/// Present a registered window after restoring its macOS Dock presence.
///
/// New windows are built hidden so activation policy changes precede showing and
/// focusing them. Failed window creation therefore leaves the policy unchanged.
fn show_window(window: WebviewWindow) -> tauri::Result<()> {
    crate::elo_overlay::set_overlay_input_focus(false);
    #[cfg(target_os = "macos")]
    sync_dock_visibility(window.app_handle(), None)?;

    if window.is_minimized().unwrap_or(false) {
        let _ = window.unminimize();
    }
    window.show()?;
    window.set_focus()
}

/// Returns whether closing `label` on Windows should hide it to the tray instead of destroying
/// the WebView window.
pub fn should_hide_window_on_close(is_windows: bool, label: &str) -> bool {
    is_windows && matches!(label, "settings" | "editor")
}

/// Open the editor window, focusing the main Elocutio Studio window.
pub fn show_editor_window(app: &tauri::AppHandle) -> tauri::Result<()> {
    show_settings_window(app)
}

/// Open the main Elocutio Studio & Settings window, focusing it if it already exists.
pub fn show_settings_window(app: &tauri::AppHandle) -> tauri::Result<()> {
    if let Some(window) = app.get_webview_window("settings") {
        return show_window(window);
    }

    let window = WebviewWindowBuilder::new(app, "settings", WebviewUrl::App("index.html".into()))
        .title("Elocutio — Writing Studio & Settings")
        .inner_size(1240.0, 820.0)
        .min_inner_size(940.0, 620.0)
        .center()
        .visible(false)
        .build()?;

    show_window(window)
}

/// Open the browser to an issue report page.
#[allow(dead_code)]
pub fn open_issue_report(app: &AppHandle) {
    let _ = app
        .opener()
        .open_url(
            "https://github.com/pri-te-sh/elocutio/issues/new/choose",
            None::<&str>,
        )
        .inspect_err(|err| error!("failed to open issue report URL: {err}"));
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{
        format_windows_autostart_command, is_debug_build_exe_path, should_hide_window_on_close,
        windows_autostart_value_needs_repair,
    };

    #[test]
    fn windows_hides_studio_windows_to_tray_on_close() {
        assert!(should_hide_window_on_close(true, "settings"));
        assert!(should_hide_window_on_close(true, "editor"));
        assert!(!should_hide_window_on_close(true, "elo-overlay"));
        assert!(!should_hide_window_on_close(false, "settings"));
    }

    #[test]
    fn quotes_windows_autostart_paths_with_spaces_and_detects_unquoted_or_stale_entries() {
        let release_exe =
            Path::new(r"C:\Users\Krutarth Sailor\AppData\Local\Elocutio\elocutio-windows.exe");
        let expected = format_windows_autostart_command(release_exe);
        assert_eq!(
            expected,
            r#""C:\Users\Krutarth Sailor\AppData\Local\Elocutio\elocutio-windows.exe" --autostart"#
        );

        // Missing or unquoted entries (e.g. from tauri-plugin-autostart) require repair.
        assert!(windows_autostart_value_needs_repair(None, release_exe));
        assert!(windows_autostart_value_needs_repair(Some(""), release_exe));
        assert!(windows_autostart_value_needs_repair(
            Some(
                r"C:\Users\Krutarth Sailor\AppData\Local\Elocutio\elocutio-windows.exe --autostart"
            ),
            release_exe
        ));

        // Stale or debug target paths require repair.
        let debug_exe =
            Path::new(r"C:\Users\Krutarth Sailor\repo\target\debug\elocutio-windows.exe");
        assert!(is_debug_build_exe_path(debug_exe));
        assert!(!is_debug_build_exe_path(release_exe));
        assert!(windows_autostart_value_needs_repair(
            Some(&format_windows_autostart_command(debug_exe)),
            release_exe
        ));

        // Properly quoted matching path does not need repair.
        assert!(!windows_autostart_value_needs_repair(
            Some(&expected),
            release_exe
        ));
    }
}
