//! Transient Windows clipboard snapshot/restore and synthetic Ctrl+A / Ctrl+V input.
//!
//! Mirrors the safety invariants of macOS `pasteboard.rs`:
//! - Snapshots all HGLOBAL-backed clipboard formats before writing temporary rewrite text.
//! - Marks temporary writes with `CanIncludeInClipboardHistory = 0`,
//!   `CanUploadToCloudClipboard = 0`, and `ExcludeClipboardContentFromMonitorProcessing = 1`
//!   so Windows Clipboard History (`Win+V`) and Cloud Sync do not retain transient edits.
//! - Checks `GetClipboardSequenceNumber()` before restoring so an intervening copy made by the
//!   user in another app is never overwritten.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::copy_nonoverlapping;
use std::time::Duration;

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    GetClipboardFormatNameW, GetClipboardSequenceNumber, OpenClipboard, RegisterClipboardFormatW,
    SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY, VK_A, VK_CONTROL, VK_LBUTTON, VK_LWIN, VK_MENU,
    VK_RBUTTON, VK_RWIN, VK_SHIFT, VK_V,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, SetForegroundWindow,
};
use windows::core::PCWSTR;

const MAX_CLIPBOARD_FORMAT_BYTES: usize = 64 * 1024 * 1024;
const CLIPBOARD_OPEN_ATTEMPTS: usize = 6;
const CLIPBOARD_RETRY_DELAY: Duration = Duration::from_millis(12);

const CF_TEXT_ID: u32 = 1;
const CF_BITMAP_ID: u32 = 2;
const CF_METAFILEPICT_ID: u32 = 3;
const CF_SYLK_ID: u32 = 4;
const CF_DIF_ID: u32 = 5;
const CF_TIFF_ID: u32 = 6;
const CF_OEMTEXT_ID: u32 = 7;
const CF_DIB_ID: u32 = 8;
const CF_PALETTE_ID: u32 = 9;
const CF_RIFF_ID: u32 = 11;
const CF_WAVE_ID: u32 = 12;
const CF_ENHMETAFILE_ID: u32 = 14;
const CF_HDROP_ID: u32 = 15;
const CF_LOCALE_ID: u32 = 16;
const CF_DIBV5_ID: u32 = 17;
const CF_OWNERDISPLAY_ID: u32 = 0x0080;
const CF_DSPBITMAP_ID: u32 = 0x0082;
const CF_DSPMETAFILEPICT_ID: u32 = 0x0083;
const CF_DSPENHMETAFILE_ID: u32 = 0x008E;

const HISTORY_OPT_OUT_FORMAT: &str = "CanIncludeInClipboardHistory";
const CLOUD_OPT_OUT_FORMAT: &str = "CanUploadToCloudClipboard";
const MONITOR_OPT_OUT_FORMAT: &str = "ExcludeClipboardContentFromMonitorProcessing";

/// Saved formats from the Windows clipboard before a transient rewrite paste.
pub struct ClipboardSnapshot {
    items: Vec<(u32, Vec<u8>)>,
    exclusion_markers: Vec<(u32, Vec<u8>)>,
    unsupported_formats: Vec<String>,
    transient_sequence_number: u32,
}

impl ClipboardSnapshot {
    /// True if every format on the clipboard could be captured for lossless restoration.
    pub fn is_lossless(&self) -> bool {
        self.unsupported_formats.is_empty()
    }

    /// Names of clipboard formats that could not be safely captured (for example GDI bitmaps).
    pub fn unsupported_types(&self) -> &[String] {
        &self.unsupported_formats
    }
}

struct ClipboardOpenGuard;

impl ClipboardOpenGuard {
    fn acquire() -> Result<Self, String> {
        let mut last_error = None;
        for attempt in 0..CLIPBOARD_OPEN_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(CLIPBOARD_RETRY_DELAY);
            }
            match unsafe { OpenClipboard(None) } {
                Ok(()) => return Ok(Self),
                Err(error) => last_error = Some(error.to_string()),
            }
        }
        Err(format!(
            "Could not open the Windows clipboard: {}",
            last_error.unwrap_or_else(|| "clipboard busy".to_string())
        ))
    }
}

