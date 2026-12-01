use std::ffi::{OsString, c_void};
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::{collections::BTreeMap, mem::size_of};

use cached::cached;
use egui::Pos2;
use elocutio_desktop::{
    os_broker::{
        AccessibilityPermissionStatus, AppSearchResult, FieldSelection, FocusedText, OsBroker,
        SpanEdit, apply_char_span_to_text, char_span_to_utf16, texts_match_normalized,
        verify_paste_result,
    },
    rect::{ActionableLint, Rect},
};
use harper_core::linting::{Lint, Suggestion};
use windows::Win32::Foundation::{CloseHandle, HWND, POINT};
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    GUI_INMOVESIZE, GUITHREADINFO, GetCursorPos, GetForegroundWindow, GetGUIThreadInfo,
    GetWindowThreadProcessId,
};
use windows::core::{PWSTR, Result as WindowsResult};
use wintheon::file::{IconSize, Priority};
use wintheon::gather::Gatherer;

mod automation_service;
mod clipboard;

use automation_service::{
    AutomationService, FieldSnapshotOutcome, SpanSelectOutcome, SpanSelectRequest,
    ValueWriteOutcome,
};

const MAX_AUTO_LINT_BYTES: usize = 16_000;
const PASTE_READBACK_POLLS: usize = 6;
const PASTE_READBACK_INTERVAL: Duration = Duration::from_millis(30);

/// The cursor position in logical pixels, or `None` when Windows will not report it (for
/// example on the secure desktop).
pub fn cursor_position_now() -> Option<Pos2> {
    let mut point = POINT::default();

    unsafe { GetCursorPos(&mut point) }.ok()?;

    let monitor_scale = get_focused_monitor_scale();

    Some(Pos2::new(
        point.x as f32 / monitor_scale as f32,
        point.y as f32 / monitor_scale as f32,
    ))
}

pub struct WindowsBroker {
    service: Arc<Mutex<AutomationService>>,
    is_integration_enabled: Box<dyn FnMut(&str) -> bool + Send + Sync>,
    detected_tone: Option<String>,
    has_active_field: bool,
    active_field_rect: Option<Rect>,
    active_field_text: Option<String>,
    active_selection: Option<FieldSelection>,
    last_focused_pid: Option<i32>,
    last_focused_bundle_id: Option<String>,
}

impl WindowsBroker {
    /// Creates a broker with an app policy that may register newly encountered executable paths.
    /// The policy is called before reading the app's text and may change as settings are refreshed.
    pub fn new(is_integration_enabled: impl FnMut(&str) -> bool + Send + Sync + 'static) -> Self {
        Self {
            service: Arc::new(Mutex::new(AutomationService::create_and_start())),
            is_integration_enabled: Box::new(is_integration_enabled),
            detected_tone: None,
            has_active_field: false,
            active_field_rect: None,
            active_field_text: None,
            active_selection: None,
            last_focused_pid: None,
            last_focused_bundle_id: None,
        }
    }

    /// Builds the installed-app catalog cache without needing a broker instance (or its lock).
    pub fn warm_app_catalog() -> Result<(), String> {
        let _ = installed_applications_list();
        Ok(())
    }

    fn clear_active_field_state(&mut self) {
        self.has_active_field = false;
        self.active_field_rect = None;
        self.active_field_text = None;
        self.active_selection = None;
        self.detected_tone = None;
    }

    fn lock_service(&self) -> std::sync::MutexGuard<'_, AutomationService> {
        self.service
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn should_lint_focused_window(&mut self) -> Option<bool> {
        let focused_window = self.lock_service().resolve_focused_window()?;
        let path = get_window_path(focused_window).ok()?;
        let bundle_id = path.to_string_lossy().into_owned();
        if Self::is_elocutio(&bundle_id) {
            return Some(false);
        }

        self.last_focused_bundle_id = Some(bundle_id.clone());

        if !(self.is_integration_enabled)(&bundle_id) {
            return Some(false);
        }

        match window_is_moving(HWND(focused_window as *mut c_void)) {
            Ok(is_moving) => Some(!is_moving),
            Err(error) => {
                eprintln!(
                    "Unable to determine whether the focused Windows window is moving: {error}"
                );
                None
            }
        }
    }
}

