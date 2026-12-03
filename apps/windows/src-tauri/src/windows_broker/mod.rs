use std::ffi::{OsString, c_void};
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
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
use windows::Win32::Foundation::{CloseHandle, HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    GUI_INMOVESIZE, GUITHREADINFO, GetCursorPos, GetForegroundWindow, GetGUIThreadInfo,
    GetWindowRect, GetWindowThreadProcessId,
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
const PASTE_READBACK_POLLS: usize = 10;
const PASTE_READBACK_INTERVAL: Duration = Duration::from_millis(35);

/// Last valid external (non-Elocutio, non-overlay) target window observed on Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastFocusedTarget {
    pub hwnd: isize,
    pub pid: i32,
    pub bundle_id: String,
}

/// Caches the most recent non-Elocutio foreground target so hovering or clicking Elocutio's
/// overlay or Studio never drops accessibility reads or write-backs.
#[derive(Debug, Default, Clone)]
pub struct TargetFocusTracker {
    last_focused: Option<LastFocusedTarget>,
}

impl TargetFocusTracker {
    pub fn record_if_external(
        &mut self,
        hwnd: isize,
        pid: u32,
        bundle_id: &str,
        own_pid: u32,
        is_elocutio: impl Fn(&str) -> bool,
    ) -> Option<&LastFocusedTarget> {
        let trimmed = bundle_id.trim();
        if hwnd == 0 || pid == 0 || pid == own_pid || trimmed.is_empty() || is_elocutio(trimmed) {
            return None;
        }
        self.last_focused = Some(LastFocusedTarget {
            hwnd,
            pid: i32::try_from(pid).unwrap_or(0),
            bundle_id: trimmed.to_string(),
        });
        self.last_focused.as_ref()
    }

    pub fn resolve(
        &mut self,
        current: Option<(isize, u32, &str)>,
        own_pid: u32,
        is_elocutio: impl Fn(&str) -> bool,
    ) -> Option<LastFocusedTarget> {
        if let Some((hwnd, pid, bundle_id)) = current
            && let Some(updated) =
                self.record_if_external(hwnd, pid, bundle_id, own_pid, is_elocutio)
        {
            return Some(updated.clone());
        }
        self.last_focused.clone()
    }

