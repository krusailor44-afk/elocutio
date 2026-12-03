use std::ffi::c_void;
use std::iter::once;
use std::mem::size_of;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::time::{Duration, Instant};

use crate::windows_broker::get_focused_monitor_scale;
use elocutio_desktop::os_broker::{
    normalize_windows_newlines, texts_match_for_write_readback, texts_match_normalized,
};
use elocutio_desktop::rect::Rect;
use harper_core::Span;
use uiautomation::patterns::{UITextPattern, UITextRange, UIValuePattern};
use uiautomation::types::{
    ControlType, Handle, TextAttribute, TextPatternRangeEndpoint, TextUnit, TreeScope, UIProperty,
};
use uiautomation::{Error, Result, UIAutomation, UIElement};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::Com::SAFEARRAY;
use windows::Win32::System::Ole::{
    SafeArrayDestroy, SafeArrayGetDim, SafeArrayGetElement, SafeArrayGetElemsize,
    SafeArrayGetLBound, SafeArrayGetUBound,
};
use windows::Win32::UI::Accessibility::IUIAutomationTextRange;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    ES_PASSWORD, EnumChildWindows, GUITHREADINFO, GWL_STYLE, GetClassNameW, GetClientRect,
    GetForegroundWindow, GetGUIThreadInfo, GetWindowLongW, GetWindowRect, GetWindowThreadProcessId,
    IsWindow, IsWindowVisible,
};
use windows::core::BOOL;

const SENSITIVE_FIELD_MSG: &str = "Refusing to read a password or protected text field.";

/// Pure check deciding whether an input must be blocked by the sensitive-field guard.
pub fn should_refuse_sensitive_input(is_password: bool, is_win32_edit_password: bool) -> bool {
    is_password || is_win32_edit_password
}

#[derive(Debug, Clone)]
pub struct SelectionSnapshot {
    pub text: String,
    pub char_start: usize,
    pub char_end: usize,
    pub utf16_start: isize,
    pub utf16_len: isize,
    pub rect: Option<Rect>,
}

#[derive(Debug, Clone)]
pub struct FieldSnapshot {
    pub window: isize,
    pub pid: i32,
    pub text: String,
    pub field_rect: Option<Rect>,
    pub selection: Option<SelectionSnapshot>,
    pub is_readonly: bool,
    pub supports_text_pattern: bool,
    pub is_document_control: bool,
    pub is_word_document: bool,
}

#[derive(Debug, Clone)]
pub enum FieldSnapshotOutcome {
    Found(FieldSnapshot),
    Sensitive,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueWriteOutcome {
    Applied,
    Sensitive,
    FallbackNeeded,
    StaleText,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanSelectOutcome {
    Selected,
    Sensitive,
    Mismatch,
    Unsupported,
}

struct WorkerData {
    sender: SyncSender<(WorkerJob, Vec<JobArgument>)>,
    receiver: Receiver<JobResult>,
}

#[derive(Debug)]
struct ValueWriteRequest {
    window: isize,
    expected_before: Option<String>,
    new_text: String,
}

#[derive(Debug)]
pub struct SpanSelectRequest {
    pub window: isize,
    pub expected_live: String,
    pub char_start: usize,
    pub char_len: usize,
    pub expected_original: String,
}

#[derive(Debug)]
struct ActiveSelectionCheckRequest {
    window: isize,
    expected_original: String,
}

#[derive(Debug)]
enum JobArgument {
    Span(Span<char>),
    Window(isize),
    MaxChars(i32),
    Text(String),
    ValueWrite(ValueWriteRequest),
    SpanSelect(SpanSelectRequest),
    ActiveSelectionCheck(ActiveSelectionCheckRequest),
}

const WORKER_JOB_TIMEOUT: Duration = Duration::from_millis(2500);
const WORKER_RESTART_LOG_COOLDOWN: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerFailure {
    TimedOut,
    Disconnected,
}

fn run_channel_job_with_timeout<T, R>(
    sender: &SyncSender<T>,
    receiver: &Receiver<R>,
    payload: T,
    timeout: Duration,
) -> std::result::Result<R, WorkerFailure> {
    if sender.send(payload).is_err() {
        return Err(WorkerFailure::Disconnected);
    }
    match receiver.recv_timeout(timeout) {
        Ok(result) => Ok(result),
        Err(RecvTimeoutError::Timeout) => Err(WorkerFailure::TimedOut),
        Err(RecvTimeoutError::Disconnected) => Err(WorkerFailure::Disconnected),
    }
}

#[derive(Debug)]
enum JobResult {
    Field(FieldSnapshotOutcome),
    ValueWrite(ValueWriteOutcome),
    SpanSelect(SpanSelectOutcome),
    SelectionVerified(bool),
    GroupedRects(Vec<Vec<Rect>>),
    Err,
}

type WorkerJob = fn(&UIAutomation, Vec<JobArgument>) -> JobResult;

/// Runs and communicates with a worker thread to interact with the Win32 Automation API.
pub struct AutomationService {
    worker_data: Option<WorkerData>,
    last_focused_window: Option<isize>,
    last_worker_restart_log: Option<Instant>,
}

impl AutomationService {
    pub fn create_and_start() -> Self {
        let mut output = Self {
            last_focused_window: None,
            worker_data: None,
            last_worker_restart_log: None,
        };
        output.start_worker_thread();
        output
    }

    fn start_worker_thread(&mut self) {
        let (job_sender, job_receiver) = sync_channel::<(WorkerJob, Vec<JobArgument>)>(1);
        let (result_sender, result_receiver) = sync_channel(1);

        std::thread::spawn(move || {
            let automation = match UIAutomation::new() {
                Ok(automation) => automation,
                Err(error) => {
                    eprintln!("Could not start UI Automation: {error}");
                    return;
                }
            };

            while let Ok((job, arguments)) = job_receiver.recv() {
                let result = job(&automation, arguments);
                if let Err(TrySendError::Disconnected(_)) = result_sender.try_send(result) {
                    break;
                }
            }
        });

        self.worker_data = Some(WorkerData {
            receiver: result_receiver,
            sender: job_sender,
        });
    }

    fn stop_worker_thread(&mut self) {
        self.worker_data = None;
    }

    fn log_worker_restart(&mut self, reason: &str) {
        let now = Instant::now();
        let should_log = self
            .last_worker_restart_log
            .is_none_or(|prev| now.duration_since(prev) >= WORKER_RESTART_LOG_COOLDOWN);
        if should_log {
            self.last_worker_restart_log = Some(now);
            eprintln!("[elo-win] UI Automation worker restarted ({reason})");
        }
    }

    fn run_worker_job(&mut self, job: WorkerJob, arguments: Vec<JobArgument>) -> Option<JobResult> {
        if self.worker_data.is_none() {
            self.start_worker_thread();
        }
        let outcome = {
            let worker_data = self.worker_data.as_ref()?;
            run_channel_job_with_timeout(
                &worker_data.sender,
                &worker_data.receiver,
                (job, arguments),
                WORKER_JOB_TIMEOUT,
            )
        };
        match outcome {
            Ok(result) => Some(result),
            Err(WorkerFailure::TimedOut) => {
                self.log_worker_restart("job timed out");
                self.worker_data = None;
                self.start_worker_thread();
                None
            }
            Err(WorkerFailure::Disconnected) => {
                self.log_worker_restart("worker disconnected");
                self.worker_data = None;
                self.start_worker_thread();
                None
            }
        }
    }

    fn get_field_snapshot_with_limit(&mut self, max_chars: Option<i32>) -> FieldSnapshotOutcome {
        let Some(window) = self.resolve_focused_window() else {
            return FieldSnapshotOutcome::None;
        };
        let mut args = vec![JobArgument::Window(window)];
        if let Some(limit) = max_chars {
            args.push(JobArgument::MaxChars(limit));
        }
        let Some(JobResult::Field(outcome)) = self.run_worker_job(get_field_snapshot_job, args)
        else {
            return FieldSnapshotOutcome::None;
        };
        outcome
    }

    /// Reads the focused field snapshot (text, bounds, selection, read-only, sensitivity).
    pub fn get_field_snapshot(&mut self) -> FieldSnapshotOutcome {
        let limit = i32::try_from(super::MAX_AUTO_LINT_BYTES + 1).unwrap_or(16_001);
        self.get_field_snapshot_with_limit(Some(limit))
    }

    /// Reads just the live text of the focused field, failing cleanly on password controls.
    pub fn get_text_checked(
        &mut self,
    ) -> std::result::Result<Option<(isize, i32, String)>, String> {
        match self.get_field_snapshot_with_limit(None) {
            FieldSnapshotOutcome::Found(snapshot) => {
                Ok(Some((snapshot.window, snapshot.pid, snapshot.text)))
            }
            FieldSnapshotOutcome::Sensitive => Err(SENSITIVE_FIELD_MSG.to_string()),
            FieldSnapshotOutcome::None => Ok(None),
        }
    }

    /// Attempts to set the focused field's value directly via `UIValuePattern` and read-back
    /// verification. Returns `FallbackNeeded` for Chromium/Electron or unsupported controls.
    pub fn set_value_with_readback(
        &mut self,
        window: isize,
        expected_before: Option<&str>,
        new_text: &str,
    ) -> ValueWriteOutcome {
        let request = ValueWriteRequest {
            window,
            expected_before: expected_before.map(str::to_string),
            new_text: new_text.to_string(),
        };
        match self.run_worker_job(set_value_job, vec![JobArgument::ValueWrite(request)]) {
            Some(JobResult::ValueWrite(outcome)) => outcome,
            _ => ValueWriteOutcome::FallbackNeeded,
        }
    }

    /// Programmatically selects a text span via UIA `TextPattern`, verifying that the
    /// selected range matches `request.expected_original`.
    pub fn select_span(&mut self, request: SpanSelectRequest) -> SpanSelectOutcome {
        match self.run_worker_job(select_span_job, vec![JobArgument::SpanSelect(request)]) {
            Some(JobResult::SpanSelect(outcome)) => outcome,
            _ => SpanSelectOutcome::Unsupported,
        }
    }

    /// Confirms right before `Ctrl+V` that UIA holds a non-empty selection matching
    /// `expected_original` (aborting if `Select()` collapsed to a caret or cleared).
    pub fn verify_active_selection(&mut self, window: isize, expected_original: &str) -> bool {
        let req = ActiveSelectionCheckRequest {
            window,
            expected_original: expected_original.to_string(),
        };
        matches!(
            self.run_worker_job(
                verify_active_selection_job,
                vec![JobArgument::ActiveSelectionCheck(req)]
            ),
            Some(JobResult::SelectionVerified(true))
        )
    }

    /// Computes bounding boxes for lint spans in the focused text field.
    pub fn get_bounding_boxes(
        &mut self,
        text: &str,
        spans: impl IntoIterator<Item = Span<char>>,
    ) -> Option<Vec<Vec<Rect>>> {
        let window = self.resolve_focused_window()?;

        let result = self.run_worker_job(
            get_bounding_rect_job,
            once(JobArgument::Window(window))
                .chain(once(JobArgument::Text(text.to_string())))
                .chain(spans.into_iter().map(JobArgument::Span))
                .collect(),
        )?;

        match result {
            JobResult::GroupedRects(rects) => Some(rects),
            _ => None,
        }
    }

    /// Returns the foreground source window, retaining the last valid external window while
    /// Elocutio owns focus or during transient null-foreground transitions.
    pub fn resolve_focused_window(&mut self) -> Option<isize> {
        let last_valid = self
            .last_focused_window
            .filter(|&hwnd| is_valid_window_handle(hwnd));

        let Some((focused_window, focused_process_id)) = focused_window() else {
            self.last_focused_window = last_valid;
            return last_valid;
        };

        if focused_process_id == std::process::id() {
            self.last_focused_window = last_valid;
            return last_valid;
        }

        self.last_focused_window = Some(focused_window);
        Some(focused_window)
    }

    pub fn set_fallback_window(&mut self, window: Option<isize>) {
        self.last_focused_window = window.filter(|&hwnd| is_valid_window_handle(hwnd));
    }

    pub fn last_focused_window(&self) -> Option<isize> {
        self.last_focused_window
            .filter(|&hwnd| is_valid_window_handle(hwnd))
    }
}

impl Drop for AutomationService {
    fn drop(&mut self) {
        self.stop_worker_thread();
    }
}

enum ElementLookup {
    Found(UIElement),
    Sensitive,
    NotFound,
}

fn element_is_win32_password(element: &UIElement) -> bool {
    let Ok(ControlType::Edit) = element.get_control_type() else {
        return false;
    };
    let Ok(handle) = element.get_native_window_handle() else {
        return false;
    };
    let hwnd: HWND = handle.into();
    if hwnd.0.is_null() {
        return false;
    }
    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) };
    (style & ES_PASSWORD) != 0
}

