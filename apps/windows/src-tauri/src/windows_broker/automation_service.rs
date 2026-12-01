use std::ffi::c_void;
use std::iter::once;
use std::mem::size_of;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::time::Duration;

use crate::windows_broker::get_focused_monitor_scale;
use elocutio_desktop::os_broker::texts_match_normalized;
use elocutio_desktop::rect::Rect;
use harper_core::Span;
use uiautomation::patterns::{UITextPattern, UITextRange, UIValuePattern};
use uiautomation::types::{
    ControlType, Handle, TextPatternRangeEndpoint, TextUnit, TreeScope, UIProperty,
};
use uiautomation::{Error, Result, UIAutomation, UIElement};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::SAFEARRAY;
use windows::Win32::System::Ole::{
    SafeArrayDestroy, SafeArrayGetDim, SafeArrayGetElement, SafeArrayGetElemsize,
    SafeArrayGetLBound, SafeArrayGetUBound,
};
use windows::Win32::UI::Accessibility::IUIAutomationTextRange;
use windows::Win32::UI::WindowsAndMessaging::{
    ES_PASSWORD, GWL_STYLE, GetForegroundWindow, GetWindowLongW, GetWindowThreadProcessId,
};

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
    pub utf16_start: usize,
    pub utf16_len: usize,
    pub expected_original: String,
}

#[derive(Debug)]
enum JobArgument {
    Span(Span<char>),
    Window(isize),
    Text(String),
    ValueWrite(ValueWriteRequest),
    SpanSelect(SpanSelectRequest),
}

#[derive(Debug)]
enum JobResult {
    Field(FieldSnapshotOutcome),
    ValueWrite(ValueWriteOutcome),
    SpanSelect(SpanSelectOutcome),
    GroupedRects(Vec<Vec<Rect>>),
    Err,
}

type WorkerJob = fn(&UIAutomation, Vec<JobArgument>) -> JobResult;

/// Runs and communicates with a worker thread to interact with the Win32 Automation API.
pub struct AutomationService {
    worker_data: Option<WorkerData>,
    last_focused_window: Option<isize>,
}

