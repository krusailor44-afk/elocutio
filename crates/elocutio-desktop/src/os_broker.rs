use harper_core::linting::Lint;
use serde::Serialize;
use std::collections::BTreeMap;

use crate::rect::ActionableLint;

/// Trait-object handle for the active OS broker.
pub type DynBroker = Box<dyn OsBroker + Send + Sync>;

#[derive(Debug, Clone, Serialize)]
pub struct FocusedText {
    pub pid: i32,
    pub bundle_id: String,
    pub text: String,
}

/// The text the user has selected in the active field.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldSelection {
    /// Char offset of the selection in the field's text.
    pub char_start: usize,
    /// Char offset (exclusive) of the selection in the field's text.
    pub char_end: usize,
    /// The selected text.
    pub text: String,
    /// Screen bounds of the selection, clipped to the visible field.
    pub rect: crate::rect::Rect,
}

/// One replacement of a char span in a field, and what to record once it lands.
pub struct SpanEdit<'a> {
    /// Char offset in the text the edit was computed against.
    pub start: usize,
    /// Char offset (exclusive) in the text the edit was computed against.
    pub end: usize,
    /// The text that replaces the span.
    pub text: String,
    /// The replacement to teach the voice profile; `None` when the edit is not a plain
    /// replacement of the span (an insertion after it, a generative rewrite).
    pub voice_replacement: Option<String>,
    /// The category recorded with the accepted edit.
    pub category: String,
    /// The rule recorded in the suggestion event log.
    pub rule_name: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum AccessibilityPermissionStatus {
    Granted,
    NotGranted,
    Unsupported,
}

/// Provides platform-specific state needed by the highlighter without coupling rendering to an OS.
///
/// The highlighter needs both accessibility-derived lint rectangles and global cursor position, but
/// those APIs are platform-specific. This trait keeps the event loop and renderer independent from
/// OS accessibility and pointer APIs.
pub trait OsBroker {
    /// Identifies Elocutio for automatic-discovery exclusion, not for manual integration policy.
    ///
    /// Uses the configured bundle ID on macOS and the current executable path on Windows.
    /// Unsupported platforms return `false`. No broker instance is needed; `Self: Sized` keeps
    /// the trait usable as `dyn OsBroker`.
    fn is_elocutio(_app_id: &str) -> bool
    where
        Self: Sized,
    {
        false
    }

    /// Get the actionable lint boxes from the OS, provided a linting source.
    ///
    /// `None` means the accessibility read failed and the last successful result should be retained.
    fn get_boxes(
        &mut self,
        lint_text: &mut dyn FnMut(&str) -> BTreeMap<String, Vec<Lint>>,
    ) -> Option<Vec<ActionableLint>>;

    /// Grab the position of the user's cursor on the screen.
    fn cursor_position(&self) -> Option<egui::Pos2>;

    /// Check whether Elocutio has permission to access the OS' native accessibility API.
    fn accessibility_permission_status(&self) -> AccessibilityPermissionStatus;

    /// Request permission to access the OS' native accessibility API.
    fn request_accessibility_permission(&self) -> AccessibilityPermissionStatus;

    /// Given an application identifier, find that integration's human-readable name.
    fn integration_display_name(&self, bundle_id: &str) -> String {
        bundle_id.to_owned()
    }

    /// Returns the application icon for `bundle_id` encoded as PNG bytes.
    fn application_icon_png(&self, _bundle_id: &str) -> Result<Vec<u8>, String>;

    /// Start an application given its bundle ID.
    fn launch_app_bundle(&self, _bundle_id: &str) -> Result<(), String>;

    /// Search for an application in the OS' global list of installed apps.
    fn search_apps(&self, _query: &str) -> Result<Vec<AppSearchResult>, String>;

    /// Read the current selection from the focused text field, if any.
    fn selected_text(&mut self) -> Result<Option<String>, String> {
        Ok(None)
    }

    /// Replace the current selection by putting `replacement` on the pasteboard
    /// and synthesizing the platform paste shortcut. Returns whether the
    /// replacement was observed in the field afterwards.
    fn replace_selection_via_paste(&mut self, _replacement: &str) -> Result<bool, String> {
        Err("This platform does not support paste replacement yet.".into())
    }