impl Drop for ClipboardOpenGuard {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

/// Returns whether a clipboard format ID carries a standard `HGLOBAL` memory block rather than a
/// GDI/owner-display handle.
pub fn is_hglobal_clipboard_format(format: u32) -> bool {
    !matches!(
        format,
        CF_BITMAP_ID
            | CF_METAFILEPICT_ID
            | CF_PALETTE_ID
            | CF_ENHMETAFILE_ID
            | CF_OWNERDISPLAY_ID
            | CF_DSPBITMAP_ID
            | CF_DSPMETAFILEPICT_ID
            | CF_DSPENHMETAFILE_ID
    )
}

/// Human-readable label for a Windows clipboard format identifier.
pub fn standard_format_label(format: u32) -> Option<&'static str> {
    match format {
        CF_TEXT_ID => Some("CF_TEXT"),
        CF_BITMAP_ID => Some("CF_BITMAP"),
        CF_METAFILEPICT_ID => Some("CF_METAFILEPICT"),
        CF_SYLK_ID => Some("CF_SYLK"),
        CF_DIF_ID => Some("CF_DIF"),
        CF_TIFF_ID => Some("CF_TIFF"),
        CF_OEMTEXT_ID => Some("CF_OEMTEXT"),
        CF_DIB_ID => Some("CF_DIB"),
        CF_PALETTE_ID => Some("CF_PALETTE"),
        CF_RIFF_ID => Some("CF_RIFF"),
        CF_WAVE_ID => Some("CF_WAVE"),
        13 => Some("CF_UNICODETEXT"),
        CF_ENHMETAFILE_ID => Some("CF_ENHMETAFILE"),
        CF_HDROP_ID => Some("CF_HDROP"),
        CF_LOCALE_ID => Some("CF_LOCALE"),
        CF_DIBV5_ID => Some("CF_DIBV5"),
        CF_OWNERDISPLAY_ID => Some("CF_OWNERDISPLAY"),
        CF_DSPBITMAP_ID => Some("CF_DSPBITMAP"),
        CF_DSPMETAFILEPICT_ID => Some("CF_DSPMETAFILEPICT"),
        CF_DSPENHMETAFILE_ID => Some("CF_DSPENHMETAFILE"),
        _ => None,
    }
}

/// Encodes `text` as little-endian UTF-16 bytes with a trailing NUL terminator for `CF_UNICODETEXT`.
pub fn encode_utf16_nul_bytes(text: &str) -> Vec<u8> {
    let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let mut bytes = Vec::with_capacity(utf16.len() * size_of::<u16>());
    for unit in utf16 {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// Returns whether restoring `ClipboardSnapshot` is safe given the current sequence number.
pub fn should_restore_clipboard(current_seq: u32, transient_seq: u32) -> bool {
    current_seq == transient_seq
}

fn is_transient_exclusion_format_name(name: &str) -> bool {
    name == HISTORY_OPT_OUT_FORMAT || name == CLOUD_OPT_OUT_FORMAT || name == MONITOR_OPT_OUT_FORMAT
}

fn store_snapshot_format(
    format: u32,
    name: &str,
    bytes: Vec<u8>,
    items: &mut Vec<(u32, Vec<u8>)>,
    exclusion_markers: &mut Vec<(u32, Vec<u8>)>,
) {
    if is_transient_exclusion_format_name(name) {
        exclusion_markers.push((format, bytes));
    } else {
        items.push((format, bytes));
    }
}

fn format_name(format: u32) -> String {
    if let Some(standard) = standard_format_label(format) {
        return standard.to_string();
    }
    let mut buf = [0u16; 128];
    let len = unsafe { GetClipboardFormatNameW(format, &mut buf) };
    if len > 0 {
        let len = (len as usize).min(buf.len());
        return String::from_utf16_lossy(&buf[..len]);
    }
    format!("format({format})")
}

fn read_clipboard_bytes(format: u32) -> Option<Vec<u8>> {
    let handle = unsafe { GetClipboardData(format) }.ok()?;
    if handle.0.is_null() {
        return None;
    }
    let hglobal = HGLOBAL(handle.0);
    let byte_len = unsafe { GlobalSize(hglobal) };
    if byte_len == 0 || byte_len > MAX_CLIPBOARD_FORMAT_BYTES {
        return None;
    }
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        return None;
    }
    let mut bytes = vec![0u8; byte_len];
    unsafe {
        copy_nonoverlapping(ptr as *const u8, bytes.as_mut_ptr(), byte_len);
        let _ = GlobalUnlock(hglobal);
    }
    Some(bytes)
}

fn write_bytes_to_clipboard(format: u32, bytes: &[u8]) -> Result<(), String> {
    let hglobal = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) }
        .map_err(|error| format!("Could not allocate clipboard buffer: {error}"))?;
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        let _ = unsafe { GlobalFree(Some(hglobal)) };
        return Err("Could not lock clipboard buffer.".to_string());
    }
    unsafe {
        if !bytes.is_empty() {
            copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
        }
        let _ = GlobalUnlock(hglobal);
    }
    if let Err(error) = unsafe { SetClipboardData(format, Some(HANDLE(hglobal.0))) } {
        let _ = unsafe { GlobalFree(Some(hglobal)) };
        return Err(format!("Could not set clipboard format {format}: {error}"));
    }
    Ok(())
}