fn element_itself_is_sensitive(element: &UIElement) -> bool {
    let is_password = element.is_password().unwrap_or(false)
        || element
            .get_property_value(UIProperty::IsPassword)
            .ok()
            .is_some_and(|ref value| TryInto::<bool>::try_into(value).unwrap_or(false));
    let win32_pw = element_is_win32_password(element);
    should_refuse_sensitive_input(is_password, win32_pw)
}

fn is_sensitive_element(automation: &UIAutomation, element: &UIElement) -> bool {
    if element_itself_is_sensitive(element) {
        return true;
    }

    // Check immediate ancestors (up to 3 levels) so Chromium/Electron shadow leaves inside an
    // `<input type="password">` still inherit their host's password protection.
    let Ok(walker) = automation.get_control_view_walker() else {
        return false;
    };
    let mut current = element.clone();
    for _ in 0..3 {
        let Ok(parent) = walker.get_parent(&current) else {
            break;
        };
        if element_itself_is_sensitive(&parent) {
            return true;
        }
        current = parent;
    }
    false
}

fn has_text_or_value_pattern(element: &UIElement) -> bool {
    element.get_pattern::<UITextPattern>().is_ok()
        || element.get_pattern::<UIValuePattern>().is_ok()
}

fn should_walk_parent_for_text_field(element: &UIElement) -> bool {
    match element.get_control_type() {
        Ok(
            ControlType::Button
            | ControlType::CheckBox
            | ControlType::ComboBox
            | ControlType::Hyperlink
            | ControlType::Image
            | ControlType::List
            | ControlType::ListItem
            | ControlType::Menu
            | ControlType::MenuBar
            | ControlType::MenuItem
            | ControlType::RadioButton
            | ControlType::ScrollBar
            | ControlType::Slider
            | ControlType::Spinner
            | ControlType::StatusBar
            | ControlType::Tab
            | ControlType::TabItem
            | ControlType::TitleBar
            | ControlType::ToolBar
            | ControlType::ToolTip
            | ControlType::Tree
            | ControlType::TreeItem
            | ControlType::Window,
        ) => false,
        Ok(_) | Err(_) => true,
    }
}

fn is_stop_ancestor_control_type(element: &UIElement) -> bool {
    matches!(
        element.get_control_type(),
        Ok(ControlType::Window
            | ControlType::Menu
            | ControlType::MenuBar
            | ControlType::ToolBar
            | ControlType::TitleBar)
    )
}

fn element_has_readable_text(element: &UIElement, expected_text: Option<&str>) -> bool {
    let Ok(text) = read_element_text(element) else {
        return false;
    };
    match expected_text {
        Some(expected) => texts_match_normalized(expected, &text),
        None => true,
    }
}

fn resolve_text_element_or_ancestor(
    automation: &UIAutomation,
    start: &UIElement,
    expected_text: Option<&str>,
) -> ElementLookup {
    if is_sensitive_element(automation, start) {
        return ElementLookup::Sensitive;
    }

    if has_text_or_value_pattern(start) && element_has_readable_text(start, expected_text) {
        return ElementLookup::Found(start.clone());
    }

    if !should_walk_parent_for_text_field(start) {
        return ElementLookup::NotFound;
    }

    let Ok(walker) = automation.get_control_view_walker() else {
        return ElementLookup::NotFound;
    };

    let mut current = start.clone();
    for _ in 0..8 {
        let Ok(parent) = walker.get_parent(&current) else {
            break;
        };
        if element_itself_is_sensitive(&parent) {
            return ElementLookup::Sensitive;
        }
        if has_text_or_value_pattern(&parent) && element_has_readable_text(&parent, expected_text) {
            return ElementLookup::Found(parent);
        }
        if is_stop_ancestor_control_type(&parent) {
            break;
        }
        current = parent;
    }

    ElementLookup::NotFound
}

fn read_element_text(element: &UIElement) -> Result<String> {
    read_element_text_bounded(element, -1)
}

fn read_element_text_bounded(element: &UIElement, max_chars: i32) -> Result<String> {
    if let Ok(pattern) = element.get_pattern::<UITextPattern>()
        && let Ok(range) = pattern.get_document_range()
        && let Ok(text) = range.get_text(max_chars)
    {
        return Ok(normalize_windows_newlines(&text));
    }

    let value_pattern: UIValuePattern = element.get_pattern()?;
    Ok(normalize_windows_newlines(&value_pattern.get_value()?))
}

/// UIA read-only signals inspected to distinguish editable `Document` canvases (e.g. Microsoft
/// Word `_WwG`) from genuinely read-only views (Protected View, static browser/WebView2 pages).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReadonlySignals {
    pub is_enabled: bool,
    pub is_document_control: bool,
    pub is_word_document: bool,
    pub value_pattern_readonly: Option<bool>,
    pub has_text_pattern: bool,
    /// `Some(true)` / `Some(false)` when `TextAttribute::IsReadOnly` resolves cleanly; `None` if
    /// unavailable or mixed.
    pub text_range_readonly: Option<bool>,
    /// Result of `UITextPattern2::GetCaretRange()` (`active` flag), if supported.
    pub has_active_caret: Option<bool>,
    pub has_keyboard_focus: bool,
}

/// Pure classification of whether an element must be treated as read-only.
pub fn classify_element_readonly(signals: ReadonlySignals) -> bool {
    if !signals.is_enabled {
        return true;
    }

    if signals.is_document_control && signals.has_text_pattern {
        if let Some(readonly) = signals.text_range_readonly {
            return readonly;
        }
        if signals.has_active_caret == Some(true) {
            return false;
        }
        if signals.is_word_document && signals.has_keyboard_focus {
            return false;
        }
        if signals.value_pattern_readonly == Some(false) {
            return false;
        }
        return true;
    }

    signals.value_pattern_readonly == Some(true)
}