impl AutomationService {
    pub fn create_and_start() -> Self {
        let mut output = Self {
            last_focused_window: None,
            worker_data: None,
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

    fn run_worker_job(&self, job: WorkerJob, arguments: Vec<JobArgument>) -> Option<JobResult> {
        let worker_data = self.worker_data.as_ref()?;
        worker_data.sender.send((job, arguments)).ok()?;
        worker_data.receiver.recv().ok()
    }

    /// Reads the focused field snapshot (text, bounds, selection, read-only, sensitivity).
    pub fn get_field_snapshot(&mut self) -> FieldSnapshotOutcome {
        let Some(window) = self.resolve_focused_window() else {
            return FieldSnapshotOutcome::None;
        };
        let Some(JobResult::Field(outcome)) =
            self.run_worker_job(get_field_snapshot_job, vec![JobArgument::Window(window)])
        else {
            return FieldSnapshotOutcome::None;
        };
        outcome
    }

    /// Reads just the live text of the focused field, failing cleanly on password controls.
    pub fn get_text_checked(
        &mut self,
    ) -> std::result::Result<Option<(isize, i32, String)>, String> {
        match self.get_field_snapshot() {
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

    /// Returns the foreground source window, retaining the last external window while Elocutio
    /// owns focus.
    pub fn resolve_focused_window(&mut self) -> Option<isize> {
        let (focused_window, focused_process_id) = focused_window()?;

        if focused_process_id == std::process::id() {
            return self.last_focused_window;
        }

        self.last_focused_window = Some(focused_window);
        Some(focused_window)
    }

    pub fn last_focused_window(&self) -> Option<isize> {
        self.last_focused_window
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

fn read_element_text(element: &UIElement) -> Result<String> {
    if let Ok(pattern) = element.get_pattern::<UITextPattern>()
        && let Ok(range) = pattern.get_document_range()
        && let Ok(text) = range.get_text(-1)
    {
        return Ok(text);
    }

    let value_pattern: UIValuePattern = element.get_pattern()?;
    value_pattern.get_value()
}

fn element_is_readonly(element: &UIElement) -> bool {
    if element.is_enabled() == Ok(false) {
        return true;
    }
    if let Ok(value_pattern) = element.get_pattern::<UIValuePattern>() {
        return value_pattern.is_readonly() == Ok(true);
    }
    false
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

fn find_focused_text_element(
    automation: &UIAutomation,
    window: isize,
    expected_text: Option<&str>,
) -> ElementLookup {
    let target_pid = window_pid(window);

    // Fast path: ask UIA directly for the globally focused element when that window's process
    // currently owns keyboard focus.
    if let Ok(focused) = automation.get_focused_element() {
        let same_process = target_pid == 0 || focused.get_process_id() == Ok(target_pid);
        if same_process {
            if is_sensitive_element(automation, &focused) {
                return ElementLookup::Sensitive;
            }
            if has_text_or_value_pattern(&focused) {
                let matches_expected = match expected_text {
                    Some(expected) => read_element_text(&focused)
                        .is_ok_and(|text| texts_match_normalized(expected, &text)),
                    None => true,
                };
                if matches_expected {
                    return ElementLookup::Found(focused);
                }
            }
        }
    }

    let Ok(root) = automation.element_from_handle(Handle::from(window)) else {
        return ElementLookup::NotFound;
    };
    let Ok(keyboard_condition) =
        automation.create_property_condition(UIProperty::HasKeyboardFocus, true.into(), None)
    else {
        return ElementLookup::NotFound;
    };
    let Ok(elements) = root.find_all(TreeScope::Subtree, &keyboard_condition) else {
        return ElementLookup::NotFound;
    };

    for element in elements {
        if is_sensitive_element(automation, &element) {
            return ElementLookup::Sensitive;
        }
        if !has_text_or_value_pattern(&element) {
            continue;
        }
        if let Some(expected) = expected_text {
            let Ok(text) = read_element_text(&element) else {
                continue;
            };
            if !texts_match_normalized(expected, &text) {
                continue;
            }
        }
        return ElementLookup::Found(element);
    }

    ElementLookup::NotFound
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
    let selected_text = sel_range.get_text(-1).ok()?;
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
            let before = prefix.get_text(-1).ok()?;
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

fn get_field_snapshot_job(automation: &UIAutomation, args: Vec<JobArgument>) -> JobResult {
    let Some(JobArgument::Window(window)) = args.first() else {
        return JobResult::Err;
    };

    let element = match find_focused_text_element(automation, *window, None) {
        ElementLookup::Found(element) => element,
        ElementLookup::Sensitive => return JobResult::Field(FieldSnapshotOutcome::Sensitive),
        ElementLookup::NotFound => return JobResult::Field(FieldSnapshotOutcome::None),
    };

    let Ok(text) = read_element_text(&element) else {
        return JobResult::Field(FieldSnapshotOutcome::None);
    };

    let scale = get_focused_monitor_scale();
    let field_rect = element
        .get_bounding_rectangle()
        .ok()
        .and_then(|bounds| rect_from_uia_bounds(bounds, scale));
    let selection = selection_snapshot_for_element(&element, scale);
    let pid = i32::try_from(window_pid(*window)).unwrap_or(0);
    let is_readonly = element_is_readonly(&element);
    let is_document_control = matches!(element.get_control_type(), Ok(ControlType::Document));
    let supports_text_pattern = element.get_pattern::<UITextPattern>().is_ok();
    let is_word_document = is_document_control
        && (element.get_classname().ok().as_deref() == Some("_WwG")
            || window_class_name(*window) == "OpusApp");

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

fn window_class_name(window: isize) -> String {
    let mut class_name = [0u16; 128];
    let len = unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetClassNameW(
            HWND(window as *mut c_void),
            &mut class_name,
        )
    };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&class_name[..len as usize])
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
        if !texts_match_normalized(expected_before, &current) {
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

    for attempt in 0..6 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(20));
        }
        if let Ok(actual) = read_element_text(&element)
            && texts_match_normalized(&request.new_text, &actual)
        {
            return JobResult::ValueWrite(ValueWriteOutcome::Applied);
        }
    }

    JobResult::ValueWrite(ValueWriteOutcome::FallbackNeeded)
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
                return JobResult::SpanSelect(SpanSelectOutcome::Unsupported);
            }
        };

    let Ok(pattern) = element.get_pattern::<UITextPattern>() else {
        return JobResult::SpanSelect(SpanSelectOutcome::Unsupported);
    };

    let mut candidates = vec![(request.char_start, request.char_len)];
    if (request.utf16_start, request.utf16_len) != (request.char_start, request.char_len) {
        candidates.push((request.utf16_start, request.utf16_len));
    }

    for (start, len) in candidates {
        let Ok(range) = move_range_to_span(&pattern, start, len) else {
            continue;
        };
        if range
            .get_text(-1)
            .is_ok_and(|selected| texts_match_normalized(&request.expected_original, &selected))
            && range.select().is_ok()
        {
            return JobResult::SpanSelect(SpanSelectOutcome::Selected);
        }
    }

    JobResult::SpanSelect(SpanSelectOutcome::Unsupported)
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
        result.push((values[0], values[1], values[2], values[3]));
    }

    Ok(result)
}

fn bounding_rectangles_for_span(
    element: &UIElement,
    start: i32,
    len: i32,
) -> Result<Vec<(f64, f64, f64, f64)>> {
    if start < 0 || len < 0 {
        return Err(Error::new(
            uiautomation::errors::ERR_INVALID_ARG,
            "start and len must be non-negative",
        ));
    }

    let pattern: UITextPattern = element.get_pattern()?;
    let range = move_range_to_span(&pattern, start as usize, len as usize)?;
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
        return JobResult::Err;
    };

    let effective_monitor_scale = get_focused_monitor_scale();
    let mut rects = Vec::with_capacity(arguments.len().saturating_sub(2));

    for arg in arguments.into_iter().skip(2) {
        let JobArgument::Span(span) = arg else {
            return JobResult::Err;
        };

        let Ok(start) = i32::try_from(span.start) else {
            return JobResult::Err;
        };
        let Ok(len) = i32::try_from(span.len()) else {
            return JobResult::Err;
        };

        let Ok(found_rects) = bounding_rectangles_for_span(&text_element, start, len) else {
            return JobResult::Err;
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
    use super::should_refuse_sensitive_input;

    #[test]
    fn refuses_uia_is_password_and_win32_edit_password() {
        assert!(should_refuse_sensitive_input(true, false));
        assert!(should_refuse_sensitive_input(false, true));
        assert!(should_refuse_sensitive_input(true, true));
        assert!(!should_refuse_sensitive_input(false, false));
    }
}