fn register_format(name: &str) -> Option<u32> {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let id = unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) };
    (id != 0).then_some(id)
}

/// Captures the current Windows clipboard, writes `text` with history/cloud exclusion markers,
/// and returns a snapshot for `restore`.
pub fn write_transient(text: &str) -> Result<ClipboardSnapshot, String> {
    let mut items = Vec::new();
    let mut exclusion_markers = Vec::new();
    let mut unsupported_formats = Vec::new();
    let mut marker_capture_failed = false;

    {
        let _guard = ClipboardOpenGuard::acquire()?;

        let mut format = unsafe { EnumClipboardFormats(0) };
        while format != 0 {
            let name = format_name(format);
            if is_transient_exclusion_format_name(&name) {
                match read_clipboard_bytes(format) {
                    Some(bytes) => store_snapshot_format(
                        format,
                        &name,
                        bytes,
                        &mut items,
                        &mut exclusion_markers,
                    ),
                    None => {
                        marker_capture_failed = true;
                        unsupported_formats.push(name);
                    }
                }
            } else {
                if is_hglobal_clipboard_format(format) {
                    match read_clipboard_bytes(format) {
                        Some(bytes) => store_snapshot_format(
                            format,
                            &name,
                            bytes,
                            &mut items,
                            &mut exclusion_markers,
                        ),
                        None => unsupported_formats.push(name),
                    }
                } else {
                    unsupported_formats.push(name);
                }
            }
            format = unsafe { EnumClipboardFormats(format) };
        }

        // Never drop a source app's privacy markers. If one is present but cannot be
        // captured, leave the original clipboard untouched and abort the rewrite.
        if marker_capture_failed {
            return Err(
                "Could not preserve clipboard privacy markers; rewrite aborted safely.".to_string(),
            );
        }

        unsafe { EmptyClipboard() }
            .map_err(|error| format!("Could not empty the clipboard: {error}"))?;

        let utf16_bytes = encode_utf16_nul_bytes(text);
        write_bytes_to_clipboard(u32::from(CF_UNICODETEXT.0), &utf16_bytes)?;

        for (marker_name, value) in [
            (HISTORY_OPT_OUT_FORMAT, 0u32),
            (CLOUD_OPT_OUT_FORMAT, 0u32),
            (MONITOR_OPT_OUT_FORMAT, 1u32),
        ] {
            if let Some(format_id) = register_format(marker_name) {
                let _ = write_bytes_to_clipboard(format_id, &value.to_le_bytes());
            }
        }
    }

    let transient_sequence_number = unsafe { GetClipboardSequenceNumber() };

    Ok(ClipboardSnapshot {
        items,
        exclusion_markers,
        unsupported_formats,
        transient_sequence_number,
    })
}