fn text_range_readonly_attr(range: &UITextRange) -> Option<bool> {
    range
        .get_attribute_value(TextAttribute::IsReadOnly)
        .ok()
        .and_then(|ref value| TryInto::<bool>::try_into(value).ok())
}

fn inspect_readonly_signals(element: &UIElement, window: isize) -> ReadonlySignals {
    let is_enabled = element.is_enabled() != Ok(false);
    let is_document_control = matches!(element.get_control_type(), Ok(ControlType::Document));
    let is_word_document = is_document_control
        && (hwnd_class_name(HWND(window as *mut c_void)) == "OpusApp"
            || element.get_classname().ok().as_deref() == Some("_WwG"));

    let value_pattern_readonly = element
        .get_pattern::<UIValuePattern>()
        .ok()
        .and_then(|vp| vp.is_readonly().ok())
        .or_else(|| {
            element
                .get_property_value(UIProperty::ValueIsReadOnly)
                .ok()
                .and_then(|ref value| TryInto::<bool>::try_into(value).ok())
        });

    let mut has_text_pattern = false;
    let mut text_range_readonly = None;
    let mut has_active_caret = None;

    if let Ok(text_pattern) = element.get_pattern::<UITextPattern>() {
        has_text_pattern = true;
        let caret_range = match text_pattern.get_caret_range() {
            Ok((active, range)) => {
                has_active_caret = Some(active);
                active.then_some(range)
            }
            Err(_) => None,
        };
        if let Ok(sel_ranges) = text_pattern.get_selection()
            && let Some(first_sel) = sel_ranges.first()
        {
            text_range_readonly = text_range_readonly_attr(first_sel);
        }
        if text_range_readonly.is_none()
            && let Some(ref caret) = caret_range
        {
            text_range_readonly = text_range_readonly_attr(caret);
        }
        if text_range_readonly.is_none()
            && let Ok(doc_range) = text_pattern.get_document_range()
        {
            text_range_readonly = text_range_readonly_attr(&doc_range);
        }
    }

    let has_keyboard_focus = element.has_keyboard_focus() == Ok(true)
        || (is_word_document
            && gui_thread_focus_hwnd(window).is_some_and(|focus_hwnd| {
                is_valid_window_handle(focus_hwnd)
                    && hwnd_class_name(HWND(focus_hwnd as *mut c_void)) == "_WwG"
            }));

    ReadonlySignals {
        is_enabled,
        is_document_control,
        is_word_document,
        value_pattern_readonly,
        has_text_pattern,
        text_range_readonly,
        has_active_caret,
        has_keyboard_focus,
    }
}

fn gui_thread_focus_hwnd(window: isize) -> Option<isize> {
    if window == 0 {
        return None;
    }
    let thread_id = unsafe { GetWindowThreadProcessId(HWND(window as *mut c_void), None) };
    if thread_id == 0 {
        return None;
    }
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetGUIThreadInfo(thread_id, &mut info) }.is_err() {
        return None;
    }
    let focus_hwnd = info.hwndFocus.0 as isize;
    (focus_hwnd != 0).then_some(focus_hwnd)
}

fn window_pid(window: isize) -> u32 {
    if window == 0 {
        return 0;
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(HWND(window as *mut c_void), Some(&mut pid));
    }
    pid
}

fn is_valid_window_handle(window: isize) -> bool {
    window != 0 && unsafe { IsWindow(Some(HWND(window as *mut c_void))).as_bool() }
}

fn hwnd_class_name(hwnd: HWND) -> String {
    if hwnd.0.is_null() {
        return String::new();
    }
    let mut buf = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    let len = (len as usize).min(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

fn find_known_editor_child_hwnds(parent: HWND) -> Vec<HWND> {
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if !unsafe { IsWindowVisible(hwnd).as_bool() } {
            return BOOL(1);
        }
        let class = hwnd_class_name(hwnd);
        if class == "_WwG" || class == "RichEditD2DPT" {
            let list = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
            list.push(hwnd);
        }
        BOOL(1)
    }

    let mut found: Vec<HWND> = Vec::new();
    if !parent.0.is_null() {
        let ptr = (&mut found as *mut Vec<HWND>) as isize;
        let _ = unsafe { EnumChildWindows(Some(parent), Some(enum_proc), LPARAM(ptr)) };
    }
    found
}

fn window_scale_for_hwnd(window: isize) -> f64 {
    if window != 0 {
        let hwnd = HWND(window as *mut c_void);
        let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        let mut dpi_x = 0u32;
        let mut dpi_y = 0u32;
        if unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.is_ok()
            && dpi_x > 0
        {
            return f64::from(dpi_x) / 96.0;
        }
    }
    get_focused_monitor_scale()
}

fn find_focused_text_element(
    automation: &UIAutomation,
    window: isize,
    expected_text: Option<&str>,
) -> ElementLookup {
    let target_pid = window_pid(window);

    // Fast path: ask UIA directly for the globally focused element (or its immediate
    // Document/Edit ancestor) when that window's process currently owns keyboard focus.
    if let Ok(focused) = automation.get_focused_element() {
        let same_process = target_pid == 0 || focused.get_process_id() == Ok(target_pid);
        if same_process {
            match resolve_text_element_or_ancestor(automation, &focused, expected_text) {
                ElementLookup::NotFound => {}
                outcome => return outcome,
            }
        }
    }

    // Secondary Win32 focus path: targets child edit/document HWNDs such as Notepad's
    // RichEditD2DPT or Word's _WwG when the top-level window host differs.
    if let Some(focus_hwnd) = gui_thread_focus_hwnd(window)
        && focus_hwnd != window
        && let Ok(focus_elem) = automation.element_from_handle(Handle::from(focus_hwnd))
    {
        match resolve_text_element_or_ancestor(automation, &focus_elem, expected_text) {
            ElementLookup::NotFound => {}
            outcome => return outcome,
        }
    }

    // Known Win32 editor canvas children (_WwG in Word / Outlook compose, RichEditD2DPT in
    // Notepad) when focus is held on a wrapper pane or while Elocutio temporarily owns focus.
    let top_hwnd = HWND(window as *mut c_void);
    for child_hwnd in find_known_editor_child_hwnds(top_hwnd) {
        if let Ok(child_elem) = automation.element_from_handle(Handle::from(child_hwnd.0 as isize))
        {
            match resolve_text_element_or_ancestor(automation, &child_elem, expected_text) {
                ElementLookup::NotFound => {}
                outcome => return outcome,
            }
        }
    }

    let Ok(root) = automation.element_from_handle(Handle::from(window)) else {
        return ElementLookup::NotFound;
    };
    if let Ok(keyboard_condition) =
        automation.create_property_condition(UIProperty::HasKeyboardFocus, true.into(), None)
        && let Ok(elements) = root.find_all(TreeScope::Subtree, &keyboard_condition)
    {
        for element in elements {
            match resolve_text_element_or_ancestor(automation, &element, expected_text) {
                ElementLookup::NotFound => continue,
                outcome => return outcome,
            }
        }
    }

    // Word / OpusApp UIA tree fallback: find visible Document element when HasKeyboardFocus
    // is reported on a non-text wrapper pane or suppressed while overlay holds focus.
    if hwnd_class_name(top_hwnd) == "OpusApp"
        && let Ok(doc_condition) = automation.create_property_condition(
            UIProperty::ControlType,
            (ControlType::Document as i32).into(),
            None,
        )
        && let Ok(docs) = root.find_all(TreeScope::Subtree, &doc_condition)
    {
        for doc in docs {
            if is_sensitive_element(automation, &doc) {
                return ElementLookup::Sensitive;
            }
            if doc.get_pattern::<UITextPattern>().is_ok()
                && element_has_readable_text(&doc, expected_text)
            {
                return ElementLookup::Found(doc);
            }
        }
    }

    if elocutio_desktop::elo_overlay::windows_debug_enabled() {
        let focused_desc = automation.get_focused_element().ok().map(|e| {
            format!(
                "ctrl={:?}, class={:?}, pid={:?}",
                e.get_control_type().ok(),
                e.get_classname().ok(),
                e.get_process_id().ok()
            )
        });
        eprintln!(
            "[elo-win-debug] find_focused_text_element NotFound: window_class={:?} target_pid={} gui_focus={:?} uia_focused={:?}",
            hwnd_class_name(top_hwnd),
            target_pid,
            gui_thread_focus_hwnd(window),
            focused_desc,
        );
    }

    ElementLookup::NotFound
}

fn union_raw_rects(rects: &[(f64, f64, f64, f64)], scale: f64) -> Option<Rect> {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;

    for &(x, y, w, h) in rects {
        if !x.is_finite()
            || !y.is_finite()
            || !w.is_finite()
            || !h.is_finite()
            || w <= 0.0
            || h <= 0.0
        {
            continue;
        }
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x + w);
        max_y = max_y.max(y + h);
    }

    if !min_x.is_finite() || max_x <= min_x || max_y <= min_y {
        return None;
    }

    Some(Rect::new(
        min_x / scale,
        min_y / scale,
        (max_x - min_x) / scale,
        (max_y - min_y) / scale,
    ))
}

fn clamp_rect_within_monitor(rect: Rect, monitor: Rect) -> Rect {
    if rect.width <= 0.0 || rect.height <= 0.0 {
        return monitor;
    }
    let left = rect.x.max(monitor.x);
    let top = rect.y.max(monitor.y);
    let right = (rect.x + rect.width).min(monitor.x + monitor.width);
    let bottom = (rect.y + rect.height).min(monitor.y + monitor.height);
    if right > left + 4.0 && bottom > top + 4.0 {
        Rect::new(left, top, right - left, bottom - top)
    } else {
        rect
    }
}