    pub fn current(&self) -> Option<&LastFocusedTarget> {
        self.last_focused.as_ref()
    }
}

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
    last_focused: TargetFocusTracker,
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
            last_focused: TargetFocusTracker::default(),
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

    fn resolve_target_with_fallback(&mut self) -> Option<LastFocusedTarget> {
        let candidate = {
            let mut service = self.lock_service();
            service.resolve_focused_window()
        };
        let resolved_current = candidate.and_then(|hwnd| {
            let mut pid = 0u32;
            unsafe {
                GetWindowThreadProcessId(HWND(hwnd as *mut c_void), Some(&mut pid));
            }
            let path = get_window_path(hwnd).ok()?;
            let bundle_id = path.to_string_lossy().into_owned();
            Some((hwnd, pid, bundle_id))
        });
        let target = self.last_focused.resolve(
            resolved_current
                .as_ref()
                .map(|(h, p, b)| (*h, *p, b.as_str())),
            std::process::id(),
            Self::is_elocutio,
        )?;
        self.lock_service().set_fallback_window(Some(target.hwnd));
        Some(target)
    }

    pub fn should_lint_focused_window(&mut self) -> Option<bool> {
        let Some(target) = self.resolve_target_with_fallback() else {
            if elocutio_desktop::elo_overlay::windows_debug_enabled() {
                eprintln!("[elo-win-debug] should_lint: no foreground/cached external target");
            }
            return None;
        };

        if !(self.is_integration_enabled)(&target.bundle_id) {
            if elocutio_desktop::elo_overlay::windows_debug_enabled() {
                eprintln!(
                    "[elo-win-debug] should_lint=false: integration disabled/ignored for {}",
                    target.bundle_id
                );
            }
            return Some(false);
        }

        match window_is_moving(HWND(target.hwnd as *mut c_void)) {
            Ok(is_moving) => {
                if is_moving && elocutio_desktop::elo_overlay::windows_debug_enabled() {
                    eprintln!(
                        "[elo-win-debug] should_lint=false: window moving ({})",
                        target.bundle_id
                    );
                }
                Some(!is_moving)
            }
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
            FieldSnapshotOutcome::Sensitive => {
                if elocutio_desktop::elo_overlay::windows_debug_enabled() {
                    eprintln!(
                        "[elo-win-debug] get_boxes: sensitive field refused for {:?}",
                        self.last_focused.current().map(|t| t.bundle_id.as_str())
                    );
                }
                self.clear_active_field_state();
                return Some(Vec::new());
            }
            FieldSnapshotOutcome::None => {
                if elocutio_desktop::elo_overlay::windows_debug_enabled() {
                    eprintln!(
                        "[elo-win-debug] get_boxes: no UIA text/document field found for {:?}",
                        self.last_focused.current().map(|t| t.bundle_id.as_str())
                    );
                }
                self.clear_active_field_state();
                return Some(Vec::new());
            }
        };

        if snapshot.is_readonly {
            if elocutio_desktop::elo_overlay::windows_debug_enabled() {
                eprintln!(
                    "[elo-win-debug] get_boxes: field is read-only for {:?}",
                    self.last_focused.current().map(|t| t.bundle_id.as_str())
                );
            }
            self.clear_active_field_state();
            return Some(Vec::new());
        }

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
            if elocutio_desktop::elo_overlay::windows_debug_enabled() {
                eprintln!(
                    "[elo-win-debug] get_boxes: skipping lints (text_len={}) for {:?}",
                    text.len(),
                    self.last_focused.current().map(|t| t.bundle_id.as_str())
                );
            }
            return Some(Vec::new());
        }

        let lints = lint_text(&text);
        let rects = match self
            .lock_service()
            .get_bounding_boxes(&text, lints.values().flatten().map(|lint| lint.span))
        {
            Some(rects) => rects,
            None => {
                if elocutio_desktop::elo_overlay::windows_debug_enabled() {
                    eprintln!(
                        "[elo-win-debug] get_boxes: get_bounding_boxes returned None for {:?}",
                        self.last_focused.current().map(|t| t.bundle_id.as_str())
                    );
                }
                return Some(Vec::new());
            }
        };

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
        let _ = self.resolve_target_with_fallback();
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
        let _ = self.resolve_target_with_fallback();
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
        if snapshot.supports_text_pattern
            && !self
                .lock_service()
                .verify_active_selection(snapshot.window, &selection.text)
        {
            elocutio_desktop::elo_overlay::request_refresh();
            return Err(
                "Active selection collapsed or changed before pasting; nothing was pasted."
                    .to_string(),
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
        if elocutio_desktop::elo_overlay::windows_debug_enabled() {
            eprintln!(
                "[elo-win-debug] replace_selection_via_paste: hwnd={} paste_res={:?} verified={}",
                snapshot.window, paste_res, verified
            );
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
        let cached = self.resolve_target_with_fallback();
        let Some((window, pid, text)) = self.lock_service().get_text_checked()? else {
            return Ok(None);
        };
        let bundle_id = match get_window_path(window) {
            Ok(path) => path.to_string_lossy().into_owned(),
            Err(_) => cached
                .as_ref()
                .map(|t| t.bundle_id.clone())
                .ok_or_else(|| "Could not identify the focused app path.".to_string())?,
        };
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
        Ok(self.resolve_target_with_fallback().map(|t| t.bundle_id))
    }

    fn replace_focused_text(&mut self, text: &str) -> Result<bool, String> {
        let _ = self.resolve_target_with_fallback();
        replace_entire_field_on_service(&self.service, text, false)
    }

    fn replace_target_text(&mut self, new_text: &str) -> Result<bool, String> {
        let _ = self.resolve_target_with_fallback();
        replace_entire_field_on_service(&self.service, new_text, true)
    }

    fn focused_app_display_name(&self) -> Option<String> {
        let bundle_id = self.last_focused.current().map(|t| t.bundle_id.as_str())?;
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
        self.last_focused.current().map(|t| t.pid)
    }

    fn active_target_window_frame(&self) -> Option<(isize, Rect, bool)> {
        let hwnd_raw = self
            .last_focused
            .current()
            .map(|t| t.hwnd)
            .or_else(|| self.lock_service().last_focused_window())?;
        if hwnd_raw == 0 {
            return None;
        }
        let hwnd = HWND(hwnd_raw as *mut c_void);
        let mut rect = RECT::default();
        unsafe { GetWindowRect(hwnd, &mut rect) }.ok()?;
        let width = (rect.right - rect.left) as f64;
        let height = (rect.bottom - rect.top) as f64;
        if width <= 0.0 || height <= 0.0 {
            return None;
        }
        let is_moving = window_is_moving(hwnd).unwrap_or(false);
        Some((
            hwnd_raw,
            Rect::new(rect.left as f64, rect.top as f64, width, height),
            is_moving,
        ))
    }

    fn records_accepted_edit_on_apply(&self) -> bool {
        true
    }

    fn replace_target_span(&mut self, source_text: &str, edit: SpanEdit<'_>) -> Result<(), String> {
        let _ = self.resolve_target_with_fallback();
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

static APPLY_SPAN_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

struct ApplySpanInFlightGuard;

impl ApplySpanInFlightGuard {
    fn try_acquire() -> Option<Self> {
        APPLY_SPAN_IN_FLIGHT
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for ApplySpanInFlightGuard {
    fn drop(&mut self) {
        APPLY_SPAN_IN_FLIGHT.store(false, Ordering::Release);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpanWriteStrategy {
    /// True single-line / plain-text `Edit` controls without `UITextPattern`:
    /// whole-field `ValuePattern::SetValue` cannot destroy rich formatting.
    FullFieldValuePattern,
    /// Any control supporting `UITextPattern`, `ControlType::Document`, or Word
    /// (`WINWORD.EXE`): always use span-level `UITextPattern` selection +
    /// `Ctrl+V` paste of ONLY the replacement slice so tables, HTML styling,
    /// and embedded images are preserved.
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
    let Some(_in_flight) = ApplySpanInFlightGuard::try_acquire() else {
        if elocutio_desktop::elo_overlay::windows_debug_enabled() {
            eprintln!("[elo-win-debug] apply_span IGNORED: another span edit is already in flight");
        }
        return Err("Another replacement is already in progress.".to_string());
    };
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
        let value_outcome = lock_automation(service).set_value_with_readback(
            snapshot.window,
            Some(&snapshot.text),
            &updated,
        );
        if elocutio_desktop::elo_overlay::windows_debug_enabled() {
            eprintln!(
                "[elo-win-debug] apply_span: hwnd={} pid={} span=({}..{}) original={:?} replacement={:?} readonly={} strategy={:?} set_value={:?}",
                snapshot.window,
                snapshot.pid,
                live_start,
                live_end,
                original,
                edit.text,
                snapshot.is_readonly,
                write_strategy,
                value_outcome
            );
        }
        match value_outcome {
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
    } else if elocutio_desktop::elo_overlay::windows_debug_enabled() {
        eprintln!(
            "[elo-win-debug] apply_span: hwnd={} pid={} span=({}..{}) original={:?} replacement={:?} readonly={} strategy={:?} (skipping ValuePattern::SetValue)",
            snapshot.window,
            snapshot.pid,
            live_start,
            live_end,
            original,
            edit.text,
            snapshot.is_readonly,
            write_strategy,
        );
    }
    if !applied {
        let select_outcome = lock_automation(service).select_span(SpanSelectRequest {
            window: snapshot.window,
            expected_live: snapshot.text.clone(),
            char_start: live_start,
            char_len: live_end - live_start,
            expected_original: original.clone(),
        });
        if elocutio_desktop::elo_overlay::windows_debug_enabled() {
            eprintln!(
                "[elo-win-debug] apply_span: select_span outcome={:?} hwnd={}",
                select_outcome, snapshot.window
            );
        }
        match select_outcome {
            SpanSelectOutcome::Sensitive => {
                return Err("Refusing to modify a password or protected text field.".to_string());
            }
            SpanSelectOutcome::Mismatch => {
                elocutio_desktop::elo_overlay::request_refresh();
                return Err(
                    "The target text range did not match the expected text; edit aborted safely."
                        .to_string(),
                );
            }
            SpanSelectOutcome::Selected => {
                if !clipboard::activate_window(snapshot.window) {
                    return Err(
                        "Could not bring the target app to the front, so nothing was pasted."
                            .to_string(),
                    );
                }
                let mut selection_confirmed =
                    lock_automation(service).verify_active_selection(snapshot.window, &original);
                if !selection_confirmed {
                    let retry = lock_automation(service).select_span(SpanSelectRequest {
                        window: snapshot.window,
                        expected_live: snapshot.text.clone(),
                        char_start: live_start,
                        char_len: live_end - live_start,
                        expected_original: original.clone(),
                    });
                    if retry == SpanSelectOutcome::Selected {
                        selection_confirmed = lock_automation(service)
                            .verify_active_selection(snapshot.window, &original);
                    }
                }
                if !selection_confirmed {
                    if elocutio_desktop::elo_overlay::windows_debug_enabled() {
                        eprintln!(
                            "[elo-win-debug] apply_span ABORT BEFORE Ctrl+V: active UIA selection did not match {:?}",
                            original
                        );
                    }
                    elocutio_desktop::elo_overlay::request_refresh();
                    return Err(
                        "Active selection collapsed or did not match the target text; aborted safely before pasting."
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
                if elocutio_desktop::elo_overlay::windows_debug_enabled() {
                    eprintln!(
                        "[elo-win-debug] apply_span: paste_res={:?} verified_readback={}",
                        paste_res, applied
                    );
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
        SpanWriteStrategy, TargetFocusTracker, choose_span_write_strategy,
        display_name_from_exe_path, suggestion_replacement,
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

    #[test]
    fn target_focus_tracker_ignores_elocutio_and_preserves_last_external_target() {
        let mut tracker = TargetFocusTracker::default();
        let own_pid = 9001;
        let is_elocutio = |bundle: &str| bundle.to_ascii_lowercase().contains("elocutio");

        // Record an external Word window.
        let recorded = tracker.resolve(
            Some((101, 4000, r"C:\Program Files\Microsoft Office\WINWORD.EXE")),
            own_pid,
            is_elocutio,
        );
        assert_eq!(
            recorded.as_ref().map(|t| (t.hwnd, t.pid)),
            Some((101, 4000))
        );

        // Hovering/focusing Elocutio (own PID, elocutio bundle, or hwnd=0) must NOT overwrite it.
        let preserved_own_pid = tracker.resolve(
            Some((202, own_pid, r"C:\Apps\elocutio-windows.exe")),
            own_pid,
            is_elocutio,
        );
        assert_eq!(preserved_own_pid.as_ref().map(|t| t.hwnd), Some(101));

        let preserved_elocutio_bundle = tracker.resolve(
            Some((203, 5555, r"C:\Apps\Elocutio.exe")),
            own_pid,
            is_elocutio,
        );
        assert_eq!(
            preserved_elocutio_bundle.as_ref().map(|t| t.hwnd),
            Some(101)
        );

        assert!(
            tracker
                .record_if_external(0, 4000, r"C:\Windows\notepad.exe", own_pid, is_elocutio)
                .is_none()
        );
        assert_eq!(tracker.current().map(|t| t.hwnd), Some(101));

        // Focusing another external app updates the cached target.
        let updated = tracker.resolve(
            Some((303, 6000, r"C:\Windows\System32\notepad.exe")),
            own_pid,
            is_elocutio,
        );
        assert_eq!(updated.as_ref().map(|t| (t.hwnd, t.pid)), Some((303, 6000)));
    }

    #[test]
    fn rich_text_and_text_pattern_controls_never_use_full_field_set_value() {
        use super::{SpanWriteStrategy, choose_span_write_strategy};

        // New Outlook / Chromium contenteditable / RichEdit / Notepad with UITextPattern:
        // must route to span-level select + paste so tables, styling, and embedded images survive.
        assert_eq!(
            choose_span_write_strategy(true, true, false),
            SpanWriteStrategy::SpanSelectAndPaste
        );
        assert_eq!(
            choose_span_write_strategy(true, false, false),
            SpanWriteStrategy::SpanSelectAndPaste
        );
        assert_eq!(
            choose_span_write_strategy(false, true, false),
            SpanWriteStrategy::SpanSelectAndPaste
        );
        assert_eq!(
            choose_span_write_strategy(true, true, true),
            SpanWriteStrategy::SpanSelectAndPaste
        );
        assert_eq!(
            choose_span_write_strategy(false, false, true),
            SpanWriteStrategy::SpanSelectAndPaste
        );

        // Plain single-line Edit without UITextPattern can safely use ValuePattern::SetValue.
        assert_eq!(
            choose_span_write_strategy(false, false, false),
            SpanWriteStrategy::FullFieldValuePattern
        );
    }
}