/// Restores a previously captured `ClipboardSnapshot`, unless another app modified the clipboard
/// in the meantime.
pub fn restore(snapshot: ClipboardSnapshot) {
    let current_seq = unsafe { GetClipboardSequenceNumber() };
    if !should_restore_clipboard(current_seq, snapshot.transient_sequence_number) {
        return;
    }

    let Ok(_guard) = ClipboardOpenGuard::acquire() else {
        eprintln!("Could not open clipboard to restore previous contents.");
        return;
    };

    if unsafe { EmptyClipboard() }.is_err() {
        eprintln!("Could not empty clipboard while restoring previous contents.");
        return;
    }

    for (format, bytes) in snapshot.items {
        if let Err(error) = write_bytes_to_clipboard(format, &bytes) {
            eprintln!("Clipboard restore warning for format {format}: {error}");
        }
    }
    // Restore source privacy markers last, after the ordinary clipboard data formats.
    for (format, bytes) in snapshot.exclusion_markers {
        if let Err(error) = write_bytes_to_clipboard(format, &bytes) {
            eprintln!("Clipboard privacy marker restore warning for format {format}: {error}");
        }
    }
}

fn window_pid(hwnd: HWND) -> u32 {
    if hwnd.0.is_null() {
        return 0;
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    pid
}

fn windows_share_root_owner(
    fg_hwnd: isize,
    target_hwnd: isize,
    fg_root_owner: isize,
    target_root_owner: isize,
) -> bool {
    if fg_hwnd == 0 || target_hwnd == 0 {
        return false;
    }
    if fg_hwnd == target_hwnd {
        return true;
    }
    fg_root_owner != 0 && fg_root_owner == target_root_owner
}

fn foreground_matches_target(fg: HWND, target: HWND, _target_pid: u32) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GA_ROOTOWNER, GetAncestor};

    if fg.0.is_null() || target.0.is_null() {
        return false;
    }
    if fg == target {
        return true;
    }
    let fg_root = unsafe { GetAncestor(fg, GA_ROOTOWNER) }.0 as isize;
    let target_root = unsafe { GetAncestor(target, GA_ROOTOWNER) }.0 as isize;
    windows_share_root_owner(fg.0 as isize, target.0 as isize, fg_root, target_root)
}

/// Ensures `window` owns foreground input focus before posting synthetic `Ctrl+A` / `Ctrl+V`.
pub fn activate_window(window: isize) -> bool {
    if window == 0 {
        return false;
    }

    let target_hwnd = HWND(window as *mut c_void);
    let mut target_pid = 0u32;
    let target_thread = unsafe { GetWindowThreadProcessId(target_hwnd, Some(&mut target_pid)) };
    let fg_before = unsafe { GetForegroundWindow() };

    if foreground_matches_target(fg_before, target_hwnd, target_pid) {
        if elocutio_desktop::elo_overlay::windows_debug_enabled() {
            eprintln!(
                "[elo-win-debug] activate_window: already active hwnd={} fg={} pid={}",
                window, fg_before.0 as isize, target_pid
            );
        }
        return true;
    }

    let fg_thread = if fg_before.0.is_null() {
        0
    } else {
        unsafe { GetWindowThreadProcessId(fg_before, None) }
    };
    let current_thread = unsafe { GetCurrentThreadId() };
    let attached_fg = fg_thread != 0
        && fg_thread != current_thread
        && unsafe { AttachThreadInput(current_thread, fg_thread, true) }.as_bool();
    let attached_target = target_thread != 0
        && target_thread != current_thread
        && target_thread != fg_thread
        && unsafe { AttachThreadInput(current_thread, target_thread, true) }.as_bool();

    let _ = unsafe { BringWindowToTop(target_hwnd) };
    let fg_set_ok = unsafe { SetForegroundWindow(target_hwnd) }.as_bool();

    if attached_target {
        let _ = unsafe { AttachThreadInput(current_thread, target_thread, false) };
    }
    if attached_fg {
        let _ = unsafe { AttachThreadInput(current_thread, fg_thread, false) };
    }

    for attempt in 0..8 {
        let fg_now = unsafe { GetForegroundWindow() };
        if foreground_matches_target(fg_now, target_hwnd, target_pid) {
            // Brief settle pause so Word / Chromium processes focus restoration before Ctrl+V.
            std::thread::sleep(Duration::from_millis(25));
            if elocutio_desktop::elo_overlay::windows_debug_enabled() {
                eprintln!(
                    "[elo-win-debug] activate_window: focused target hwnd={} fg_before={} fg_now={} fg_pid={} target_pid={} set_fg={}",
                    window,
                    fg_before.0 as isize,
                    fg_now.0 as isize,
                    window_pid(fg_now),
                    target_pid,
                    fg_set_ok
                );
            }
            return true;
        }
        if attempt < 7 {
            std::thread::sleep(Duration::from_millis(18));
        }
    }

    let fg_final = unsafe { GetForegroundWindow() };
    if elocutio_desktop::elo_overlay::windows_debug_enabled() {
        eprintln!(
            "[elo-win-debug] activate_window FAILED: target_hwnd={} target_pid={} fg_before={} fg_final={} fg_final_pid={} set_fg={}",
            window,
            target_pid,
            fg_before.0 as isize,
            fg_final.0 as isize,
            window_pid(fg_final),
            fg_set_ok
        );
    }
    false
}