impl OsBroker for WindowsBroker {
    fn is_elocutio(app_id: &str) -> bool {
        let Ok(executable) = std::env::current_exe()
            .and_then(std::fs::canonicalize)
            .inspect_err(|error| eprintln!("failed to identify Elocutio executable: {error}"))
        else {
            return false;
        };
        std::fs::canonicalize(app_id).is_ok_and(|path| {
            path.to_string_lossy()
                .eq_ignore_ascii_case(&executable.to_string_lossy())
        })
    }

    fn get_boxes(
        &mut self,
        lint_text: &mut dyn FnMut(&str) -> BTreeMap<String, Vec<Lint>>,
    ) -> Option<Vec<ActionableLint>> {
        match self.should_lint_focused_window() {
            Some(true) => {}
            Some(false) => {
                self.clear_active_field_state();
                return Some(Vec::new());
            }
            None => return None,
        }

        let field_outcome = self.lock_service().get_field_snapshot();
        let snapshot = match field_outcome {
            FieldSnapshotOutcome::Found(snapshot) => snapshot,
            FieldSnapshotOutcome::Sensitive | FieldSnapshotOutcome::None => {
                self.clear_active_field_state();
                return Some(Vec::new());
            }
        };

        if snapshot.is_readonly {
            self.clear_active_field_state();
            return Some(Vec::new());
        }

        self.last_focused_pid = (snapshot.pid > 0).then_some(snapshot.pid);
        self.has_active_field = true;
        self.active_field_rect = snapshot.field_rect;
        self.active_field_text = (!snapshot.text.is_empty()).then_some(snapshot.text.clone());
        self.active_selection = snapshot.selection.as_ref().and_then(|sel| {
            let rect = sel.rect.or(snapshot.field_rect)?;
            Some(FieldSelection {
                char_start: sel.char_start,
                char_end: sel.char_end,
                text: sel.text.clone(),
                rect,
            })
        });
        self.detected_tone = (!snapshot.text.trim().is_empty()).then(|| {
            elocutio_analysis::detect_tone(&snapshot.text)
                .tone
                .label()
                .to_string()
        });

        let text = snapshot.text;
        if text.is_empty() || text.len() > MAX_AUTO_LINT_BYTES {
            return Some(Vec::new());
        }

        let lints = lint_text(&text);
        let rects = self
            .lock_service()
            .get_bounding_boxes(&text, lints.values().flatten().map(|lint| lint.span))?;

        Some(
            lints
                .into_iter()
                .flat_map(|(lint_id, lints)| {
                    lints.into_iter().map(move |lint| (lint_id.clone(), lint))
                })
                .zip(rects)
                .flat_map(|((lint_id, lint), rects)| {
                    let text = text.clone();
                    let service = self.service.clone();
                    rects.into_iter().map(move |rect| {
                        let service = service.clone();
                        let suggestion_text = text.clone();
                        let suggestion_lint = lint.clone();
                        let rule_name = lint_id.clone();
                        ActionableLint::new(
                            rect,
                            lint_id.clone(),
                            lint.clone(),
                            text.clone(),
                            move |suggestion| {
                                let source_chars: Vec<char> = suggestion_text.chars().collect();
                                let span_start = suggestion_lint.span.start.min(source_chars.len());
                                let span_end = suggestion_lint
                                    .span
                                    .end
                                    .min(source_chars.len())
                                    .max(span_start);
                                let original: String =
                                    source_chars[span_start..span_end].iter().collect();
                                let (replacement, voice_replacement) =
                                    suggestion_replacement(&original, &suggestion);
                                let edit = SpanEdit {
                                    start: span_start,
                                    end: span_end,
                                    text: replacement,
                                    voice_replacement,
                                    category: format!("{:?}", suggestion_lint.lint_kind),
                                    rule_name: &rule_name,
                                };
                                if let Err(error) =
                                    apply_span_on_service(&service, &suggestion_text, edit)
                                {
                                    eprintln!("Unable to apply Windows suggestion: {error}");
                                }
                            },
                        )
                    })
                })
                .collect(),
        )
    }