    /// Read the full value of the focused editable field for explicit analysis.
    fn focused_text(&mut self) -> Result<Option<FocusedText>, String> {
        Ok(None)
    }

    /// The tone detected for the focused field, if it was clear enough to name.
    fn detected_tone(&self) -> Option<String> {
        None
    }

    /// Whether a supported editable text field is currently focused in an enabled app.
    fn has_active_field(&self) -> bool {
        false
    }

    /// Screen bounds of the currently focused editable text field, if known.
    fn active_field_rect(&self) -> Option<crate::rect::Rect> {
        None
    }

    /// The bundle identifier of the app in front, if it can be determined.
    fn focused_bundle_id(&mut self) -> Result<Option<String>, String> {
        Ok(None)
    }

    /// Replace the full value of the focused editable field for undo.
    fn replace_focused_text(&mut self, _text: &str) -> Result<bool, String> {
        Err("This platform does not support field undo yet.".into())
    }

    /// User-facing name of the currently remembered target app.
    fn focused_app_display_name(&self) -> Option<String> {
        None
    }

    /// Text of the active text field from the most recent `get_boxes` pass.
    fn active_field_text(&self) -> Option<String> {
        None
    }

    /// The selection in the active field from the most recent `get_boxes` pass.
    fn active_selection(&self) -> Option<FieldSelection> {
        None
    }

    /// Windows sitting in front of the active target window on screen.
    fn occluding_rects(&self) -> &[crate::rect::Rect] {
        &[]
    }

    /// Process ID of the currently remembered target application.
    fn focused_pid(&self) -> Option<i32> {
        None
    }

    /// Whether the platform broker itself records the accepted edit in `crate::voice` once applied.
    fn records_accepted_edit_on_apply(&self) -> bool {
        false
    }

    /// Replace chars `edit.start..edit.end` of `source_text` in the remembered target field.
    fn replace_target_span(
        &mut self,
        _source_text: &str,
        _edit: SpanEdit<'_>,
    ) -> Result<(), String> {
        Err("This platform does not support span replacement yet.".into())
    }