const MODIFIER_RELEASE_POLLS: usize = 84;
const MODIFIER_RELEASE_POLL_INTERVAL: Duration = Duration::from_millis(12);

/// Synthesizes `Ctrl+V` in the active foreground window.
pub fn send_ctrl_v() -> Result<(), String> {
    wait_for_pointer_and_modifier_release()?;
    send_ctrl_chord(VK_V, "Ctrl+V")
}

/// Synthesizes `Ctrl+A` in the active foreground window.
pub fn send_ctrl_a() -> Result<(), String> {
    wait_for_pointer_and_modifier_release()?;
    send_ctrl_chord(VK_A, "Ctrl+A")
}

fn poll_modifier_release<F, G>(
    max_polls: usize,
    poll_interval: Duration,
    mut any_input_down: F,
    mut non_ctrl_modifier_down: G,
) -> Result<(), String>
where
    F: FnMut() -> bool,
    G: FnMut() -> bool,
{
    for _ in 0..max_polls {
        if !any_input_down() {
            return Ok(());
        }
        std::thread::sleep(poll_interval);
    }
    if non_ctrl_modifier_down() {
        return Err(
            "Modifier keys (Alt/Shift/Win) remained held after ~1s; release them before applying the rewrite."
                .to_string(),
        );
    }
    Ok(())
}