    fn selected_text(&mut self) -> Result<Option<String>, String> {
        match self.lock_service().get_field_snapshot() {
            FieldSnapshotOutcome::Found(snapshot) => Ok(snapshot
                .selection
                .map(|sel| sel.text)
                .filter(|s| !s.is_empty())),
            FieldSnapshotOutcome::Sensitive => {
                Err("Refusing to read a password or protected text field.".to_string())
            }
            FieldSnapshotOutcome::None => Ok(None),
        }
    }

    fn replace_selection_via_paste(&mut self, replacement: &str) -> Result<bool, String> {
        let snapshot = match self.lock_service().get_field_snapshot() {
            FieldSnapshotOutcome::Found(snapshot) => snapshot,
            FieldSnapshotOutcome::Sensitive => {
                return Err("Refusing to modify a password or protected text field.".to_string());
            }
            FieldSnapshotOutcome::None => {
                return Err("Select some text in the target app first.".to_string());
            }
        };

        if snapshot.is_readonly {
            return Err("The focused text field is read-only.".to_string());
        }

        let Some(selection) = snapshot.selection else {
            return Err("Select some text in the target app first.".to_string());
        };
        if selection.text.is_empty() {
            return Err("Select some text in the target app first.".to_string());
        }

        if !clipboard::activate_window(snapshot.window) {
            return Err(
                "Could not bring the target app to the front, so nothing was pasted.".to_string(),
            );
        }

        let selected_range = (selection.utf16_start >= 0 && selection.utf16_len >= 0)
            .then_some((selection.utf16_start, selection.utf16_len));

        let clip_snapshot = clipboard::write_transient(replacement)?;
        let paste_res = clipboard::send_ctrl_v();

        let mut verified = false;
        if paste_res.is_ok() {
            for _ in 0..PASTE_READBACK_POLLS {
                std::thread::sleep(PASTE_READBACK_INTERVAL);
                if let Ok(Some((_, _, after))) = self.lock_service().get_text_checked()
                    && verify_paste_result(
                        &snapshot.text,
                        &selection.text,
                        selected_range,
                        replacement,
                        &after,
                    )
                {
                    verified = true;
                    break;
                }
            }
        }

        if !clip_snapshot.is_lossless() {
            eprintln!(
                "Clipboard restore was incomplete; these types could not be preserved: {}",
                clip_snapshot.unsupported_types().join(", ")
            );
        }
        clipboard::restore(clip_snapshot);

        paste_res?;
        Ok(verified)
    }

    fn focused_text(&mut self) -> Result<Option<FocusedText>, String> {
        let Some((window, pid, text)) = self.lock_service().get_text_checked()? else {
            return Ok(None);
        };
        let path = get_window_path(window)
            .map_err(|error| format!("Could not identify the focused app path: {error}"))?;
        let bundle_id = path.to_string_lossy().into_owned();
        if Self::is_elocutio(&bundle_id) {
            return Ok(None);
        }
        if text.is_empty() {
            return Ok(None);
        }

        Ok(Some(FocusedText {
            pid,
            bundle_id,
            text,
        }))
    }

    fn detected_tone(&self) -> Option<String> {
        self.detected_tone.clone()
    }

    fn has_active_field(&self) -> bool {
        self.has_active_field
    }

    fn active_field_rect(&self) -> Option<Rect> {
        self.active_field_rect
    }

    fn focused_bundle_id(&mut self) -> Result<Option<String>, String> {
        let window = {
            let mut service = self.lock_service();
            service
                .resolve_focused_window()
                .or_else(|| service.last_focused_window())
        };
        if let Some(window) = window
            && let Ok(path) = get_window_path(window)
        {
            let bundle_id = path.to_string_lossy().into_owned();
            if !Self::is_elocutio(&bundle_id) {
                self.last_focused_bundle_id = Some(bundle_id.clone());
            }
            return Ok(Some(bundle_id));
        }
        Ok(self.last_focused_bundle_id.clone())
    }

    fn replace_focused_text(&mut self, text: &str) -> Result<bool, String> {
        replace_entire_field_on_service(&self.service, text, false)
    }

    fn replace_target_text(&mut self, new_text: &str) -> Result<bool, String> {
        replace_entire_field_on_service(&self.service, new_text, true)
    }