fn window_monitor_logical_bounds(window: isize, fallback_scale: f64) -> Option<Rect> {
    let hwnd = if window != 0 {
        HWND(window as *mut c_void)
    } else {
        unsafe { GetForegroundWindow() }
    };
    if hwnd.0.is_null() {
        return None;
    }
    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut mi = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool() {
        return None;
    }
    let mut dpi_x = 0u32;
    let mut dpi_y = 0u32;
    let _ = unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
    let scale = if dpi_x > 0 {
        f64::from(dpi_x) / 96.0
    } else if fallback_scale > 0.0 {
        fallback_scale
    } else {
        1.0
    };
    let w = (mi.rcMonitor.right - mi.rcMonitor.left) as f64 / scale;
    let h = (mi.rcMonitor.bottom - mi.rcMonitor.top) as f64 / scale;
    (w > 0.0 && h > 0.0).then(|| {
        Rect::new(
            mi.rcMonitor.left as f64 / scale,
            mi.rcMonitor.top as f64 / scale,
            w,
            h,
        )
    })
}

fn win32_hwnd_logical_rect(hwnd_raw: isize, scale: f64) -> Option<Rect> {
    if hwnd_raw == 0 {
        return None;
    }
    let hwnd = HWND(hwnd_raw as *mut c_void);
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };

    let mut client = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut client) }.is_ok() {
        let mut top_left = POINT {
            x: client.left,
            y: client.top,
        };
        if unsafe { ClientToScreen(hwnd, &mut top_left) }.as_bool() {
            let w = (client.right - client.left) as f64;
            let h = (client.bottom - client.top) as f64;
            if w > 4.0 && h > 4.0 {
                return Some(Rect::new(
                    f64::from(top_left.x) / scale,
                    f64::from(top_left.y) / scale,
                    w / scale,
                    h / scale,
                ));
            }
        }
    }

    let mut win_rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut win_rect) }.is_ok() {
        let w = (win_rect.right - win_rect.left) as f64;
        let h = (win_rect.bottom - win_rect.top) as f64;
        if w > 4.0 && h > 4.0 {
            return Some(Rect::new(
                f64::from(win_rect.left) / scale,
                f64::from(win_rect.top) / scale,
                w / scale,
                h / scale,
            ));
        }
    }

    None
}

fn resolve_field_rect(element: &UIElement, window: isize, scale: f64) -> Option<Rect> {
    let direct = element
        .get_bounding_rectangle()
        .ok()
        .and_then(|bounds| rect_from_uia_bounds(bounds, scale));
    if let Some(rect) = direct {
        return Some(rect);
    }

    if let Ok(pattern) = element.get_pattern::<UITextPattern>() {
        if let Ok(visible_ranges) = pattern.get_visible_ranges() {
            let mut all_rects = Vec::new();
            for range in visible_ranges {
                if let Ok(rects) = bounding_rectangles_for_text_range(&range) {
                    all_rects.extend(rects);
                }
            }
            if let Some(rect) = union_raw_rects(&all_rects, scale) {
                return Some(rect);
            }
        }

        if let Ok(doc_range) = pattern.get_document_range() {
            if let Ok(rects) = bounding_rectangles_for_text_range(&doc_range)
                && let Some(rect) = union_raw_rects(&rects, scale)
            {
                return Some(rect);
            }
            if let Ok(enclosing) = doc_range.get_enclosing_element()
                && let Ok(bounds) = enclosing.get_bounding_rectangle()
                && let Some(rect) = rect_from_uia_bounds(bounds, scale)
            {
                return Some(rect);
            }
        }
    }

    let fallback = element
        .get_native_window_handle()
        .ok()
        .and_then(|handle| {
            let native_hwnd: HWND = handle.into();
            win32_hwnd_logical_rect(native_hwnd.0 as isize, scale)
        })
        .or_else(|| gui_thread_focus_hwnd(window).and_then(|h| win32_hwnd_logical_rect(h, scale)))
        .or_else(|| win32_hwnd_logical_rect(window, scale));

    match (fallback, window_monitor_logical_bounds(window, scale)) {
        (Some(rect), Some(monitor)) => Some(clamp_rect_within_monitor(rect, monitor)),
        (Some(rect), None) => Some(rect),
        (None, Some(monitor)) => Some(monitor),
        (None, None) => None,
    }
}

fn rect_from_uia_bounds(bounds: uiautomation::types::Rect, scale: f64) -> Option<Rect> {
    let w = f64::from(bounds.get_width());
    let h = f64::from(bounds.get_height());
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let scale = if scale > 0.0 { scale } else { 1.0 };
    Some(Rect::new(
        f64::from(bounds.get_left()) / scale,
        f64::from(bounds.get_top()) / scale,
        w / scale,
        h / scale,
    ))
}

fn selection_snapshot_for_element(element: &UIElement, scale: f64) -> Option<SelectionSnapshot> {
    let pattern: UITextPattern = element.get_pattern().ok()?;
    let selections = pattern.get_selection().ok()?;
    let sel_range = selections.into_iter().next()?;
    let raw_selected = sel_range.get_text(-1).ok()?;
    let selected_text = normalize_windows_newlines(&raw_selected);
    if selected_text.is_empty() {
        return None;
    }

    let (char_start, utf16_start) = pattern
        .get_document_range()
        .ok()
        .and_then(|prefix| {
            prefix
                .move_endpoint_by_range(
                    TextPatternRangeEndpoint::End,
                    &sel_range,
                    TextPatternRangeEndpoint::Start,
                )
                .ok()?;
            let raw_before = prefix.get_text(-1).ok()?;
            let before = normalize_windows_newlines(&raw_before);
            let c_start = before.chars().count();
            let u_start = isize::try_from(before.encode_utf16().count()).ok()?;
            Some((c_start, u_start))
        })
        .unwrap_or((0, -1));

    let char_len = selected_text.chars().count();
    let utf16_len = isize::try_from(selected_text.encode_utf16().count()).unwrap_or(-1);
    let (utf16_start, utf16_len) = if utf16_start >= 0 && utf16_len >= 0 {
        (utf16_start, utf16_len)
    } else {
        (-1, -1)
    };

    let scale = if scale > 0.0 { scale } else { 1.0 };
    let rect = bounding_rectangles_for_text_range(&sel_range)
        .ok()
        .and_then(|rects| rects.into_iter().next())
        .map(|(x, y, w, h)| Rect::new(x / scale, y / scale, w / scale, h / scale));

    Some(SelectionSnapshot {
        text: selected_text,
        char_start,
        char_end: char_start + char_len,
        utf16_start,
        utf16_len,
        rect,
    })
}

fn token_elevation_is_elevated(is_elevated_flag: u32) -> bool {
    is_elevated_flag != 0
}

fn is_process_elevated(pid: u32) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    if pid == 0 {
        return false;
    }
    let Ok(proc_handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
    else {
        return false;
    };
    let mut token_handle = windows::Win32::Foundation::HANDLE::default();
    let token_ok = unsafe { OpenProcessToken(proc_handle, TOKEN_QUERY, &mut token_handle) }.is_ok();
    let mut elevated = false;
    if token_ok {
        let mut elevation = TOKEN_ELEVATION::default();
        let mut return_len = 0u32;
        if unsafe {
            GetTokenInformation(
                token_handle,
                TokenElevation,
                Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
                u32::try_from(size_of::<TOKEN_ELEVATION>()).unwrap_or(4),
                &mut return_len,
            )
        }
        .is_ok()
        {
            elevated = token_elevation_is_elevated(elevation.TokenIsElevated);
        }
        let _ = unsafe { CloseHandle(token_handle) };
    }
    let _ = unsafe { CloseHandle(proc_handle) };
    elevated
}

fn get_field_snapshot_job(automation: &UIAutomation, args: Vec<JobArgument>) -> JobResult {
    let Some(JobArgument::Window(window)) = args.first() else {
        return JobResult::Err;
    };
    let max_chars = match args.get(1) {
        Some(JobArgument::MaxChars(limit)) => *limit,
        _ => -1,
    };

    let pid = window_pid(*window);
    if is_process_elevated(pid) {
        return JobResult::Field(FieldSnapshotOutcome::None);
    }

    let element = match find_focused_text_element(automation, *window, None) {
        ElementLookup::Found(element) => element,
        ElementLookup::Sensitive => return JobResult::Field(FieldSnapshotOutcome::Sensitive),
        ElementLookup::NotFound => return JobResult::Field(FieldSnapshotOutcome::None),
    };

    let Ok(text) = read_element_text_bounded(&element, max_chars) else {
        return JobResult::Field(FieldSnapshotOutcome::None);
    };
    if max_chars > 0 && text.len() > super::MAX_AUTO_LINT_BYTES {
        return JobResult::Field(FieldSnapshotOutcome::None);
    }

    let scale = window_scale_for_hwnd(*window);
    let field_rect = resolve_field_rect(&element, *window, scale);
    let selection = selection_snapshot_for_element(&element, scale);
    let pid = i32::try_from(window_pid(*window)).unwrap_or(0);
    let readonly_signals = inspect_readonly_signals(&element, *window);
    let is_readonly = classify_element_readonly(readonly_signals);
    let supports_text_pattern = readonly_signals.has_text_pattern;
    let is_document_control = readonly_signals.is_document_control;
    let is_word_document = readonly_signals.is_word_document;

    if elocutio_desktop::elo_overlay::windows_debug_enabled() {
        eprintln!(
            "[elo-win-debug] field_snapshot: ctrl={:?} readonly={} val_ro={:?} txt_ro={:?} caret={:?} kbd={} text_len={} field_rect={:?} has_sel={}",
            element.get_control_type().ok(),
            is_readonly,
            readonly_signals.value_pattern_readonly,
            readonly_signals.text_range_readonly,
            readonly_signals.has_active_caret,
            readonly_signals.has_keyboard_focus,
            text.len(),
            field_rect,
            selection.is_some(),
        );
    }

    JobResult::Field(FieldSnapshotOutcome::Found(FieldSnapshot {
        window: *window,
        pid,
        text,
        field_rect,
        selection,
        is_readonly,
        supports_text_pattern,
        is_document_control,
        is_word_document,
    }))
}