fn wait_for_pointer_and_modifier_release() -> Result<(), String> {
    let all_keys = [
        VK_LBUTTON, VK_RBUTTON, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN, VK_CONTROL,
    ];
    let non_ctrl_modifiers = [VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN];
    poll_modifier_release(
        MODIFIER_RELEASE_POLLS,
        MODIFIER_RELEASE_POLL_INTERVAL,
        || {
            all_keys
                .iter()
                .any(|&vk| unsafe { GetAsyncKeyState(i32::from(vk.0)) } < 0)
        },
        || {
            non_ctrl_modifiers
                .iter()
                .any(|&vk| unsafe { GetAsyncKeyState(i32::from(vk.0)) } < 0)
        },
    )
}
fn keyboard_input(vk: VIRTUAL_KEY, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn send_ctrl_chord(key: VIRTUAL_KEY, label: &str) -> Result<(), String> {
    let inputs = [
        keyboard_input(VK_CONTROL, KEYBD_EVENT_FLAGS(0)),
        keyboard_input(key, KEYBD_EVENT_FLAGS(0)),
        keyboard_input(key, KEYEVENTF_KEYUP),
        keyboard_input(VK_CONTROL, KEYEVENTF_KEYUP),
    ];

    let cb_size = i32::try_from(size_of::<INPUT>())
        .map_err(|_| "INPUT structure size overflow.".to_string())?;
    let sent = unsafe { SendInput(&inputs, cb_size) };
    if sent as usize != inputs.len() {
        return Err(format!(
            "Failed to synthesize {label} ({sent} of {} events sent).",
            inputs.len()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        CF_BITMAP_ID, CF_DIB_ID, CF_ENHMETAFILE_ID, CF_HDROP_ID, CF_METAFILEPICT_ID, CF_PALETTE_ID,
        CF_TEXT_ID, HISTORY_OPT_OUT_FORMAT, encode_utf16_nul_bytes, is_hglobal_clipboard_format,
        is_transient_exclusion_format_name, poll_modifier_release, should_restore_clipboard,
        standard_format_label, store_snapshot_format, windows_share_root_owner,
    };
    use std::time::Duration;

    #[test]
    fn encodes_utf16_clipboard_text_with_nul_terminator() {
        let encoded = encode_utf16_nul_bytes("Hi😀");
        let units: Vec<u16> = encoded
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[lo, hi]| u16::from_le_bytes([lo, hi]))
            .collect();
        assert_eq!(units, vec![b'H' as u16, b'i' as u16, 0xD83D, 0xDE00, 0]);
        assert_eq!(String::from_utf16_lossy(&units[..units.len() - 1]), "Hi😀");
    }

    #[test]
    fn distinguishes_hglobal_formats_from_gdi_handles() {
        assert!(is_hglobal_clipboard_format(13)); // CF_UNICODETEXT
        assert!(is_hglobal_clipboard_format(CF_TEXT_ID));
        assert!(is_hglobal_clipboard_format(CF_DIB_ID));
        assert!(is_hglobal_clipboard_format(CF_HDROP_ID));
        assert!(is_hglobal_clipboard_format(0xC012)); // registered format

        assert!(!is_hglobal_clipboard_format(CF_BITMAP_ID));
        assert!(!is_hglobal_clipboard_format(CF_PALETTE_ID));
        assert!(!is_hglobal_clipboard_format(CF_METAFILEPICT_ID));
        assert!(!is_hglobal_clipboard_format(CF_ENHMETAFILE_ID));

        assert_eq!(standard_format_label(13), Some("CF_UNICODETEXT"));
    }

    #[test]
    fn restores_only_when_sequence_number_matches() {
        assert!(should_restore_clipboard(42, 42));
        assert!(!should_restore_clipboard(43, 42));
    }

    #[test]
    fn skips_transient_marker_formats_during_snapshot() {
        assert!(is_transient_exclusion_format_name(
            "CanIncludeInClipboardHistory"
        ));
        assert!(is_transient_exclusion_format_name(
            "CanUploadToCloudClipboard"
        ));
        assert!(is_transient_exclusion_format_name(
            "ExcludeClipboardContentFromMonitorProcessing"
        ));
        assert!(!is_transient_exclusion_format_name("HTML Format"));
    }

    #[test]
    fn snapshots_privacy_markers_separately_from_clipboard_data() {
        let mut items = Vec::new();
        let mut markers = Vec::new();
        store_snapshot_format(13, "CF_UNICODETEXT", vec![1, 2], &mut items, &mut markers);
        store_snapshot_format(
            0xC001,
            HISTORY_OPT_OUT_FORMAT,
            0u32.to_le_bytes().to_vec(),
            &mut items,
            &mut markers,
        );
        assert_eq!(items, vec![(13, vec![1, 2])]);
        assert_eq!(markers, vec![(0xC001, 0u32.to_le_bytes().to_vec())]);
    }

    #[test]
    fn modifier_release_poll_succeeds_once_keys_release_and_errors_if_held() {
        let mut checks = 0usize;
        let ok = poll_modifier_release(
            5,
            Duration::from_millis(0),
            || {
                checks += 1;
                checks < 3
            },
            || false,
        );
        assert!(ok.is_ok());
        assert_eq!(checks, 3);

        let err = poll_modifier_release(4, Duration::from_millis(0), || true, || true);
        assert!(err.is_err());
    }

    #[test]
    fn foreground_match_requires_same_hwnd_or_root_owner() {
        assert!(windows_share_root_owner(100, 100, 100, 100));
        assert!(windows_share_root_owner(200, 100, 100, 100));
        assert!(!windows_share_root_owner(200, 100, 200, 100));
        assert!(!windows_share_root_owner(0, 100, 0, 100));
    }
}