    fn focused_app_display_name(&self) -> Option<String> {
        let bundle_id = self.last_focused_bundle_id.as_deref()?;
        if let Some(entry) = look_up_application(bundle_id) {
            return Some(entry.display_name);
        }
        display_name_from_exe_path(Path::new(bundle_id))
    }

    fn active_field_text(&self) -> Option<String> {
        self.active_field_text.clone()
    }

    fn active_selection(&self) -> Option<FieldSelection> {
        self.active_selection.clone()
    }

    fn focused_pid(&self) -> Option<i32> {
        self.last_focused_pid
    }

    fn records_accepted_edit_on_apply(&self) -> bool {
        true
    }

    fn replace_target_span(&mut self, source_text: &str, edit: SpanEdit<'_>) -> Result<(), String> {
        apply_span_on_service(&self.service, source_text, edit)
    }

    fn cursor_position(&self) -> Option<Pos2> {
        cursor_position_now()
    }

    fn accessibility_permission_status(&self) -> AccessibilityPermissionStatus {
        AccessibilityPermissionStatus::Granted
    }

    fn request_accessibility_permission(&self) -> AccessibilityPermissionStatus {
        AccessibilityPermissionStatus::Granted
    }

    fn integration_display_name(&self, bundle_id: &str) -> String {
        if let Some(entry) = look_up_application(bundle_id) {
            return entry.display_name;
        }
        display_name_from_exe_path(Path::new(bundle_id)).unwrap_or_else(|| bundle_id.to_string())
    }

    fn application_icon_png(&self, bundle_id: &str) -> Result<Vec<u8>, String> {
        let entry = look_up_application(bundle_id)
            .ok_or_else(|| "Unable to locate application.".to_string())?;

        entry
            .icon_png
            .ok_or_else(|| "Found application but it was missing an icon.".to_string())
    }

    fn launch_app_bundle(&self, bundle_id: &str) -> Result<(), String> {
        Command::new(bundle_id)
            .spawn()
            .map_err(|err| err.to_string())?;
        Ok(())
    }

    /// Search for an application in the OS' global list of installed apps.
    fn search_apps(&self, query: &str) -> Result<Vec<AppSearchResult>, String> {
        let list = installed_applications_list();
        let query = query.trim();

        if query.is_empty() {
            return Ok(list.iter().map(|entry| entry.to_search_result()).collect());
        }

        if let Some(result) = list
            .iter()
            .find(|result| result.path.to_string_lossy() == query)
            .cloned()
        {
            return Ok(vec![result.to_search_result()]);
        }

        let lower_query = query.to_lowercase();
        Ok(list
            .iter()
            .filter(|result| {
                result.display_name.to_lowercase().contains(&lower_query)
                    || result
                        .path
                        .to_string_lossy()
                        .to_lowercase()
                        .contains(&lower_query)
            })
            .map(|entry| entry.to_search_result())
            .collect())
    }
}

fn lock_automation(
    service: &Arc<Mutex<AutomationService>>,
) -> std::sync::MutexGuard<'_, AutomationService> {
    service
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn paste_full_field_fallback(
    service: &Arc<Mutex<AutomationService>>,
    window: isize,
    new_text: &str,
) -> Result<bool, String> {
    if !clipboard::activate_window(window) {
        return Err(
            "Could not bring the target app to the front, so nothing was pasted.".to_string(),
        );
    }

    let snapshot = clipboard::write_transient(new_text)?;
    let input_result = (|| -> Result<(), String> {
        clipboard::send_ctrl_a()?;
        std::thread::sleep(Duration::from_millis(40));
        clipboard::send_ctrl_v()
    })();

    let mut verified = false;
    if input_result.is_ok() {
        for _ in 0..PASTE_READBACK_POLLS {
            std::thread::sleep(PASTE_READBACK_INTERVAL);
            if let Ok(Some((_, _, after))) = lock_automation(service).get_text_checked()
                && texts_match_normalized(new_text, &after)
            {
                verified = true;
                break;
            }
        }
    }

    if !snapshot.is_lossless() {
        eprintln!(
            "Clipboard restore was incomplete; these types could not be preserved: {}",
            snapshot.unsupported_types().join(", ")
        );
    }
    clipboard::restore(snapshot);

    input_result?;
    Ok(verified)
}