/// Outcome of inspecting live field text right after `UIValuePattern::set_value(new_text)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostSetValueCheck {
    /// Read-back matches `new_text` (allowing newline/NBSP/trailing-doc-break normalization).
    Applied,
    /// `SetValue` left `expected_before` untouched; falling back to select + paste is safe.
    UnchangedFallbackSafe,
    /// `SetValue` already mutated the field away from `expected_before`, so falling back to
    /// `Ctrl+V` must be aborted to avoid inserting duplicate text at the caret.
    MutatedMismatchAbort,
}

/// Classifies `actual` read back after `UIValuePattern::set_value(new_text)`.
pub fn classify_post_set_value_text(
    expected_before: Option<&str>,
    new_text: &str,
    actual: &str,
) -> PostSetValueCheck {
    if texts_match_for_write_readback(new_text, actual) {
        return PostSetValueCheck::Applied;
    }
    if let Some(before) = expected_before
        && texts_match_for_write_readback(before, actual)
    {
        return PostSetValueCheck::UnchangedFallbackSafe;
    }
    PostSetValueCheck::MutatedMismatchAbort
}

/// Returns `true` only when UIA reports a non-empty selection matching `expected_original`.
/// Empty/collapsed carets return `false` so replacement paste never appends beside existing text.
pub fn selection_matches_expected_for_paste(
    active_selection: Option<&str>,
    expected_original: &str,
) -> bool {
    let Some(selected) = active_selection.filter(|s| !s.is_empty()) else {
        return false;
    };
    !expected_original.is_empty() && texts_match_normalized(expected_original, selected)
}

fn verify_active_selection_job(
    automation: &UIAutomation,
    mut arguments: Vec<JobArgument>,
) -> JobResult {
    let Some(JobArgument::ActiveSelectionCheck(request)) = arguments.pop() else {
        return JobResult::Err;
    };
    if !arguments.is_empty() {
        return JobResult::Err;
    }

    let ElementLookup::Found(element) = find_focused_text_element(automation, request.window, None)
    else {
        return JobResult::SelectionVerified(false);
    };
    let Ok(pattern) = element.get_pattern::<UITextPattern>() else {
        return JobResult::SelectionVerified(false);
    };
    let selected = pattern
        .get_selection()
        .ok()
        .and_then(|ranges| ranges.into_iter().next())
        .and_then(|range| range.get_text(-1).ok());
    let ok = selection_matches_expected_for_paste(selected.as_deref(), &request.expected_original);
    if !ok && elocutio_desktop::elo_overlay::windows_debug_enabled() {
        eprintln!(
            "[elo-win-debug] verify_active_selection ABORT: active_sel={:?} expected={:?}",
            selected, request.expected_original
        );
    }
    JobResult::SelectionVerified(ok)
}

fn set_value_job(automation: &UIAutomation, mut arguments: Vec<JobArgument>) -> JobResult {
    let Some(JobArgument::ValueWrite(request)) = arguments.pop() else {
        return JobResult::Err;
    };
    if !arguments.is_empty() {
        return JobResult::Err;
    }

    let element = match find_focused_text_element(automation, request.window, None) {
        ElementLookup::Found(element) => element,
        ElementLookup::Sensitive => return JobResult::ValueWrite(ValueWriteOutcome::Sensitive),
        ElementLookup::NotFound => {
            return JobResult::ValueWrite(ValueWriteOutcome::FallbackNeeded);
        }
    };

    if let Some(expected_before) = request.expected_before.as_deref() {
        let Ok(current) = read_element_text(&element) else {
            return JobResult::ValueWrite(ValueWriteOutcome::FallbackNeeded);
        };
        if !texts_match_for_write_readback(expected_before, &current) {
            return JobResult::ValueWrite(ValueWriteOutcome::StaleText);
        }
    }

    let Ok(value_pattern) = element.get_pattern::<UIValuePattern>() else {
        return JobResult::ValueWrite(ValueWriteOutcome::FallbackNeeded);
    };
    if value_pattern.is_readonly() == Ok(true) || element.is_enabled() == Ok(false) {
        return JobResult::ValueWrite(ValueWriteOutcome::FallbackNeeded);
    }

    if value_pattern.set_value(&request.new_text).is_err() {
        return JobResult::ValueWrite(ValueWriteOutcome::FallbackNeeded);
    }

    let mut last_actual: Option<String> = None;
    for attempt in 0..8 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(25));
        }
        if let Ok(actual) = read_element_text(&element) {
            if texts_match_for_write_readback(&request.new_text, &actual) {
                return JobResult::ValueWrite(ValueWriteOutcome::Applied);
            }
            last_actual = Some(actual);
        }
    }

    match last_actual.as_deref() {
        Some(actual) => match classify_post_set_value_text(
            request.expected_before.as_deref(),
            &request.new_text,
            actual,
        ) {
            PostSetValueCheck::Applied => JobResult::ValueWrite(ValueWriteOutcome::Applied),
            PostSetValueCheck::UnchangedFallbackSafe => {
                JobResult::ValueWrite(ValueWriteOutcome::FallbackNeeded)
            }
            PostSetValueCheck::MutatedMismatchAbort => {
                if elocutio_desktop::elo_overlay::windows_debug_enabled() {
                    eprintln!(
                        "[elo-win-debug] set_value_job ABORT fallback: field mutated to len={} (no match with new_text len={})",
                        actual.len(),
                        request.new_text.len()
                    );
                }
                JobResult::ValueWrite(ValueWriteOutcome::StaleText)
            }
        },
        None => JobResult::ValueWrite(ValueWriteOutcome::StaleText),
    }
}

fn move_range_to_span(pattern: &UITextPattern, start: usize, len: usize) -> Result<UITextRange> {
    let start_i32 = i32::try_from(start)
        .map_err(|_| Error::new(uiautomation::errors::ERR_INVALID_ARG, "start overflow"))?;
    let len_i32 = i32::try_from(len)
        .map_err(|_| Error::new(uiautomation::errors::ERR_INVALID_ARG, "len overflow"))?;

    let range = pattern.get_document_range()?;
    range.move_endpoint_by_range(
        TextPatternRangeEndpoint::End,
        &range,
        TextPatternRangeEndpoint::Start,
    )?;
    range.move_endpoint_by_unit(
        TextPatternRangeEndpoint::Start,
        TextUnit::Character,
        start_i32,
    )?;
    range.move_endpoint_by_range(
        TextPatternRangeEndpoint::End,
        &range,
        TextPatternRangeEndpoint::Start,
    )?;
    range.move_endpoint_by_unit(TextPatternRangeEndpoint::End, TextUnit::Character, len_i32)?;
    Ok(range)
}

fn select_span_job(automation: &UIAutomation, mut arguments: Vec<JobArgument>) -> JobResult {
    let Some(JobArgument::SpanSelect(request)) = arguments.pop() else {
        return JobResult::Err;
    };
    if !arguments.is_empty() {
        return JobResult::Err;
    }

    let element =
        match find_focused_text_element(automation, request.window, Some(&request.expected_live)) {
            ElementLookup::Found(element) => element,
            ElementLookup::Sensitive => return JobResult::SpanSelect(SpanSelectOutcome::Sensitive),
            ElementLookup::NotFound => {
                if elocutio_desktop::elo_overlay::windows_debug_enabled() {
                    eprintln!(
                        "[elo-win-debug] select_span: target element not found for hwnd={}",
                        request.window
                    );
                }
                return JobResult::SpanSelect(SpanSelectOutcome::Unsupported);
            }
        };

    let Ok(pattern) = element.get_pattern::<UITextPattern>() else {
        return JobResult::SpanSelect(SpanSelectOutcome::Unsupported);
    };

    match locate_verified_range_for_span(
        &pattern,
        &request.expected_live,
        &request.expected_original,
        request.char_start,
        request.char_len,
    ) {
        Ok((range, match_kind)) => match range.select() {
            Ok(()) => {
                if elocutio_desktop::elo_overlay::windows_debug_enabled() {
                    eprintln!(
                        "[elo-win-debug] select_span: Selected via {match_kind} expected={:?}",
                        request.expected_original
                    );
                }
                JobResult::SpanSelect(SpanSelectOutcome::Selected)
            }
            Err(error) => {
                if elocutio_desktop::elo_overlay::windows_debug_enabled() {
                    eprintln!(
                        "[elo-win-debug] select_span: range.select() failed ({match_kind}): {error}"
                    );
                }
                JobResult::SpanSelect(SpanSelectOutcome::Mismatch)
            }
        },
        Err(observed) => {
            if elocutio_desktop::elo_overlay::windows_debug_enabled() {
                eprintln!(
                    "[elo-win-debug] select_span: MISMATCH ABORT span=({},{}) expected={:?} observed={:?}",
                    request.char_start, request.char_len, request.expected_original, observed
                );
            }
            JobResult::SpanSelect(SpanSelectOutcome::Mismatch)
        }
    }
}