    /// Replace the entire text of the currently remembered target text field.
    fn replace_target_text(&mut self, new_text: &str) -> Result<bool, String> {
        self.replace_focused_text(new_text)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AppSearchResult {
    pub name: String,
    pub bundle_id: String,
}

/// No-op platform broker for targets or tests that do not have an OS implementation.
#[derive(Default)]
pub struct NoopBroker;

impl OsBroker for NoopBroker {
    fn get_boxes(
        &mut self,
        _lint_text: &mut dyn FnMut(&str) -> BTreeMap<String, Vec<Lint>>,
    ) -> Option<Vec<ActionableLint>> {
        Some(Vec::new())
    }

    fn cursor_position(&self) -> Option<egui::Pos2> {
        None
    }

    fn accessibility_permission_status(&self) -> AccessibilityPermissionStatus {
        AccessibilityPermissionStatus::Unsupported
    }

    fn request_accessibility_permission(&self) -> AccessibilityPermissionStatus {
        AccessibilityPermissionStatus::Unsupported
    }

    fn application_icon_png(&self, _bundle_id: &str) -> Result<Vec<u8>, String> {
        Err("Cannot get application icons.".to_string())
    }

    fn launch_app_bundle(&self, _bundle_id: &str) -> Result<(), String> {
        Ok(())
    }

    fn search_apps(&self, _query: &str) -> Result<Vec<AppSearchResult>, String> {
        Ok(Vec::new())
    }
}

/// Proves that a synthetic paste replaced exactly the selected span.
///
/// The check is structural, not a substring test: the field value before the
/// paste must contain the selected text, and the value after the paste must
/// equal the value before with that one occurrence of the selection replaced.
pub fn verify_paste_result(
    before: &str,
    selected: &str,
    selected_range: Option<(isize, isize)>,
    replacement: &str,
    after: &str,
) -> bool {
    if selected.is_empty() {
        return false;
    }

    let Some((start, end)) = selection_byte_range(before, selected, selected_range) else {
        return false;
    };

    let mut expected = String::with_capacity(before.len() - (end - start) + replacement.len());
    expected.push_str(&before[..start]);
    expected.push_str(replacement);
    expected.push_str(&before[end..]);
    expected == after
}

fn selection_byte_range(
    before: &str,
    selected: &str,
    selected_range: Option<(isize, isize)>,
) -> Option<(usize, usize)> {
    if let Some((location, length)) = selected_range
        && let (Ok(location), Ok(length)) = (usize::try_from(location), usize::try_from(length))
        && let Some(start) = utf16_to_byte_offset(before, location)
        && let Some(end) = utf16_to_byte_offset(before, location + length)
        && before.get(start..end) == Some(selected)
    {
        return Some((start, end));
    }

    let mut occurrences = before.match_indices(selected);
    let (start, _) = occurrences.next()?;
    if occurrences.next().is_some() {
        return None;
    }
    Some((start, start + selected.len()))
}

/// Converts a UTF-16 offset into a byte offset in `text`.
/// Returns `None` past the end or inside a surrogate pair.
pub fn utf16_to_byte_offset(text: &str, utf16_offset: usize) -> Option<usize> {
    let mut units = 0usize;
    for (byte, ch) in text.char_indices() {
        if units == utf16_offset {
            return Some(byte);
        }
        units += ch.len_utf16();
        if units > utf16_offset {
            return None;
        }
    }
    (units == utf16_offset).then_some(text.len())
}

#[cfg(test)]
mod paste_verification_tests {
    use super::{utf16_to_byte_offset, verify_paste_result};

    #[test]
    fn accepts_a_clean_replacement() {
        assert!(verify_paste_result(
            "hello tehre world",
            "tehre",
            Some((6, 5)),
            "there",
            "hello there world"
        ));
        assert!(verify_paste_result(
            "hello tehre world",
            "tehre",
            None,
            "there",
            "hello there world"
        ));
    }

    #[test]
    fn rejects_leftover_text_after_the_replacement() {
        assert!(!verify_paste_result(
            "hello tehre world",
            "tehre",
            Some((6, 5)),
            "there",
            "hello there tehre world"
        ));
    }

    #[test]
    fn rejects_a_paste_into_the_wrong_place() {
        assert!(!verify_paste_result(
            "hello tehre world",
            "tehre",
            Some((6, 5)),
            "there",
            "there hello tehre world"
        ));
    }

    #[test]
    fn rejects_an_unchanged_field() {
        assert!(!verify_paste_result(
            "hello tehre world",
            "tehre",
            Some((6, 5)),
            "there",
            "hello tehre world"
        ));
    }

    #[test]
    fn rejects_a_selection_that_was_not_in_the_field() {
        assert!(!verify_paste_result(
            "hello world",
            "tehre",
            None,
            "there",
            "hello there world"
        ));
    }

    #[test]
    fn rejects_an_empty_selection() {
        assert!(!verify_paste_result(
            "hello world",
            "",
            Some((0, 0)),
            "there",
            "hello world"
        ));
    }

    #[test]
    fn replaces_only_the_selected_occurrence() {
        assert!(verify_paste_result(
            "tehre and tehre",
            "tehre",
            Some((10, 5)),
            "there",
            "tehre and there"
        ));
        assert!(!verify_paste_result(
            "tehre and tehre",
            "tehre",
            Some((10, 5)),
            "there",
            "there and there"
        ));
    }

    #[test]
    fn an_ambiguous_selection_without_a_range_is_unverifiable() {
        assert!(!verify_paste_result(
            "tehre and tehre",
            "tehre",
            None,
            "there",
            "tehre and there"
        ));
    }

    #[test]
    fn a_stale_range_falls_back_to_the_unique_occurrence() {
        assert!(verify_paste_result(
            "hello tehre world",
            "tehre",
            Some((0, 5)),
            "there",
            "hello there world"
        ));
    }

    #[test]
    fn ranges_are_utf16() {
        let before = "😀 tehre";
        assert_eq!(utf16_to_byte_offset(before, 3), Some(5));
        assert_eq!(utf16_to_byte_offset(before, 1), None);
        assert!(verify_paste_result(
            before,
            "tehre",
            Some((3, 5)),
            "there",
            "😀 there"
        ));
    }

    #[test]
    fn handles_an_empty_replacement() {
        assert!(verify_paste_result(
            "hello tehre world",
            "tehre",
            Some((6, 5)),
            "",
            "hello  world"
        ));
    }
}