fn replace_entire_field_on_service(
    service: &Arc<Mutex<AutomationService>>,
    new_text: &str,
    record_undo: bool,
) -> Result<bool, String> {
    let snapshot = match lock_automation(service).get_field_snapshot() {
        FieldSnapshotOutcome::Found(snapshot) => snapshot,
        FieldSnapshotOutcome::Sensitive => {
            return Err("Refusing to modify a password or protected text field.".to_string());
        }
        FieldSnapshotOutcome::None => {
            return Err("No active editable text field found.".to_string());
        }
    };

    if snapshot.is_readonly {
        return Err("The focused text field is read-only.".to_string());
    }

    let outcome = lock_automation(service).set_value_with_readback(snapshot.window, None, new_text);
    let applied = match outcome {
        ValueWriteOutcome::Sensitive => {
            return Err("Refusing to modify a password or protected text field.".to_string());
        }
        ValueWriteOutcome::Applied => true,
        ValueWriteOutcome::FallbackNeeded | ValueWriteOutcome::StaleText => {
            paste_full_field_fallback(service, snapshot.window, new_text)?
        }
    };

    if applied && record_undo && snapshot.pid > 0 && !snapshot.text.is_empty() {
        let _ = elocutio_desktop::undo::record(snapshot.pid, &snapshot.text, new_text);
    }

    Ok(applied)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpanWriteStrategy {
    FullFieldValuePattern,
    SpanSelectAndPaste,
}

fn choose_span_write_strategy(
    supports_text_pattern: bool,
    is_document_control: bool,
    is_word_document: bool,
) -> SpanWriteStrategy {
    if supports_text_pattern || is_document_control || is_word_document {
        SpanWriteStrategy::SpanSelectAndPaste
    } else {
        SpanWriteStrategy::FullFieldValuePattern
    }
}

fn apply_span_on_service(
    service: &Arc<Mutex<AutomationService>>,
    source_text: &str,
    edit: SpanEdit<'_>,
) -> Result<(), String> {
    let snapshot = match lock_automation(service).get_field_snapshot() {
        FieldSnapshotOutcome::Found(snapshot) => snapshot,
        FieldSnapshotOutcome::Sensitive => {
            return Err("Refusing to modify a password or protected text field.".to_string());
        }
        FieldSnapshotOutcome::None => {
            return Err("No active editable text field found.".to_string());
        }
    };

    if snapshot.is_readonly {
        return Err("The focused text field is read-only.".to_string());
    }

    let Some((updated, original, live_start, live_end)) = apply_char_span_to_text(
        source_text,
        &snapshot.text,
        edit.start,
        edit.end,
        &edit.text,
    ) else {
        elocutio_desktop::elo_overlay::request_refresh();
        return Err("The text changed before the edit could be applied.".to_string());
    };

    let live_chars: Vec<char> = snapshot.text.chars().collect();
    let (utf16_start, utf16_len) = char_span_to_utf16(&live_chars, live_start, live_end);

    let write_strategy = choose_span_write_strategy(
        snapshot.supports_text_pattern,
        snapshot.is_document_control,
        snapshot.is_word_document,
    );
    let mut applied = false;
    let mut abort_full_field_fallback = write_strategy == SpanWriteStrategy::SpanSelectAndPaste;
    if write_strategy == SpanWriteStrategy::FullFieldValuePattern {
        match lock_automation(service).set_value_with_readback(
            snapshot.window,
            Some(&snapshot.text),
            &updated,
        ) {
            ValueWriteOutcome::Sensitive => {
                return Err("Refusing to modify a password or protected text field.".to_string());
            }
            ValueWriteOutcome::StaleText => {
                elocutio_desktop::elo_overlay::request_refresh();
                return Err("The text changed before the edit could be applied.".to_string());
            }
            ValueWriteOutcome::Applied => applied = true,
            ValueWriteOutcome::FallbackNeeded => {}
        }
    }

    if !applied {
        match lock_automation(service).select_span(SpanSelectRequest {
            window: snapshot.window,
            expected_live: snapshot.text.clone(),
            char_start: live_start,
            char_len: live_end - live_start,
            utf16_start,
            utf16_len,
            expected_original: original.clone(),
        }) {
            SpanSelectOutcome::Sensitive => {
                return Err("Refusing to modify a password or protected text field.".to_string());
            }
            SpanSelectOutcome::Selected => {
                if !clipboard::activate_window(snapshot.window) {
                    return Err(
                        "Could not bring the target app to the front, so nothing was pasted."
                            .to_string(),
                    );
                }
                let clip_snapshot = clipboard::write_transient(&edit.text)?;
                let paste_res = clipboard::send_ctrl_v();
                if paste_res.is_ok() {
                    let range = isize::try_from(utf16_start)
                        .ok()
                        .zip(isize::try_from(utf16_len).ok());
                    for _ in 0..PASTE_READBACK_POLLS {
                        std::thread::sleep(PASTE_READBACK_INTERVAL);
                        if let Ok(Some((_, _, after))) = lock_automation(service).get_text_checked()
                            && verify_paste_result(
                                &snapshot.text,
                                &original,
                                range,
                                &edit.text,
                                &after,
                            )
                        {
                            applied = true;
                            break;
                        }
                    }
                }
                clipboard::restore(clip_snapshot);
                paste_res?;
                abort_full_field_fallback = true;
            }
            SpanSelectOutcome::Unsupported => {}
        }
    }

    if !applied {
        if abort_full_field_fallback {
            elocutio_desktop::elo_overlay::request_refresh();
            return Err(
                "Target text selection or paste verification did not confirm the edit; aborted safely."
                    .to_string(),
            );
        }
        // Re-check that the live field still matches our pre-computed base before full-field paste.
        if let Ok(Some((_, _, current_live))) = lock_automation(service).get_text_checked()
            && texts_match_normalized(&snapshot.text, &current_live)
        {
            applied = paste_full_field_fallback(service, snapshot.window, &updated)?;
        } else {
            elocutio_desktop::elo_overlay::request_refresh();
            return Err("The text changed before the edit could be applied.".to_string());
        }
    }

    if !applied {
        return Err("Unable to apply the edit via UIA write or paste fallback.".to_string());
    }

    if snapshot.pid > 0 {
        let _ = elocutio_desktop::undo::record(snapshot.pid, &snapshot.text, &updated);
    }
    if let Some(replacement) = edit.voice_replacement
        && let Err(error) =
            elocutio_desktop::voice::record_accepted(&original, &replacement, &edit.category)
    {
        eprintln!("Could not record accepted edit: {error}");
    }
    elocutio_desktop::events::record_suggestion_event(
        elocutio_desktop::events::EventKind::Accepted,
        edit.rule_name,
        original.chars().count(),
        edit.text.chars().count(),
    );

    Ok(())
}

fn suggestion_replacement(original: &str, suggestion: &Suggestion) -> (String, Option<String>) {
    match suggestion {
        Suggestion::ReplaceWith(chars) => {
            let text: String = chars.iter().collect();
            (text.clone(), Some(text))
        }
        Suggestion::Remove => (String::new(), Some(String::new())),
        Suggestion::InsertAfter(chars) => {
            let suffix: String = chars.iter().collect();
            (format!("{original}{suffix}"), None)
        }
    }
}

fn display_name_from_exe_path(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?.trim();
    (!stem.is_empty()).then(|| stem.to_string())
}

/// Reports whether `hwnd` is in its GUI thread's modal move-or-resize loop.
///
/// Win32 combines moving and resizing under `GUI_INMOVESIZE`. Checking `hwndMoveSize` ensures a
/// different window owned by the same GUI thread does not produce a false positive.
fn window_is_moving(hwnd: HWND) -> WindowsResult<bool> {
    unsafe {
        let thread_id = GetWindowThreadProcessId(hwnd, None);
        if thread_id == 0 {
            return Err(windows::core::Error::from_thread());
        }

        let mut thread_info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        GetGUIThreadInfo(thread_id, &mut thread_info)?;

        Ok(thread_info.flags.contains(GUI_INMOVESIZE) && thread_info.hwndMoveSize == hwnd)
    }
}

fn get_focused_monitor_scale() -> f64 {
    unsafe {
        let window = GetForegroundWindow();
        let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST);

        let mut x = 0;
        let mut y = 0;

        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y);

        if x > 0 { x as f64 / 96.0 } else { 1.0 }
    }
}