struct OwnedSafeArray(*mut SAFEARRAY);

impl Drop for OwnedSafeArray {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = SafeArrayDestroy(self.0);
            }
        }
    }
}

fn bounding_rectangles_for_text_range(range: &UITextRange) -> Result<Vec<(f64, f64, f64, f64)>> {
    let raw: &IUIAutomationTextRange = range.as_ref();
    let array = OwnedSafeArray(unsafe { raw.GetBoundingRectangles()? });

    if array.0.is_null() {
        return Ok(Vec::new());
    }

    let dim = unsafe { SafeArrayGetDim(array.0) };
    if dim != 1 {
        return Err(Error::new(
            uiautomation::errors::ERR_FORMAT,
            "bounding rectangles SAFEARRAY is not one-dimensional",
        ));
    }

    let elem_size = unsafe { SafeArrayGetElemsize(array.0) };
    if elem_size as usize != size_of::<f64>() {
        return Err(Error::new(
            uiautomation::errors::ERR_FORMAT,
            "bounding rectangles SAFEARRAY does not contain f64-sized elements",
        ));
    }

    let lower = unsafe { SafeArrayGetLBound(array.0, 1)? };
    let upper = unsafe { SafeArrayGetUBound(array.0, 1)? };
    if upper < lower {
        return Ok(Vec::new());
    }

    let count = usize::try_from(i64::from(upper) - i64::from(lower) + 1)
        .map_err(|_| Error::new(uiautomation::errors::ERR_FORMAT, "SAFEARRAY is too large"))?;
    if count % 4 != 0 {
        return Err(Error::new(
            uiautomation::errors::ERR_FORMAT,
            "bounding rectangles SAFEARRAY length is not divisible by four",
        ));
    }

    let mut result = Vec::with_capacity(count / 4);
    for rect in 0..count / 4 {
        let mut values = [0.0_f64; 4];
        for (component, value) in values.iter_mut().enumerate() {
            let offset = rect
                .checked_mul(4)
                .and_then(|n| n.checked_add(component))
                .ok_or_else(|| {
                    Error::new(uiautomation::errors::ERR_FORMAT, "SAFEARRAY index overflow")
                })?;

            let index = i64::from(lower)
                .checked_add(i64::try_from(offset).map_err(|_| {
                    Error::new(uiautomation::errors::ERR_FORMAT, "SAFEARRAY index overflow")
                })?)
                .and_then(|n| i32::try_from(n).ok())
                .ok_or_else(|| {
                    Error::new(uiautomation::errors::ERR_FORMAT, "SAFEARRAY index overflow")
                })?;

            unsafe {
                SafeArrayGetElement(array.0, &index, value as *mut f64 as *mut c_void)?;
            }
        }
        if values.iter().all(|v| v.is_finite()) && values[2] > 0.0 && values[3] > 0.0 {
            result.push((values[0], values[1], values[2], values[3]));
        }
    }

    Ok(result)
}

/// Converts a Rust `char` `(start, len)` span into UIA `TextUnit::Character` `(start, len)`
/// counts:
/// - When `crlf_as_single_unit` is `false` (Word `\r`-only documents and UTF-16 `ITextRangeProvider`s),
///   each scalar contributes `char::len_utf16()` units so `\r` and Word control characters map 1:1
///   while non-BMP emoji count as 2 units.
/// - When `crlf_as_single_unit` is `true` (`\r\n` Edit / RichEdit providers), `\r\n` counts as 1 unit.
pub fn uia_text_unit_span(
    text: &str,
    char_start: usize,
    char_len: usize,
    crlf_as_single_unit: bool,
) -> (usize, usize) {
    let chars: Vec<char> = text.chars().collect();
    let capped_start = char_start.min(chars.len());
    let capped_end = (capped_start + char_len).min(chars.len());

    let count_range = |from: usize, to: usize| -> usize {
        let mut units = 0usize;
        let mut i = from;
        while i < to {
            if crlf_as_single_unit && i + 1 < to && chars[i] == '\r' && chars[i + 1] == '\n' {
                units += 1;
                i += 2;
            } else {
                units += chars[i].len_utf16();
                i += 1;
            }
        }
        units
    };

    (
        count_range(0, capped_start),
        count_range(capped_start, capped_end),
    )
}

/// Convenience alias retaining CRLF-collapsed UIA `TextUnit::Character` offset math.
#[allow(dead_code)]
pub fn uia_char_span_for_crlf(text: &str, char_start: usize, char_len: usize) -> (usize, usize) {
    uia_text_unit_span(text, char_start, char_len, true)
}

/// Converts a normalized-`\n` `(char_start, char_len)` span into UIA units for providers that
/// store `\r\n` internally and count `\r\n` as two `TextUnit::Character` steps.
pub fn uia_lf_doubled_unit_span(
    normalized_text: &str,
    char_start: usize,
    char_len: usize,
) -> (usize, usize) {
    let chars: Vec<char> = normalized_text.chars().collect();
    let capped_start = char_start.min(chars.len());
    let capped_end = (capped_start + char_len).min(chars.len());
    let count_range = |from: usize, to: usize| -> usize {
        chars[from..to]
            .iter()
            .map(|&ch| if ch == '\n' { 2 } else { ch.len_utf16() })
            .sum()
    };
    (
        count_range(0, capped_start),
        count_range(capped_start, capped_end),
    )
}

/// Result of verifying or locally re-anchoring a target slice inside a bounded UIA text window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalReanchorOutcome {
    Matched { unit_start: usize, unit_len: usize },
    Ambiguous,
    NotFound,
}

/// Searches `window_raw_text` for `expected_slice` (after normalizing line breaks) and converts the
/// closest unique match near `expected_rel_char_start` back into `window_raw_text` UIA units.
pub fn find_local_reanchor_in_window(
    window_raw_text: &str,
    expected_slice: &str,
    expected_rel_char_start: usize,
    crlf_as_single_unit: bool,
) -> LocalReanchorOutcome {
    let norm_expected = normalize_windows_newlines(expected_slice);
    if norm_expected.is_empty() {
        return LocalReanchorOutcome::NotFound;
    }

    let raw_chars: Vec<char> = window_raw_text.chars().collect();
    let mut norm_window = String::with_capacity(window_raw_text.len());
    let mut norm_to_raw_char = Vec::with_capacity(raw_chars.len() + 1);
    let mut ri = 0usize;
    while ri < raw_chars.len() {
        norm_to_raw_char.push(ri);
        if raw_chars[ri] == '\r' && raw_chars.get(ri + 1) == Some(&'\n') {
            norm_window.push('\n');
            ri += 2;
        } else if raw_chars[ri] == '\r' {
            norm_window.push('\n');
            ri += 1;
        } else {
            norm_window.push(raw_chars[ri]);
            ri += 1;
        }
    }
    norm_to_raw_char.push(raw_chars.len());

    let expected_norm_chars = norm_expected.chars().count();
    let mut candidates: Vec<(usize, usize, usize)> = Vec::new();
    for (byte_start, _) in norm_window.match_indices(&norm_expected) {
        let norm_cs = norm_window[..byte_start].chars().count();
        let norm_ce = norm_cs + expected_norm_chars;
        let (Some(&raw_cs), Some(&raw_ce)) =
            (norm_to_raw_char.get(norm_cs), norm_to_raw_char.get(norm_ce))
        else {
            continue;
        };
        let (unit_start, unit_len) = uia_text_unit_span(
            window_raw_text,
            raw_cs,
            raw_ce.saturating_sub(raw_cs),
            crlf_as_single_unit,
        );
        candidates.push((
            norm_cs.abs_diff(expected_rel_char_start),
            unit_start,
            unit_len,
        ));
    }

    match candidates.len() {
        0 => LocalReanchorOutcome::NotFound,
        1 => LocalReanchorOutcome::Matched {
            unit_start: candidates[0].1,
            unit_len: candidates[0].2,
        },
        _ => {
            candidates.sort_by_key(|c| c.0);
            if candidates[0].0 < candidates[1].0 {
                LocalReanchorOutcome::Matched {
                    unit_start: candidates[0].1,
                    unit_len: candidates[0].2,
                }
            } else {
                LocalReanchorOutcome::Ambiguous
            }
        }
    }
}

fn verify_text_range_matches(
    range: &UITextRange,
    expected_slice: &str,
) -> std::result::Result<(), Option<String>> {
    if expected_slice.is_empty() {
        return Ok(());
    }
    let Ok(raw_actual) = range.get_text(-1) else {
        return Err(None);
    };
    let norm_expected = normalize_windows_newlines(expected_slice);
    let norm_actual = normalize_windows_newlines(&raw_actual);
    if !norm_expected.contains('\n') && norm_actual.contains('\n') {
        return Err(Some(norm_actual));
    }
    if norm_expected == norm_actual {
        Ok(())
    } else {
        Err(Some(norm_actual))
    }
}