#[derive(Debug, Clone)]
struct ApplicationListEntry {
    path: PathBuf,
    /// The PNG bytes of an icon. 256 on a side, square.
    icon_png: Option<Vec<u8>>,
    display_name: String,
}

impl ApplicationListEntry {
    fn to_search_result(&self) -> AppSearchResult {
        AppSearchResult {
            name: self.display_name.clone(),
            bundle_id: self.path.to_string_lossy().into_owned(),
        }
    }
}

fn look_up_application(bundle_id: &str) -> Option<ApplicationListEntry> {
    // In Windows, the application path is the bundle ID.
    let list = installed_applications_list();
    list.iter()
        .find(|entry| entry.path.to_string_lossy().eq_ignore_ascii_case(bundle_id))
        .cloned()
}

#[cached]
fn installed_applications_list() -> Arc<Vec<ApplicationListEntry>> {
    let mut list = Vec::new();

    for app in gatherer().scan().flatten() {
        let icon = if let Ok(icon) = app.entry.icon() {
            icon.extract_icon_as_png_at(IconSize::Jumbo)
        } else {
            None
        };

        list.push(ApplicationListEntry {
            path: app.entry.path().to_owned(),
            icon_png: icon,
            display_name: app.entry.display_name(),
        })
    }

    Arc::new(list)
}