fn window_has_unique_match(window_text: &str, expected_slice: &str) -> bool {
    let norm_expected = normalize_windows_newlines(expected_slice);
    if norm_expected.is_empty() {
        return false;
    }
    let norm_window = normalize_windows_newlines(window_text);
    norm_window.matches(&norm_expected).count() == 1
}

fn locate_verified_range_for_span(
    pattern: &UITextPattern,
    expected_text: &str,
    expected_slice: &str,
    char_start: usize,
    char_len: usize,
) -> std::result::Result<(UITextRange, &'static str), Option<String>> {
    let utf16_units = uia_text_unit_span(expected_text, char_start, char_len, false);
    let lf_doubled_units = uia_lf_doubled_unit_span(expected_text, char_start, char_len);

    let mut candidates = Vec::with_capacity(3);
    candidates.push((utf16_units, "direct-utf16"));
    if (char_start, char_len) != utf16_units {
        candidates.push(((char_start, char_len), "direct-chars"));
    }
    if !candidates.iter().any(|(pair, _)| *pair == lf_doubled_units) {
        candidates.push((lf_doubled_units, "direct-crlf"));
    }

    let mut last_observed: Option<String> = None;
    for &((s, l), label) in &candidates {
        if let Ok(range) = move_range_to_span(pattern, s, l) {
            match verify_text_range_matches(&range, expected_slice) {
                Ok(()) => return Ok((range, label)),
                Err(obs) if last_observed.is_none() => last_observed = obs,
                Err(_) => {}
            }
        }
    }

    if !expected_slice.is_empty() {
        // Bounded +-64 local window handles Word documents whose internal hyperlinks, field codes,
        // or numbering shift DocumentRange TextUnit::Character offsets slightly.
        let (base_start, base_len) = utf16_units;
        let window_start = base_start.saturating_sub(64);
        let rel_expected = base_start - window_start;
        let window_len = rel_expected + base_len + 128;

        if let Ok(window_range) = move_range_to_span(pattern, window_start, window_len) {
            let mut window_reanchor_ambiguous = false;
            let mut window_text_unique = None;
            if let Ok(window_raw) = window_range.get_text(-1) {
                window_text_unique = Some(window_has_unique_match(&window_raw, expected_slice));
                for crlf_as_single_unit in [false, true] {
                    match find_local_reanchor_in_window(
                        &window_raw,
                        expected_slice,
                        rel_expected,
                        crlf_as_single_unit,
                    ) {
                        LocalReanchorOutcome::Matched {
                            unit_start,
                            unit_len,
                        } => {
                            if let Ok(reanchored) =
                                move_range_to_span(pattern, window_start + unit_start, unit_len)
                            {
                                match verify_text_range_matches(&reanchored, expected_slice) {
                                    Ok(()) => return Ok((reanchored, "window-reanchor")),
                                    Err(obs) => last_observed = obs,
                                }
                            }
                        }
                        LocalReanchorOutcome::Ambiguous => {
                            window_reanchor_ambiguous = true;
                        }
                        LocalReanchorOutcome::NotFound => {}
                    }
                }
            }

            if !window_reanchor_ambiguous && window_text_unique.unwrap_or(false) {
                let cr_query = normalize_windows_newlines(expected_slice).replace('\n', "\r");
                for query in [expected_slice, cr_query.as_str()] {
                    if !query.is_empty()
                        && let Ok(found_range) = window_range.find_text(query, false, false)
                        && verify_text_range_matches(&found_range, expected_slice).is_ok()
                    {
                        return Ok((found_range, "window-find-text"));
                    }
                }
            }
        }

        let norm_expected = normalize_windows_newlines(expected_slice);
        let norm_doc = normalize_windows_newlines(expected_text);
        if norm_expected.chars().count() >= 2
            && norm_doc.matches(&norm_expected).count() == 1
            && let Ok(doc_range) = pattern.get_document_range()
        {
            let cr_query = norm_expected.replace('\n', "\r");
            for query in [expected_slice, cr_query.as_str()] {
                if !query.is_empty()
                    && let Ok(found_range) = doc_range.find_text(query, false, false)
                    && verify_text_range_matches(&found_range, expected_slice).is_ok()
                {
                    return Ok((found_range, "doc-unique-find-text"));
                }
            }
        }
    }

    Err(last_observed)
}

fn bounding_rectangles_for_span(
    element: &UIElement,
    expected_text: &str,
    start: i32,
    len: i32,
) -> Result<Vec<(f64, f64, f64, f64)>> {
    if start < 0 || len < 0 {
        return Err(Error::new(
            uiautomation::errors::ERR_INVALID_ARG,
            "start and len must be non-negative",
        ));
    }

    let start_usize = start as usize;
    let len_usize = len as usize;
    let pattern: UITextPattern = element.get_pattern()?;
    let expected_chars: Vec<char> = expected_text.chars().collect();
    let expected_slice: String = expected_chars
        .get(start_usize..start_usize.saturating_add(len_usize))
        .map(|slice| slice.iter().collect())
        .unwrap_or_default();

    let Ok((range, _)) = locate_verified_range_for_span(
        &pattern,
        expected_text,
        &expected_slice,
        start_usize,
        len_usize,
    ) else {
        return Ok(Vec::new());
    };
    bounding_rectangles_for_text_range(&range)
}

fn get_bounding_rect_job(automation: &UIAutomation, arguments: Vec<JobArgument>) -> JobResult {
    let Some(JobArgument::Window(window)) = arguments.first() else {
        return JobResult::Err;
    };
    let Some(JobArgument::Text(expected_text)) = arguments.get(1) else {
        return JobResult::Err;
    };
    let ElementLookup::Found(text_element) =
        find_focused_text_element(automation, *window, Some(expected_text))
    else {
        if elocutio_desktop::elo_overlay::windows_debug_enabled() {
            eprintln!("[elo-win-debug] get_bounding_rect_job: focused text element not found");
        }
        return JobResult::Err;
    };

    let effective_monitor_scale = window_scale_for_hwnd(*window);
    let mut rects = Vec::with_capacity(arguments.len().saturating_sub(2));

    for arg in arguments.iter().skip(2) {
        let JobArgument::Span(span) = arg else {
            return JobResult::Err;
        };

        let Ok(start) = i32::try_from(span.start) else {
            rects.push(Vec::new());
            continue;
        };
        let Ok(len) = i32::try_from(span.len()) else {
            rects.push(Vec::new());
            continue;
        };

        let found_rects = match bounding_rectangles_for_span(
            &text_element,
            expected_text,
            start,
            len,
        ) {
            Ok(found_rects) => found_rects,
            Err(error) => {
                if elocutio_desktop::elo_overlay::windows_debug_enabled() {
                    eprintln!(
                        "[elo-win-debug] bounding_rectangles_for_span({start}, {len}) failed: {error}"
                    );
                }
                rects.push(Vec::new());
                continue;
            }
        };

        rects.push(
            found_rects
                .iter()
                .map(|(x, y, w, h)| {
                    Rect::new(
                        *x / effective_monitor_scale,
                        *y / effective_monitor_scale,
                        *w / effective_monitor_scale,
                        *h / effective_monitor_scale,
                    )
                })
                .collect(),
        );
    }

    JobResult::GroupedRects(rects)
}

fn focused_window() -> Option<(isize, u32)> {
    let hwnd: HWND = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        return None;
    }

    let mut process_id = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut process_id));
    }

    Some((hwnd.0 as isize, process_id))
}

#[cfg(test)]
mod tests {
    use super::{
        LocalReanchorOutcome, PostSetValueCheck, ReadonlySignals, WorkerFailure,
        clamp_rect_within_monitor, classify_element_readonly, classify_post_set_value_text,
        find_local_reanchor_in_window, run_channel_job_with_timeout,
        selection_matches_expected_for_paste, should_refuse_sensitive_input,
        token_elevation_is_elevated, uia_char_span_for_crlf, uia_lf_doubled_unit_span,
        uia_text_unit_span, union_raw_rects, window_has_unique_match,
    };
    use elocutio_desktop::os_broker::normalize_windows_newlines;
    use elocutio_desktop::rect::Rect;
    use std::sync::mpsc::sync_channel;
    use std::time::Duration;

    #[test]
    fn refuses_uia_is_password_and_win32_edit_password() {
        assert!(should_refuse_sensitive_input(true, false));
        assert!(should_refuse_sensitive_input(false, true));
        assert!(should_refuse_sensitive_input(true, true));
        assert!(!should_refuse_sensitive_input(false, false));
    }

    #[test]
    fn adjusts_crlf_and_word_cr_only_char_offsets_for_uia_text_units() {
        let crlf_text = "Hello\r\nWorld teh";
        let start = crlf_text.find("teh").expect("substring present");
        assert_eq!(uia_char_span_for_crlf(crlf_text, start, 3), (start - 1, 3));

        // Microsoft Word uses \r-only paragraph breaks and occasional control characters
        // (e.g. \u{0007} cell marker) plus non-BMP emoji (2 UTF-16 units).
        let word_text = "First\r\u{0007}😀 teh\r";
        let char_start = word_text[..word_text.find("teh").expect("substring present")]
            .chars()
            .count();
        assert_eq!(
            uia_text_unit_span(word_text, char_start, 3, false),
            (char_start + 1, 3)
        );
        assert_eq!(
            uia_text_unit_span(word_text, char_start, 3, true),
            (char_start + 1, 3)
        );
    }

    #[test]
    fn union_raw_rects_and_monitor_clamping_handle_degenerate_inputs() {
        assert!(union_raw_rects(&[(10.0, 20.0, 0.0, 10.0)], 1.0).is_none());
        assert_eq!(
            union_raw_rects(
                &[(100.0, 200.0, 300.0, 40.0), (50.0, 220.0, 100.0, 80.0)],
                2.0
            ),
            Some(Rect::new(25.0, 100.0, 175.0, 50.0))
        );
        let mon = Rect::new(0.0, 0.0, 1920.0, 1080.0);
        let oversized = Rect::new(-8.0, -8.0, 1936.0, 1096.0);
        assert_eq!(clamp_rect_within_monitor(oversized, mon), mon);
    }

    #[test]
    fn document_readonly_classification_allows_editable_word_and_blocks_static_views() {
        let base_word = ReadonlySignals {
            is_enabled: true,
            is_document_control: true,
            is_word_document: true,
            value_pattern_readonly: Some(true),
            has_text_pattern: true,
            text_range_readonly: None,
            has_active_caret: Some(false),
            has_keyboard_focus: false,
        };

        // Editable Word document where UIA TextPattern explicitly reports writable, or active
        // caret, or focused _WwG canvas despite ValuePattern.IsReadOnly == true.
        assert!(!classify_element_readonly(ReadonlySignals {
            text_range_readonly: Some(false),
            ..base_word
        }));
        assert!(!classify_element_readonly(ReadonlySignals {
            has_active_caret: Some(true),
            ..base_word
        }));
        assert!(!classify_element_readonly(ReadonlySignals {
            has_keyboard_focus: true,
            ..base_word
        }));

        // Truly read-only / Protected View Word document or disabled Document stays read-only.
        assert!(classify_element_readonly(ReadonlySignals {
            text_range_readonly: Some(true),
            has_active_caret: Some(true),
            has_keyboard_focus: true,
            ..base_word
        }));
        assert!(classify_element_readonly(base_word));
        assert!(classify_element_readonly(ReadonlySignals {
            is_enabled: false,
            text_range_readonly: Some(false),
            ..base_word
        }));

        // Static browser/WebView2 Document (e.g. Gemini.exe) stays read-only unless writable or active caret.
        let static_webview = ReadonlySignals {
            is_enabled: true,
            is_document_control: true,
            is_word_document: false,
            value_pattern_readonly: Some(true),
            has_text_pattern: true,
            text_range_readonly: None,
            has_active_caret: Some(false),
            has_keyboard_focus: true,
        };
        assert!(classify_element_readonly(static_webview));
        assert!(classify_element_readonly(ReadonlySignals {
            value_pattern_readonly: None,
            ..static_webview
        }));

        // Standard Edit controls still honor ValuePattern.IsReadOnly directly.
        assert!(!classify_element_readonly(ReadonlySignals {
            is_enabled: true,
            is_document_control: false,
            value_pattern_readonly: Some(false),
            ..Default::default()
        }));
        assert!(classify_element_readonly(ReadonlySignals {
            is_enabled: true,
            is_document_control: false,
            value_pattern_readonly: Some(true),
            ..Default::default()
        }));
    }

    #[test]
    fn normalized_word_offsets_map_cleanly_to_raw_uia_units_and_reanchor_on_drift() {
        let raw_word = "Sincerely,\r\rTheir\u{0007}😀 There are tehre apple.\rSincerely,\r";
        let normalized = normalize_windows_newlines(raw_word);
        assert!(!normalized.contains('\r'));
        assert_eq!(
            normalized,
            "Sincerely,\n\nTheir\u{0007}😀 There are tehre apple.\nSincerely,\n"
        );

        let target = "tehre";
        let char_start = normalized[..normalized.find(target).expect("target present")]
            .chars()
            .count();
        let (word_start, word_len) = uia_text_unit_span(&normalized, char_start, 5, false);
        let raw_chars: Vec<char> = raw_word.chars().collect();
        // Verify raw Word UTF-16 slice at `(word_start, word_len)` decodes back to `"tehre"`.
        let raw_utf16: Vec<u16> = raw_chars
            .iter()
            .collect::<String>()
            .encode_utf16()
            .collect();
        assert_eq!(
            String::from_utf16_lossy(&raw_utf16[word_start..word_start + word_len]),
            "tehre"
        );

        // Normalized-LF -> CRLF-doubled UIA units for uncollapsed CRLF providers.
        let crlf_doubled = uia_lf_doubled_unit_span(&normalized, char_start, 5);
        assert_eq!(crlf_doubled.0, word_start + 2);
        assert_eq!(crlf_doubled.1, 5);

        // Simulate Word offset drift inside a bounded window where extra prefix chars shift
        // `"Their There"` and pick the closest match when `"Sincerely,"` occurs twice.
        let drifted_window =
            "prefix-hyperlink-drift Sincerely,\r\rTheir There are an apple.\rSincerely,";
        let reanchored =
            find_local_reanchor_in_window(drifted_window, "Sincerely,\n\nTheir There", 18, false);
        let expected_start = drifted_window.encode_utf16().count().min(
            drifted_window[..drifted_window.find("Sincerely,\r\rTheir").expect("match")]
                .encode_utf16()
                .count(),
        );
        assert_eq!(
            reanchored,
            LocalReanchorOutcome::Matched {
                unit_start: expected_start,
                unit_len: "Sincerely,\r\rTheir There".encode_utf16().count(),
            }
        );

        // Closest disambiguation picks the second `"Sincerely,"` when expected offset is near the end.
        assert_eq!(
            find_local_reanchor_in_window(drifted_window, "Sincerely,", 60, false),
            LocalReanchorOutcome::Matched {
                unit_start: drifted_window.rfind("Sincerely,").expect("second match"),
                unit_len: "Sincerely,".len(),
            }
        );

        // Exact equidistant tie must abort as Ambiguous, and absent text must abort as NotFound.
        assert_eq!(
            find_local_reanchor_in_window("teh ... teh", "teh", 4, false),
            LocalReanchorOutcome::Ambiguous
        );
        assert_eq!(
            find_local_reanchor_in_window(drifted_window, "missing sentence", 10, false),
            LocalReanchorOutcome::NotFound
        );
    }

    #[test]
    fn prevents_duplicate_writes_and_collapsed_caret_pastes() {
        let before = "woorked on notepad, word and chrome";
        let corrected = "worked on notepad, word, and chrome";

        // ValuePattern success whose read-back includes trailing provider CR/LF or NBSP must
        // count as Applied so we never fall through to Ctrl+V.
        assert_eq!(
            classify_post_set_value_text(
                Some(before),
                corrected,
                "worked\u{00A0}on notepad, word, and chrome\r"
            ),
            PostSetValueCheck::Applied
        );
        // Unchanged field is safe for Ctrl+V fallback.
        assert_eq!(
            classify_post_set_value_text(Some(before), corrected, before),
            PostSetValueCheck::UnchangedFallbackSafe
        );
        // If SetValue already mutated the field differently, abort instead of pasting twice.
        assert_eq!(
            classify_post_set_value_text(Some(before), corrected, "worked on notepad, word, and"),
            PostSetValueCheck::MutatedMismatchAbort
        );

        // Pre-paste selection verification refuses empty, None, or mismatched selections.
        assert!(!selection_matches_expected_for_paste(None, before));
        assert!(!selection_matches_expected_for_paste(Some(""), before));
        assert!(!selection_matches_expected_for_paste(
            Some("unrelated"),
            before
        ));
        assert!(selection_matches_expected_for_paste(
            Some("woorked on notepad,\rword and chrome"),
            "woorked on notepad,\nword and chrome"
        ));
    }

    #[test]
    fn window_unique_match_rejects_repeated_words() {
        assert!(window_has_unique_match("hello teh world", "teh"));
        assert!(!window_has_unique_match("teh cat and teh dog", "teh"));
        assert!(!window_has_unique_match("hello world", "teh"));
    }

    #[test]
    fn worker_job_timeout_abandons_hung_channel_and_recovers_on_new_worker() {
        let (job_tx, job_rx) = sync_channel::<u32>(1);
        let (res_tx, res_rx) = sync_channel::<u32>(1);
        std::thread::spawn(move || {
            while let Ok(val) = job_rx.recv() {
                if val == 1 {
                    std::thread::sleep(Duration::from_millis(80));
                }
                let _ = res_tx.try_send(val + 10);
            }
        });

        let timed_out =
            run_channel_job_with_timeout(&job_tx, &res_rx, 1, Duration::from_millis(15));
        assert_eq!(timed_out, Err(WorkerFailure::TimedOut));

        // Fresh worker channel succeeds immediately after abandoning the hung one.
        let (fresh_job_tx, fresh_job_rx) = sync_channel::<u32>(1);
        let (fresh_res_tx, fresh_res_rx) = sync_channel::<u32>(1);
        std::thread::spawn(move || {
            while let Ok(val) = fresh_job_rx.recv() {
                let _ = fresh_res_tx.try_send(val + 10);
            }
        });
        let ok = run_channel_job_with_timeout(
            &fresh_job_tx,
            &fresh_res_rx,
            2,
            Duration::from_millis(200),
        );
        assert_eq!(ok, Ok(12));
    }

    #[test]
    fn token_elevation_flag_detects_elevated_processes() {
        assert!(!token_elevation_is_elevated(0));
        assert!(token_elevation_is_elevated(1));
    }
}