fn gatherer() -> Gatherer {
    Gatherer::new()
        .with_desktop(Priority(1.0))
        .with_start_menu(Priority(1.5))
        .with_windows_apps(Priority(2.0))
}

/// Returns the full executable path for the process that owns `hwnd`.
pub fn get_window_path(window_id: isize) -> WindowsResult<PathBuf> {
    unsafe {
        let mut process_id = 0;
        GetWindowThreadProcessId(HWND(window_id as *mut c_void), Some(&mut process_id));

        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id)?;

        let mut buffer = vec![0u16; 32_768];
        let mut length = buffer.len() as u32;
        let path_result = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        );
        let close_result = CloseHandle(process);

        path_result?;
        close_result?;

        Ok(PathBuf::from(OsString::from_wide(
            &buffer[..length as usize],
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        SpanWriteStrategy, choose_span_write_strategy, display_name_from_exe_path,
        suggestion_replacement,
    };
    use harper_core::linting::Suggestion;
    use std::path::Path;

    #[test]
    fn converts_harper_suggestions_to_span_replacements() {
        let replace = Suggestion::ReplaceWith(vec!['t', 'h', 'e', 'r', 'e']);
        assert_eq!(
            suggestion_replacement("tehre", &replace),
            ("there".to_string(), Some("there".to_string()))
        );

        let remove = Suggestion::Remove;
        assert_eq!(
            suggestion_replacement("extra", &remove),
            (String::new(), Some(String::new()))
        );

        let insert = Suggestion::InsertAfter(vec![',']);
        assert_eq!(
            suggestion_replacement("Hello", &insert),
            ("Hello,".to_string(), None)
        );
    }

    #[test]
    fn derives_display_name_from_executable_path() {
        assert_eq!(
            display_name_from_exe_path(Path::new(r"C:\Program Files\Google\Chrome\chrome.exe")),
            Some("chrome".to_string())
        );
        assert_eq!(display_name_from_exe_path(Path::new("")), None);
    }

    #[test]
    fn rich_text_controls_always_use_span_selection_and_never_full_field_fallback() {
        assert_eq!(
            choose_span_write_strategy(true, false, false),
            SpanWriteStrategy::SpanSelectAndPaste
        );
        assert_eq!(
            choose_span_write_strategy(false, true, false),
            SpanWriteStrategy::SpanSelectAndPaste
        );
        assert_eq!(
            choose_span_write_strategy(false, false, true),
            SpanWriteStrategy::SpanSelectAndPaste
        );
        assert_eq!(
            choose_span_write_strategy(false, false, false),
            SpanWriteStrategy::FullFieldValuePattern
        );
    }
}
