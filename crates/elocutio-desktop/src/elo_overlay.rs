//! Single-process system-wide `"elo"` floating widget & inline underline overlay.
//!
//! Replaces the legacy child-process `winit`/`egui`/`wgpu` overlay with a transparent,
//! non-activating, always-on-top Tauri `WebviewWindow` (`label = "elo-overlay"`) backed by
//! two supervised threads: one polls macOS Accessibility, the other hit-tests the cursor so the
//! overlay's click-through state never waits on a slow target app.

use std::collections::{HashMap, HashSet};
use std::panic::{self, AssertUnwindSafe};
use std::sync::{
    Arc, Mutex as StdMutex, MutexGuard, OnceLock, PoisonError,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc::{self, Receiver, RecvTimeoutError, Sender},
};
use std::thread;
use std::time::{Duration, Instant};

use harper_core::{
    Document,
    linting::{Lint, LintKind, Suggestion},
};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use tokio::sync::Mutex as AsyncMutex;

use crate::config::Config;
use crate::os_broker::{AccessibilityPermissionStatus, DynBroker, SpanEdit};
use crate::rect::{ActionableLint, Rect};

/// Logical screen-space rectangle serialized to the frontend.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct EloRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl EloRect {
    pub fn from_rect(r: Rect, origin_x: f64, origin_y: f64) -> Self {
        Self {
            x: r.x - origin_x,
            y: r.y - origin_y,
            width: r.width,
            height: r.height,
        }
    }

    pub fn contains(&self, px: f64, py: f64, pad: f64) -> bool {
        px >= self.x - pad
            && px <= self.x + self.width + pad
            && py >= self.y - pad
            && py <= self.y + self.height + pad
    }

    /// Clamps this rectangle within a monitor's boundary or work area, ensuring it never
    /// overflows beyond `(min_x + padding, min_y + padding)` to `(max_x - padding, max_y - padding)`.
    pub fn clamp_to_bounds(
        &self,
        min_x: f64,
        min_y: f64,
        max_x: f64,
        max_y: f64,
        padding: f64,
    ) -> Self {
        let low_x = min_x + padding;
        let high_x = (max_x - self.width - padding).max(low_x);
        let low_y = min_y + padding;
        let high_y = (max_y - self.height - padding).max(low_y);

        Self {
            x: clamp_between(self.x, low_x, high_x),
            y: clamp_between(self.y, low_y, high_y),
            width: self.width,
            height: self.height,
        }
    }

    /// Clamps this rectangle inside a monitor's width and height with a minimum padding from edges.
    pub fn clamp_to_monitor(&self, mon_w: f64, mon_h: f64, padding: f64) -> Self {
        self.clamp_to_bounds(0.0, 0.0, mon_w, mon_h, padding)
    }
}

/// Converts a physical Win32 monitor rectangle and DPI scale factor (`dpi / 96.0`) to logical
/// overlay coordinates `(x, y, width, height)`.
pub fn physical_to_logical_monitor_rect(
    phys_x: i32,
    phys_y: i32,
    phys_w: i32,
    phys_h: i32,
    scale: f64,
) -> (f64, f64, f64, f64) {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    (
        f64::from(phys_x) / scale,
        f64::from(phys_y) / scale,
        (f64::from(phys_w) / scale).max(800.0),
        (f64::from(phys_h) / scale).max(600.0),
    )
}

/// Interprets an environment variable value for `ELOCUTIO_WINDOWS_DEBUG`.
pub fn is_truthy_debug_env(val: Option<&str>) -> bool {
    val.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Whether verbose Windows overlay/UIA diagnostic logging is enabled (`ELOCUTIO_WINDOWS_DEBUG=1`).
pub fn windows_debug_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        is_truthy_debug_env(std::env::var("ELOCUTIO_WINDOWS_DEBUG").ok().as_deref())
    })
}

const WINDOW_MOVEMENT_SETTLE_DELAY: Duration = Duration::from_millis(280);
const WINDOW_FRAME_EPSILON: f64 = 1.5;

/// Snapshot of a target window's outer screen rectangle used to detect dragging/resizing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowFrame {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl WindowFrame {
    pub fn from_rect(rect: crate::rect::Rect) -> Self {
        Self {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
        }
    }

    pub fn changed_significantly(self, other: Self) -> bool {
        (self.x - other.x).abs() > WINDOW_FRAME_EPSILON
            || (self.y - other.y).abs() > WINDOW_FRAME_EPSILON
            || (self.width - other.width).abs() > WINDOW_FRAME_EPSILON
            || (self.height - other.height).abs() > WINDOW_FRAME_EPSILON
    }
}

/// Tracks foreground target window moves/resizes across polls with a short settle debounce.
#[derive(Debug, Default)]
pub struct WindowMovementState {
    tracked_hwnd: isize,
    last_frame: Option<WindowFrame>,
    moving_until: Option<Instant>,
}

impl WindowMovementState {
    pub fn clear(&mut self) {
        self.tracked_hwnd = 0;
        self.last_frame = None;
        self.moving_until = None;
    }

    /// Observes the target window's current frame and OS move/size flag.
    /// Returns `true` while the overlay should remain hidden and suppressed.
    pub fn observe(
        &mut self,
        hwnd: isize,
        frame: WindowFrame,
        os_moving: bool,
        now: Instant,
    ) -> bool {
        if hwnd == 0 {
            self.clear();
            return false;
        }
        if self.tracked_hwnd != hwnd {
            self.tracked_hwnd = hwnd;
            self.last_frame = Some(frame);
            self.moving_until = if os_moving {
                Some(now + WINDOW_MOVEMENT_SETTLE_DELAY)
            } else {
                None
            };
            return os_moving;
        }

        let frame_moved = self
            .last_frame
            .is_some_and(|prev| prev.changed_significantly(frame));
        self.last_frame = Some(frame);

        if os_moving || frame_moved {
            self.moving_until = Some(now + WINDOW_MOVEMENT_SETTLE_DELAY);
            return true;
        }

        match self.moving_until {
            Some(until) if now < until => true,
            _ => {
                self.moving_until = None;
                false
            }
        }
    }
}

fn snapshot_state_hash(
    snapshot: &EloOverlaySnapshot,
    mon_x: f64,
    mon_y: f64,
    mon_w: f64,
    mon_h: f64,
) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    snapshot.field_active.hash(&mut hasher);
    snapshot.app_bundle_id.hash(&mut hasher);
    (mon_x as i32).hash(&mut hasher);
    (mon_y as i32).hash(&mut hasher);
    (mon_w as i32).hash(&mut hasher);
    (mon_h as i32).hash(&mut hasher);
    snapshot.alerts.len().hash(&mut hasher);
    for a in &snapshot.alerts {
        a.id.hash(&mut hasher);
        a.message.hash(&mut hasher);
        a.category.hash(&mut hasher);
        (a.rect.x as i32).hash(&mut hasher);
        (a.rect.y as i32).hash(&mut hasher);
    }
    if let Some(fr) = snapshot.field_rect {
        (fr.x as i32).hash(&mut hasher);
        (fr.y as i32).hash(&mut hasher);
        (fr.width as i32).hash(&mut hasher);
        (fr.height as i32).hash(&mut hasher);
    }
    if let Some(wr) = snapshot.widget_rect {
        (wr.x as i32).hash(&mut hasher);
        (wr.y as i32).hash(&mut hasher);
    }
    if let Some(selection) = &snapshot.selection {
        selection.char_start.hash(&mut hasher);
        selection.char_end.hash(&mut hasher);
    }
    for fix in &snapshot.sentence_fixes {
        fix.id.hash(&mut hasher);
        fix.corrected.hash(&mut hasher);
    }
    hasher.finish()
}

/// One replacement option for an alert.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EloSuggestion {
    pub kind: String,
    pub label: String,
    pub replacement: String,
}

/// One lint/editorial alert positioned in the active text area.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EloAlert {
    pub id: String,
    pub rule_name: String,
    pub category: String,
    pub category_label: String,
    pub subcategory: String,
    pub color: String,
    pub original: String,
    pub message: String,
    pub context_before: String,
    pub context_after: String,
    pub suggestions: Vec<EloSuggestion>,
    pub char_start: usize,
    pub char_end: usize,
    pub rect: EloRect,
    /// The whole-sentence correction this alert belongs to, when its sentence has one.
    pub sentence_fix_id: Option<String>,
    /// `"local"` or `"llm"`.
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub example_incorrect: Option<String>,
    #[serde(default)]
    pub example_correct: Option<String>,
    #[serde(default)]
    pub revision: u64,
}

/// The text the user has selected in the active field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EloSelection {
    pub char_start: usize,
    pub char_end: usize,
    pub text: String,
    pub rect: EloRect,
}

/// One run of a sentence correction's diff: text kept, removed, or inserted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EloDiffSegment {
    /// `"equal"`, `"delete"` or `"insert"`.
    pub kind: String,
    pub text: String,
}

/// A correction of a whole sentence, built from every fixable alert inside it.
///
/// Offered when a sentence holds several alerts, so the user can accept the corrected sentence in
/// one step instead of fixing each word in turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EloSentenceFix {
    pub id: String,
    /// Char offset of the sentence in the field's text.
    pub char_start: usize,
    /// Char offset (exclusive) of the sentence in the field's text.
    pub char_end: usize,
    pub original: String,
    pub corrected: String,
    pub alert_ids: Vec<String>,
    pub segments: Vec<EloDiffSegment>,
}

/// Complete snapshot of the system-wide `"elo"` overlay state.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EloOverlaySnapshot {
    pub service_enabled: bool,
    pub ax_trusted: bool,
    pub field_active: bool,
    pub pid: i32,
    pub app_bundle_id: String,
    pub app_name: String,
    pub field_rect: Option<EloRect>,
    #[serde(default)]
    pub work_area: Option<EloRect>,
    pub widget_rect: Option<EloRect>,
    pub alerts: Vec<EloAlert>,
    pub tone: Option<String>,
    pub score: u32,
    pub word_count: usize,
    #[serde(default)]
    pub sentence_count: usize,
    #[serde(default)]
    pub readability_score: f64,
    #[serde(default)]
    pub readability_label: String,
    #[serde(default)]
    pub revision: u64,
    pub source_text: String,
    /// The selection in the active field; the widget only shows while there is one.
    pub selection: Option<EloSelection>,
    /// Whole-sentence corrections for sentences with several alerts.
    pub sentence_fixes: Vec<EloSentenceFix>,
    /// A card shortcut to run, present only on the one snapshot event that delivers it.
    pub card_command: Option<String>,
    /// Incremented for every card command, so the frontend can run each command exactly once
    /// even when it sees the same snapshot again through its poll.
    #[serde(rename = "card_command_seq")]
    pub card_command_seq: u64,
}

/// Studio navigation request when opening the main window from the `"elo"` overlay or tray.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StudioLaunchState {
    pub requested_tab: Option<String>,
    pub imported_text: Option<String>,
    pub imported_app_name: Option<String>,
}

enum OverlayCommand {
    ApplyAlert {
        alert_id: String,
        suggestion_index: usize,
    },
    DismissAlert {
        alert_id: String,
    },
    ReplaceFieldText {
        new_text: String,
    },
    ApplySentenceFix {
        fix_id: String,
    },
    DismissSentenceFix {
        fix_id: String,
    },
    ReplaceSelection {
        char_start: usize,
        char_end: usize,
        original: String,
        new_text: String,
    },
    RefreshNow,
}

struct SharedOverlayState {
    snapshot: EloOverlaySnapshot,
    frontend_widget_rect: Option<EloRect>,
    frontend_card_rect: Option<EloRect>,
    is_dragging: bool,
    monitor_origin: (f64, f64),
    monitor_size: (f64, f64),
    main_display_height: f64,
    #[cfg(target_os = "windows")]
    physical_monitor_rect: (i32, i32, i32, i32),
    studio_launch: StudioLaunchState,
    command_tx: Option<Sender<OverlayCommand>>,
}

impl Default for SharedOverlayState {
    fn default() -> Self {
        Self {
            snapshot: EloOverlaySnapshot {
                service_enabled: true,
                score: 100,
                ..Default::default()
            },
            frontend_widget_rect: None,
            frontend_card_rect: None,
            is_dragging: false,
            monitor_origin: (0.0, 0.0),
            monitor_size: (1728.0, 1117.0),
            main_display_height: 1117.0,
            #[cfg(target_os = "windows")]
            physical_monitor_rect: (0, 0, 1920, 1080),
            studio_launch: StudioLaunchState::default(),
            command_tx: None,
        }
    }
}

/// What the overlay loop thread needs to be (re)started.
struct LoopContext {
    app: AppHandle,
    config: Arc<AsyncMutex<Config>>,
    suggestion_count: Arc<crate::config::SuggestionCount>,
}

static OVERLAY_STATE: OnceLock<StdMutex<SharedOverlayState>> = OnceLock::new();
static OVERLAY_APP: OnceLock<AppHandle> = OnceLock::new();
static LOOP_CONTEXT: OnceLock<LoopContext> = OnceLock::new();
static OVERLAY_RUNNING: AtomicBool = AtomicBool::new(false);
static IGNORING_CURSOR: AtomicBool = AtomicBool::new(true);
static OVERLAY_INPUT_FOCUSED: AtomicBool = AtomicBool::new(false);
/// Whether the cursor is over the widget, an underline, or the card; written by the hit-test
/// thread and read by the polling loop to keep the snapshot stable while the user interacts.
static CURSOR_OVER_INTERACTIVE: AtomicBool = AtomicBool::new(false);
/// Milliseconds since [`process_epoch`] at the polling loop's last heartbeat; 0 means no live loop.
static LOOP_HEARTBEAT_MS: AtomicU64 = AtomicU64::new(0);
/// The generation of the polling loop that should be running. A loop from an older generation
/// (one the watchdog gave up on as wedged) exits as soon as it wakes.
static LOOP_GENERATION: AtomicU64 = AtomicU64::new(0);

/// How often the polling loop reads the focused field while one is active.
const ACTIVE_POLL_INTERVAL: Duration = Duration::from_millis(180);
/// How often the polling loop looks for a field while paused or while no field is active.
const IDLE_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// How often the hit-test thread checks the cursor while there is something to hover.
const HIT_TEST_INTERVAL: Duration = Duration::from_millis(25);
/// How often the hit-test thread checks while there is nothing interactive on screen.
const HIT_TEST_IDLE_INTERVAL: Duration = Duration::from_millis(250);
/// A loop that has not heartbeat for this long is considered dead or wedged. Generous, because
/// one poll may legitimately spend a few seconds in slow Accessibility calls.
const LOOP_STALE_AFTER: Duration = Duration::from_secs(20);
/// How many panics a supervised thread survives before it gives up and reports itself dead.
const MAX_THREAD_RESTARTS: u32 = 5;

fn shared_state() -> &'static StdMutex<SharedOverlayState> {
    OVERLAY_STATE.get_or_init(|| StdMutex::new(SharedOverlayState::default()))
}

/// Locks the shared overlay state, recovering it if a panicking thread poisoned the lock.
///
/// The state is plain data that every writer leaves consistent, and a poisoned lock must not
/// take the whole overlay down with it.
fn lock_state() -> MutexGuard<'static, SharedOverlayState> {
    shared_state()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn process_epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// Records that the polling loop is alive right now.
fn heartbeat() {
    let elapsed = u64::try_from(process_epoch().elapsed().as_millis()).unwrap_or(u64::MAX);
    LOOP_HEARTBEAT_MS.store(elapsed.max(1), Ordering::Relaxed);
}

/// Whether a heartbeat at `heartbeat_ms` is recent enough at `now_ms` for the loop to count as alive.
fn heartbeat_is_fresh(heartbeat_ms: u64, now_ms: u64) -> bool {
    heartbeat_ms != 0
        && u128::from(now_ms.saturating_sub(heartbeat_ms)) < LOOP_STALE_AFTER.as_millis()
}

/// Whether the in-process `"elo"` overlay service is currently enabled.
pub fn is_running() -> bool {
    OVERLAY_RUNNING.load(Ordering::Relaxed)
}

/// Whether the polling loop thread is alive and has heartbeat recently.
pub fn is_loop_alive() -> bool {
    let now = u64::try_from(process_epoch().elapsed().as_millis()).unwrap_or(u64::MAX);
    heartbeat_is_fresh(LOOP_HEARTBEAT_MS.load(Ordering::Relaxed), now)
}

/// Respawns the polling loop when it is not alive. Requires [`start`] to have run.
pub fn ensure_loop_alive() -> Result<(), String> {
    if is_loop_alive() {
        return Ok(());
    }
    spawn_overlay_loop()
}

/// Stops the polling loop. Called when the app quits.
pub fn shutdown() {
    LOOP_GENERATION.fetch_add(1, Ordering::SeqCst);
    LOOP_HEARTBEAT_MS.store(0, Ordering::Relaxed);
}

/// Whether the main `Elocutio — Writing Studio & Settings` window (`label = "settings"`) is currently focused.
pub fn is_studio_window_focused() -> bool {
    if OVERLAY_INPUT_FOCUSED.load(Ordering::Relaxed) {
        return false;
    }
    let Some(app) = OVERLAY_APP.get() else {
        return false;
    };
    app.get_webview_window("settings")
        .and_then(|w| w.is_focused().ok())
        .unwrap_or(false)
}

/// Temporarily enables or releases keyboard focus on the `"elo-overlay"` window so the user
/// can type into `"Tell elo to..."` without raising the Studio window in front of the target app.
pub fn set_overlay_input_focus(focused: bool) {
    OVERLAY_INPUT_FOCUSED.store(focused, Ordering::SeqCst);
    #[cfg(target_os = "macos")]
    {
        let Some(app) = OVERLAY_APP.get() else {
            return;
        };
        let app_for_main = app.clone();
        let target_pid = lock_state().snapshot.pid;
        let _ = app.run_on_main_thread(move || {
            let app = app_for_main;
            use objc2::rc::Retained;
            use objc2::{msg_send, sel};
            use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication, NSWindow};

            if focused {
                // Keep the Studio window ("settings") at level -1 while the overlay input
                // has focus so activating Elocutio never raises Studio in front of the target app.
                if let Some(settings_win) = app.get_webview_window("settings")
                    && let Ok(ptr) = settings_win.ns_window()
                    && let Some(settings_ns) = unsafe { Retained::retain(ptr as *mut NSWindow) }
                {
                    settings_ns.resignKeyWindow();
                    settings_ns.resignMainWindow();
                    settings_ns.setLevel(-1);
                }

                if let Some(overlay_win) = app.get_webview_window("elo-overlay") {
                    let _ = overlay_win.set_ignore_cursor_events(false);
                    IGNORING_CURSOR.store(false, Ordering::Relaxed);
                    if let Ok(ptr) = overlay_win.ns_window()
                        && let Some(ns_window) = unsafe { Retained::retain(ptr as *mut NSWindow) }
                    {
                        unsafe {
                            let responds: bool = msg_send![
                                &*ns_window,
                                respondsToSelector: sel!(_setPreventsActivation:)
                            ];
                            if responds {
                                let _: () = msg_send![&*ns_window, _setPreventsActivation: false];
                            }
                        }
                        let current_app = NSRunningApplication::currentApplication();
                        #[allow(deprecated)]
                        let _ = current_app.activateWithOptions(
                            NSApplicationActivationOptions::ActivateIgnoringOtherApps,
                        );
                        ns_window.makeKeyAndOrderFront(None);
                        ns_window.makeKeyWindow();

                        if let Some(content_view) = ns_window.contentView() {
                            let subviews = content_view.subviews();
                            let mut focused_view = false;
                            for i in 0..subviews.len() {
                                let sub = subviews.objectAtIndex(i);
                                let is_wk: bool = unsafe {
                                    msg_send![
                                        &*sub,
                                        respondsToSelector: sel!(evaluateJavaScript:completionHandler:)
                                    ]
                                };
                                if is_wk {
                                    ns_window.makeFirstResponder(Some(&sub));
                                    focused_view = true;
                                    break;
                                }
                            }
                            if !focused_view {
                                if let Some(first_sub) = subviews.firstObject() {
                                    ns_window.makeFirstResponder(Some(&first_sub));
                                } else {
                                    ns_window.makeFirstResponder(Some(&content_view));
                                }
                            }
                        }
                    }
                    let _ = overlay_win.set_focus();
                    let _ = app.emit("elo-overlay-input-ready", true);
                }
            } else {
                if let Some(overlay_win) = app.get_webview_window("elo-overlay")
                    && let Ok(ptr) = overlay_win.ns_window()
                    && let Some(ns_window) = unsafe { Retained::retain(ptr as *mut NSWindow) }
                {
                    unsafe {
                        let responds: bool = msg_send![
                            &*ns_window,
                            respondsToSelector: sel!(_setPreventsActivation:)
                        ];
                        if responds {
                            let _: () = msg_send![&*ns_window, _setPreventsActivation: true];
                        }
                    }
                    ns_window.resignKeyWindow();
                }

                if target_pid > 0
                    && let Some(target_app) =
                        NSRunningApplication::runningApplicationWithProcessIdentifier(target_pid)
                {
                    #[allow(deprecated)]
                    let _ = target_app.activateWithOptions(
                        NSApplicationActivationOptions::ActivateIgnoringOtherApps,
                    );
                }

                if let Some(settings_win) = app.get_webview_window("settings")
                    && let Ok(ptr) = settings_win.ns_window()
                    && let Some(settings_ns) = unsafe { Retained::retain(ptr as *mut NSWindow) }
                {
                    settings_ns.setLevel(0);
                }
            }
        });
    }
    #[cfg(target_os = "windows")]
    {
        let Some(app) = OVERLAY_APP.get() else {
            return;
        };
        let app_for_main = app.clone();
        let _ = app.run_on_main_thread(move || {
            if focused {
                if let Some(overlay_win) = app_for_main.get_webview_window("elo-overlay") {
                    remember_windows_input_target();
                    let _ = overlay_win.set_focusable(true);
                    let _ = overlay_win.set_ignore_cursor_events(false);
                    IGNORING_CURSOR.store(false, Ordering::Relaxed);
                    let _ = overlay_win.set_focus();
                    let _ = app_for_main.emit("elo-overlay-input-ready", true);
                }
            } else {
                if let Some(overlay_win) = app_for_main.get_webview_window("elo-overlay") {
                    let _ = overlay_win.set_focusable(false);
                    let _ = overlay_win.set_ignore_cursor_events(true);
                    IGNORING_CURSOR.store(true, Ordering::Relaxed);
                }
                // Hand focus back to the app the user was typing in, as macOS does, so their next
                // keystrokes do not land in the overlay.
                restore_windows_input_target();
            }
        });
    }
}

/// The foreground window (outside Elocutio) when the overlay took keyboard focus.
#[cfg(target_os = "windows")]
static WINDOWS_INPUT_TARGET: std::sync::atomic::AtomicIsize =
    std::sync::atomic::AtomicIsize::new(0);

/// Records the current foreground window so focus can return to it, unless it belongs to
/// Elocutio itself (the overlay may already hold focus).
#[cfg(target_os = "windows")]
fn remember_windows_input_target() {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

    let foreground = unsafe { GetForegroundWindow() };
    if foreground.0.is_null() {
        return;
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(foreground, Some(&mut pid)) };
    if pid != 0 && pid != std::process::id() {
        WINDOWS_INPUT_TARGET.store(foreground.0 as isize, Ordering::SeqCst);
    }
}

/// Returns keyboard focus to the window recorded by [`remember_windows_input_target`].
#[cfg(target_os = "windows")]
fn restore_windows_input_target() {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{IsWindow, SetForegroundWindow};

    let target = WINDOWS_INPUT_TARGET.swap(0, Ordering::SeqCst);
    if target == 0 {
        return;
    }
    let hwnd = HWND(target as *mut std::ffi::c_void);
    if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        let _ = unsafe { SetForegroundWindow(hwnd) };
    }
}

/// Sets whether the `"elo"` overlay service is active.
pub fn set_running(enabled: bool) {
    OVERLAY_RUNNING.store(enabled, Ordering::Relaxed);
    let mut guard = lock_state();
    guard.snapshot.service_enabled = enabled;
    if !enabled {
        guard.snapshot.field_active = false;
        guard.snapshot.alerts.clear();
        guard.frontend_card_rect = None;
    }
    if let Some(tx) = &guard.command_tx {
        let _ = tx.send(OverlayCommand::RefreshNow);
    }
}

/// Returns the latest `"elo"` overlay snapshot.
pub fn current_snapshot() -> EloOverlaySnapshot {
    lock_state().snapshot.clone()
}

/// Takes any pending studio launch state (requested tab or imported text).
pub fn take_studio_launch_state() -> StudioLaunchState {
    std::mem::take(&mut lock_state().studio_launch)
}

/// Sets the studio launch state before opening the main window.
pub fn set_studio_launch_state(tab: Option<String>, import_focused_text: bool) {
    let mut guard = lock_state();
    let (imported_text, imported_app_name) =
        if import_focused_text && !guard.snapshot.source_text.trim().is_empty() {
            (
                Some(guard.snapshot.source_text.clone()),
                Some(guard.snapshot.app_name.clone()),
            )
        } else {
            (None, None)
        };
    guard.studio_launch = StudioLaunchState {
        requested_tab: tab,
        imported_text,
        imported_app_name,
    };
}

/// Updates the interactive hit regions reported by the `"elo-overlay"` frontend.
pub fn update_interactive_regions(
    widget_rect: Option<EloRect>,
    card_rect: Option<EloRect>,
    is_dragging: bool,
) {
    {
        let mut guard = lock_state();
        if guard.frontend_card_rect.is_some() != card_rect.is_some() {
            eprintln!("elo overlay card_rect updated: {:?}", card_rect);
        }
        guard.frontend_widget_rect = widget_rect;
        guard.frontend_card_rect = card_rect;
        guard.is_dragging = is_dragging;
    }
    if is_dragging && let Some(app) = OVERLAY_APP.get() {
        set_window_ignore_cursor(app, false);
    }
}

/// Opens the main Elocutio Studio window and records the requested tab/imported text.
pub fn open_studio_window(tab: Option<String>, import_focused_text: bool) -> Result<(), String> {
    set_studio_launch_state(tab, import_focused_text);
    let Some(app) = OVERLAY_APP.get() else {
        return Err("AppHandle not initialized.".to_string());
    };
    crate::windows::show_settings_window(app).map_err(|e| e.to_string())
}

/// Sends a command to the overlay loop thread.
fn send_command(command: OverlayCommand) -> Result<(), String> {
    let tx = lock_state()
        .command_tx
        .clone()
        .ok_or_else(|| "Overlay worker is not running.".to_string())?;
    tx.send(command)
        .map_err(|_| "The overlay worker stopped before it received the command.".to_string())
}

/// Sends an ApplyAlert command to the overlay worker thread.
pub fn request_apply_alert(alert_id: String, suggestion_index: usize) -> Result<bool, String> {
    send_command(OverlayCommand::ApplyAlert {
        alert_id,
        suggestion_index,
    })
    .map_err(|e| format!("Failed to send apply command: {e}"))?;
    Ok(true)
}

/// Sends a DismissAlert command to the overlay worker thread.
pub fn request_dismiss_alert(alert_id: String) -> Result<bool, String> {
    send_command(OverlayCommand::DismissAlert { alert_id })
        .map_err(|e| format!("Failed to send dismiss command: {e}"))?;
    Ok(true)
}

/// Sends a ReplaceFieldText command to the overlay worker thread to replace the entire field text.
pub fn request_replace_field_text(new_text: String) -> Result<bool, String> {
    send_command(OverlayCommand::ReplaceFieldText { new_text })
        .map_err(|e| format!("Failed to send replace command: {e}"))?;
    Ok(true)
}

/// Triggers an immediate re-poll on the overlay worker thread.
/// Asks the overlay loop to replace a whole sentence with its correction.
pub fn request_apply_sentence_fix(fix_id: String) -> Result<bool, String> {
    send_command(OverlayCommand::ApplySentenceFix { fix_id })?;
    Ok(true)
}

/// Asks the overlay loop to dismiss every alert in a sentence correction.
pub fn request_dismiss_sentence_fix(fix_id: String) -> Result<bool, String> {
    send_command(OverlayCommand::DismissSentenceFix { fix_id })?;
    Ok(true)
}

/// Asks the overlay loop to replace the selected text (a rewrite of the selection).
pub fn request_replace_selection(
    char_start: usize,
    char_end: usize,
    original: String,
    new_text: String,
) -> Result<bool, String> {
    send_command(OverlayCommand::ReplaceSelection {
        char_start,
        char_end,
        original,
        new_text,
    })?;
    Ok(true)
}

pub fn request_refresh() {
    let _ = send_command(OverlayCommand::RefreshNow);
}

/// Creates the transparent always-on-top `"elo-overlay"` window and starts the background
/// polling and hit-testing threads.
pub fn start(
    app: AppHandle,
    config: Arc<AsyncMutex<Config>>,
    suggestion_count: Arc<crate::config::SuggestionCount>,
) {
    let _ = OVERLAY_APP.set(app.clone());
    let enabled = config
        .try_lock()
        .map(|cfg| cfg.highlighter_service_enabled)
        .unwrap_or(true);
    OVERLAY_RUNNING.store(enabled, Ordering::Relaxed);
    lock_state().snapshot.service_enabled = enabled;

    if let Err(err) = ensure_overlay_window(&app) {
        tracing::error!("Could not create elo-overlay window: {err}");
    }

    let _ = LOOP_CONTEXT.set(LoopContext {
        app: app.clone(),
        config,
        suggestion_count,
    });

    // Hit-testing gets its own thread so the overlay's click-through state never waits on the
    // polling loop, which can stall in Accessibility calls to a slow target app.
    let hit_test_app = app.clone();
    let give_up_app = app.clone();
    if let Err(error) = spawn_supervised(
        "elocutio-elo-overlay-hittest",
        move || run_hit_test_loop(&hit_test_app),
        // Without hit-testing nothing would switch the overlay back to click-through.
        move || set_window_ignore_cursor(&give_up_app, true),
    ) {
        tracing::error!("Could not start the elo-overlay hit-test thread: {error}");
    }

    if let Err(error) = spawn_overlay_loop() {
        tracing::error!("Could not start the elo-overlay loop: {error}");
    }
}

/// Spawns a thread that runs `body` again after a panic, with backoff, up to
/// [`MAX_THREAD_RESTARTS`] times; then it runs `on_give_up` and exits. `body` returning
/// normally ends the thread.
fn spawn_supervised(
    name: &str,
    body: impl Fn() + Send + 'static,
    on_give_up: impl FnOnce() + Send + 'static,
) -> std::io::Result<thread::JoinHandle<()>> {
    let thread_name = name.to_string();
    thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            let mut restarts = 0u32;
            loop {
                match panic::catch_unwind(AssertUnwindSafe(&body)) {
                    Ok(()) => return,
                    Err(payload) => {
                        restarts += 1;
                        let message = payload
                            .downcast_ref::<&str>()
                            .map(|s| (*s).to_string())
                            .or_else(|| payload.downcast_ref::<String>().cloned())
                            .unwrap_or_else(|| "unknown panic".to_string());
                        if restarts > MAX_THREAD_RESTARTS {
                            tracing::error!(
                                "{thread_name} panicked {restarts} times; giving up: {message}"
                            );
                            on_give_up();
                            return;
                        }
                        tracing::error!(
                            "{thread_name} panicked; restarting (attempt {restarts}): {message}"
                        );
                        thread::sleep(restart_backoff(restarts));
                    }
                }
            }
        })
}

/// Delay before the `restarts`-th restart: 250 ms doubling up to 8 s.
fn restart_backoff(restarts: u32) -> Duration {
    Duration::from_millis(250u64.saturating_mul(1 << restarts.saturating_sub(1).min(5)))
}

/// Starts a new generation of the polling loop, superseding any older loop thread.
fn spawn_overlay_loop() -> Result<(), String> {
    let context = LOOP_CONTEXT
        .get()
        .ok_or_else(|| "The overlay has not been started yet.".to_string())?;
    let generation = LOOP_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;

    // Replacing the sender disconnects an older loop's receiver, which also makes it exit.
    let (command_tx, command_rx) = mpsc::channel::<OverlayCommand>();
    lock_state().command_tx = Some(command_tx);
    heartbeat();

    let app = context.app.clone();
    let config = context.config.clone();
    let suggestion_count = context.suggestion_count.clone();
    let command_rx = StdMutex::new(command_rx);
    spawn_supervised(
        "elocutio-elo-overlay-loop",
        move || {
            if LOOP_GENERATION.load(Ordering::SeqCst) != generation {
                return;
            }
            heartbeat();
            let command_rx = command_rx.lock().unwrap_or_else(PoisonError::into_inner);
            run_overlay_loop(&app, &config, &suggestion_count, &command_rx, generation);
        },
        // Report the loop dead at once so the watchdog can start a fresh one.
        move || {
            if LOOP_GENERATION.load(Ordering::SeqCst) == generation {
                LOOP_HEARTBEAT_MS.store(0, Ordering::Relaxed);
            }
        },
    )
    .map_err(|error| {
        LOOP_HEARTBEAT_MS.store(0, Ordering::Relaxed);
        format!("could not spawn the overlay loop thread: {error}")
    })?;
    Ok(())
}

/// Builds and configures the transparent, non-activating, always-on-top `"elo-overlay"` window.
pub fn ensure_overlay_window(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    if let Some(existing) = app.get_webview_window("elo-overlay") {
        return Ok(existing);
    }

    #[cfg(target_os = "windows")]
    let WindowsMonitorBounds {
        logical: (mon_x, mon_y, mon_w, mon_h, main_h),
        physical: phys_rect,
    } = resolve_windows_monitor_bounds(app, None, None);
    #[cfg(not(target_os = "windows"))]
    let (mon_x, mon_y, mon_w, mon_h, main_h) = active_display_quartz_bounds(app, None, None);
    {
        let mut guard = lock_state();
        guard.monitor_origin = (mon_x, mon_y);
        guard.monitor_size = (mon_w, mon_h);
        guard.main_display_height = main_h;
        #[cfg(target_os = "windows")]
        {
            guard.physical_monitor_rect = phys_rect;
        }
    }

    let builder = WebviewWindowBuilder::new(
        app,
        "elo-overlay",
        WebviewUrl::App("index.html#elo-overlay".into()),
    )
    .title("elo")
    .position(mon_x, mon_y)
    .inner_size(mon_w, mon_h)
    .transparent(true)
    .decorations(false)
    .always_on_top(true)
    .skip_taskbar(true)
    .focused(false)
    .accept_first_mouse(true)
    .resizable(false)
    .shadow(false)
    .visible(false);

    #[cfg(target_os = "windows")]
    let builder = builder.focusable(false);

    let window = builder.build()?;

    let _ = window.set_ignore_cursor_events(true);
    IGNORING_CURSOR.store(true, Ordering::Relaxed);

    #[cfg(target_os = "macos")]
    {
        let _ = window.show();
        configure_macos_overlay_nswindow(app, &window, mon_x, mon_y, mon_w, mon_h, main_h);
    }
    #[cfg(target_os = "windows")]
    configure_windows_overlay_hwnd(
        app,
        &window,
        phys_rect.0,
        phys_rect.1,
        phys_rect.2,
        phys_rect.3,
    );
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = window.show();

    Ok(window)
}

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CGPointRaw {
    x: f64,
    y: f64,
}

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CGSizeRaw {
    width: f64,
    height: f64,
}

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CGRectRaw {
    origin: CGPointRaw,
    size: CGSizeRaw,
}

#[cfg(target_os = "macos")]
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceButtonState(state_id: u32, button: u32) -> bool;
    fn CGMainDisplayID() -> u32;
    fn CGGetActiveDisplayList(
        max_displays: u32,
        active_displays: *mut u32,
        display_count: *mut u32,
    ) -> i32;
    fn CGDisplayBounds(display: u32) -> CGRectRaw;
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn objc_getClass(name: *const std::ffi::c_char) -> *mut std::ffi::c_void;
    fn class_replaceMethod(
        cls: *mut std::ffi::c_void,
        name: objc2::runtime::Sel,
        imp: unsafe extern "C" fn(
            *mut objc2_app_kit::NSWindow,
            objc2::runtime::Sel,
        ) -> objc2::runtime::Bool,
        types: *const std::ffi::c_char,
    ) -> *const std::ffi::c_void;
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn nswindow_is_nonactivating_panel(
    this: *mut objc2_app_kit::NSWindow,
    _cmd: objc2::runtime::Sel,
) -> objc2::runtime::Bool {
    if this.is_null() {
        return objc2::runtime::Bool::NO;
    }
    let level = unsafe { (*this).level() };
    if level == 25 {
        objc2::runtime::Bool::YES
    } else {
        objc2::runtime::Bool::NO
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn nswindow_can_become_key(
    this: *mut objc2_app_kit::NSWindow,
    _cmd: objc2::runtime::Sel,
) -> objc2::runtime::Bool {
    if this.is_null() {
        return objc2::runtime::Bool::NO;
    }
    let level = unsafe { (*this).level() };
    if level == 25 {
        if OVERLAY_INPUT_FOCUSED.load(Ordering::Relaxed) {
            objc2::runtime::Bool::YES
        } else {
            objc2::runtime::Bool::NO
        }
    } else if OVERLAY_INPUT_FOCUSED.load(Ordering::Relaxed) {
        objc2::runtime::Bool::NO
    } else {
        objc2::runtime::Bool::YES
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn nswindow_can_become_main(
    this: *mut objc2_app_kit::NSWindow,
    _cmd: objc2::runtime::Sel,
) -> objc2::runtime::Bool {
    if this.is_null() {
        return objc2::runtime::Bool::NO;
    }
    let level = unsafe { (*this).level() };
    if level == 25 || OVERLAY_INPUT_FOCUSED.load(Ordering::Relaxed) {
        objc2::runtime::Bool::NO
    } else {
        objc2::runtime::Bool::YES
    }
}

/// Returns `(mon_x, mon_y, mon_w, mon_h, main_display_height)` in global Quartz coordinates
/// for the display containing `target_rect` (or `fallback_cursor`, or the main display).
#[cfg(target_os = "macos")]
fn active_display_quartz_bounds(
    _app: &AppHandle,
    target_rect: Option<Rect>,
    fallback_cursor: Option<egui::Pos2>,
) -> (f64, f64, f64, f64, f64) {
    let main_id = unsafe { CGMainDisplayID() };
    let main_bounds = unsafe { CGDisplayBounds(main_id) };
    let main_h = main_bounds.size.height.max(600.0);

    let mut displays = [0u32; 16];
    let mut count = 0u32;
    let err = unsafe { CGGetActiveDisplayList(16, displays.as_mut_ptr(), &mut count) };
    let display_slice = if err == 0 && count > 0 {
        &displays[..(count as usize).min(16)]
    } else {
        std::slice::from_ref(&main_id)
    };

    let all_bounds: Vec<Rect> = display_slice
        .iter()
        .map(|&id| {
            let b = unsafe { CGDisplayBounds(id) };
            Rect {
                x: b.origin.x,
                y: b.origin.y,
                width: b.size.width.max(800.0),
                height: b.size.height.max(600.0),
            }
        })
        .collect();

    if let Some(target) = target_rect {
        let cx = target.x + target.width * 0.5;
        let cy = target.y + target.height * 0.5;
        if let Some(found) = all_bounds
            .iter()
            .copied()
            .find(|b| cx >= b.x && cx <= b.x + b.width && cy >= b.y && cy <= b.y + b.height)
        {
            return (found.x, found.y, found.width, found.height, main_h);
        }
        // Fallback to largest intersection area with target_rect
        let mut best: Option<(f64, Rect)> = None;
        for b in &all_bounds {
            if let Some(inter) = target.intersection(*b) {
                let area = inter.width * inter.height;
                if best.is_none_or(|(best_area, _)| area > best_area) {
                    best = Some((area, *b));
                }
            }
        }
        if let Some((_, b)) = best {
            return (b.x, b.y, b.width, b.height, main_h);
        }
    }

    if let Some(cursor) = fallback_cursor {
        let cx = f64::from(cursor.x);
        let cy = f64::from(cursor.y);
        if let Some(found) = all_bounds
            .iter()
            .copied()
            .find(|b| cx >= b.x && cx <= b.x + b.width && cy >= b.y && cy <= b.y + b.height)
        {
            return (found.x, found.y, found.width, found.height, main_h);
        }
    }

    (
        main_bounds.origin.x,
        main_bounds.origin.y,
        main_bounds.size.width.max(800.0),
        main_bounds.size.height.max(600.0),
        main_h,
    )
}

/// Converts a monitor rectangle in physical pixels to the logical coordinates the Windows broker
#[cfg(target_os = "windows")]
static LAST_WINDOWS_MONITOR: StdMutex<Option<WindowsMonitorBounds>> = StdMutex::new(None);

/// The DPI scale of a monitor (1.0 at 96 DPI).
#[cfg(target_os = "windows")]
fn windows_monitor_scale(hmon: windows::Win32::Graphics::Gdi::HMONITOR) -> f64 {
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};

    let (mut dpi_x, mut dpi_y) = (0u32, 0u32);
    let _ = unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
    if dpi_x > 0 {
        f64::from(dpi_x) / 96.0
    } else {
        1.0
    }
}

/// The scale the Windows broker divided field and cursor coordinates by: that of the monitor
/// holding the foreground window.
#[cfg(target_os = "windows")]
fn windows_foreground_scale() -> f64 {
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

    let hmon = unsafe { MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTONEAREST) };
    windows_monitor_scale(hmon)
}

/// The physical pixel rectangle for overlay bounds produced by `active_display_quartz_bounds`.
#[cfg(target_os = "windows")]
fn windows_physical_bounds(mon_x: f64, mon_y: f64, mon_w: f64, mon_h: f64) -> (i32, i32, i32, i32) {
    let close = |a: f64, b: f64| (a - b).abs() < 0.5;
    let last = *LAST_WINDOWS_MONITOR
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(bounds) = last {
        let (lx, ly, lw, lh, _) = bounds.logical;
        if close(lx, mon_x) && close(ly, mon_y) && close(lw, mon_w) && close(lh, mon_h) {
            return bounds.physical;
        }
    }
    let scale = windows_foreground_scale();
    (
        (mon_x * scale).round() as i32,
        (mon_y * scale).round() as i32,
        (mon_w * scale).round() as i32,
        (mon_h * scale).round() as i32,
    )
}

/// The bounds of the monitor holding the target field (or the cursor), in the same logical
/// units the Windows broker uses for field rectangles and the cursor.
///
/// Monitor rectangles from `GetMonitorInfoW` are physical pixels, while the broker divides
/// physical coordinates by the foreground monitor's DPI scale. Mixing the two misplaces
/// underlines on any scaled monitor that is not at the desktop origin, so the physical
/// rectangle is converted here and kept for `SetWindowPos`.
#[cfg(target_os = "windows")]
#[derive(Clone, Copy)]
struct WindowsMonitorBounds {
    logical: (f64, f64, f64, f64, f64),
    physical: (i32, i32, i32, i32),
}

#[cfg(target_os = "windows")]
fn resolve_windows_monitor_bounds(
    app: &AppHandle,
    target_rect: Option<Rect>,
    fallback_cursor: Option<egui::Pos2>,
) -> WindowsMonitorBounds {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
        MonitorFromPoint, MonitorFromWindow,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

    let fg_hwnd = unsafe { GetForegroundWindow() };
    let fg_hmon = if !fg_hwnd.0.is_null() {
        Some(unsafe { MonitorFromWindow(fg_hwnd, MONITOR_DEFAULTTONEAREST) })
    } else {
        None
    };

    let broker_scale = windows_foreground_scale();
    let to_physical = |value: f64| (value * broker_scale).round() as i32;
    let hmon = if let Some(target) = target_rect {
        let pt = POINT {
            x: to_physical(target.x + target.width * 0.5),
            y: to_physical(target.y + target.height * 0.5),
        };
        unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) }
    } else if let Some(cursor) = fallback_cursor {
        let pt = POINT {
            x: to_physical(f64::from(cursor.x)),
            y: to_physical(f64::from(cursor.y)),
        };
        unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) }
    } else {
        fg_hmon.unwrap_or_else(|| unsafe {
            MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)
        })
    };

    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool() {
        let physical = (
            mi.rcMonitor.left,
            mi.rcMonitor.top,
            (mi.rcMonitor.right - mi.rcMonitor.left).max(1),
            (mi.rcMonitor.bottom - mi.rcMonitor.top).max(1),
        );
        let (lx, ly, lw, lh) = physical_to_logical_monitor_rect(
            physical.0,
            physical.1,
            physical.2,
            physical.3,
            windows_monitor_scale(hmon),
        );
        let bounds = WindowsMonitorBounds {
            logical: (lx, ly, lw, lh, lh),
            physical,
        };
        *LAST_WINDOWS_MONITOR
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(bounds);
        bounds
    } else if let Ok(Some(monitor)) = app.primary_monitor() {
        let scale = monitor.scale_factor().max(1.0);
        let pos = monitor.position();
        let size = monitor.size();
        let (lx, ly, lw, lh) = physical_to_logical_monitor_rect(
            pos.x,
            pos.y,
            i32::try_from(size.width).unwrap_or(1920),
            i32::try_from(size.height).unwrap_or(1080),
            scale,
        );
        WindowsMonitorBounds {
            logical: (lx, ly, lw, lh, lh),
            physical: (
                pos.x,
                pos.y,
                i32::try_from(size.width).unwrap_or(1920),
                i32::try_from(size.height).unwrap_or(1080),
            ),
        }
    } else {
        WindowsMonitorBounds {
            logical: (0.0, 0.0, 1920.0, 1080.0, 1080.0),
            physical: (0, 0, 1920, 1080),
        }
    }
}

/// Converts a monitor work area (`rcWork`, physical pixels) into overlay-local logical
/// coordinates: the same units as `mon_x`/`mon_y` and the alert rectangles.
#[cfg(any(target_os = "windows", test))]
fn overlay_work_area_from_physical(
    work_physical: (i32, i32, i32, i32),
    scale: f64,
    mon_x: f64,
    mon_y: f64,
) -> EloRect {
    let (left, top, width, height) = work_physical;
    let (x, y, w, h) = physical_to_logical_monitor_rect(left, top, width, height, scale);
    EloRect {
        x: x - mon_x,
        y: y - mon_y,
        width: w.max(320.0),
        height: h.max(240.0),
    }
}

#[cfg(target_os = "windows")]
fn active_display_work_area(
    target_rect: Option<Rect>,
    fallback_cursor: Option<egui::Pos2>,
    mon_x: f64,
    mon_y: f64,
    mon_w: f64,
    mon_h: f64,
) -> EloRect {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    };

    // The field rectangle and cursor are logical (physical ÷ the foreground monitor's scale),
    // so map them back to physical pixels before asking which monitor they are on.
    let broker_scale = windows_foreground_scale();
    let to_physical = |value: f64| (value * broker_scale).round() as i32;
    let pt = if let Some(target) = target_rect {
        POINT {
            x: to_physical(target.x + target.width * 0.5),
            y: to_physical(target.y + target.height * 0.5),
        }
    } else if let Some(cursor) = fallback_cursor {
        POINT {
            x: to_physical(f64::from(cursor.x)),
            y: to_physical(f64::from(cursor.y)),
        }
    } else {
        POINT { x: 0, y: 0 }
    };

    let hmon = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool() {
        overlay_work_area_from_physical(
            (
                mi.rcWork.left,
                mi.rcWork.top,
                mi.rcWork.right - mi.rcWork.left,
                mi.rcWork.bottom - mi.rcWork.top,
            ),
            windows_monitor_scale(hmon),
            mon_x,
            mon_y,
        )
    } else {
        EloRect {
            x: 0.0,
            y: 0.0,
            width: mon_w,
            height: mon_h,
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn active_display_work_area(
    _target_rect: Option<Rect>,
    _fallback_cursor: Option<egui::Pos2>,
    _mon_x: f64,
    _mon_y: f64,
    mon_w: f64,
    mon_h: f64,
) -> EloRect {
    EloRect {
        x: 0.0,
        y: 0.0,
        width: mon_w,
        height: mon_h,
    }
}

/// Places a hover popover cleanly below `span_rect`, or flips it strictly above `span_rect`
/// when near the bottom of `work_area`, ensuring zero overlap with the underlined word.
pub fn compute_popover_rect(
    span_rect: EloRect,
    popover_width: f64,
    popover_height: f64,
    work_area: EloRect,
    vertical_gap: f64,
) -> EloRect {
    let edge_pad = 12.0;
    let gap = vertical_gap.max(6.0);
    let min_x = work_area.x + edge_pad;
    let max_x = (work_area.x + work_area.width - popover_width - edge_pad).max(min_x);
    let x = span_rect.x.clamp(min_x, max_x);

    let below_y = span_rect.y + span_rect.height + gap;
    let work_bottom = work_area.y + work_area.height - edge_pad;
    let y = if below_y + popover_height <= work_bottom {
        below_y
    } else {
        let min_y = work_area.y + edge_pad;
        (span_rect.y - popover_height - gap).max(min_y)
    };

    EloRect {
        x,
        y,
        width: popover_width,
        height: popover_height,
    }
}

/// Whether the polling loop should freeze snapshot updates while the user interacts with the
/// overlay. On Windows, hovering or viewing a card does not freeze polling so typing in the
/// active editor can still dismiss the popover immediately; macOS keeps its original freeze.
fn should_freeze_overlay_snapshot(
    is_windows: bool,
    is_dragging: bool,
    cursor_over_interactive: bool,
    has_open_card: bool,
    input_focused: bool,
) -> bool {
    if is_windows {
        is_dragging || input_focused
    } else {
        is_dragging || cursor_over_interactive || has_open_card || input_focused
    }
}

/// Dismisses any open hover popover when the focused field's text buffer changes (Windows only).
fn dismiss_popover_on_text_change(
    is_windows: bool,
    state: &mut SharedOverlayState,
    prev_text_hash: Option<u64>,
    new_text_hash: Option<u64>,
) -> bool {
    if is_windows && prev_text_hash.is_some() && new_text_hash != prev_text_hash {
        state.frontend_card_rect.take().is_some()
    } else {
        false
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn active_display_quartz_bounds(
    app: &AppHandle,
    _target_rect: Option<Rect>,
    _fallback_cursor: Option<egui::Pos2>,
) -> (f64, f64, f64, f64, f64) {
    if let Ok(Some(monitor)) = app.primary_monitor() {
        let scale = monitor.scale_factor().max(1.0);
        let pos = monitor.position();
        let size = monitor.size();
        let w = (f64::from(size.width) / scale).max(800.0);
        let h = (f64::from(size.height) / scale).max(600.0);
        (f64::from(pos.x) / scale, f64::from(pos.y) / scale, w, h, h)
    } else {
        (0.0, 0.0, 1728.0, 1117.0, 1117.0)
    }
}

#[cfg(target_os = "macos")]
fn is_left_mouse_button_down() -> bool {
    // kCGEventSourceStateCombinedSessionState = 0, kCGMouseButtonLeft = 0
    unsafe { CGEventSourceButtonState(0, 0) }
}

#[cfg(target_os = "windows")]
fn is_left_mouse_button_down() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
    (unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } as u16 & 0x8000) != 0
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn is_left_mouse_button_down() -> bool {
    false
}

#[cfg(target_os = "macos")]
fn install_nonactivating_panel_hook(ns_window: &objc2_app_kit::NSWindow) {
    use objc2::{msg_send, sel};
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| unsafe {
        let ns_win_cls = objc_getClass(c"NSWindow".as_ptr());
        if !ns_win_cls.is_null() {
            let _ = class_replaceMethod(
                ns_win_cls,
                sel!(_isNonactivatingPanel),
                nswindow_is_nonactivating_panel,
                c"B@:".as_ptr(),
            );
        }
        let tao_cls: *mut std::ffi::c_void = msg_send![ns_window, class];
        if !tao_cls.is_null() {
            let _ = class_replaceMethod(
                tao_cls,
                sel!(_isNonactivatingPanel),
                nswindow_is_nonactivating_panel,
                c"B@:".as_ptr(),
            );
            let _ = class_replaceMethod(
                tao_cls,
                sel!(canBecomeKeyWindow),
                nswindow_can_become_key,
                c"B@:".as_ptr(),
            );
            let _ = class_replaceMethod(
                tao_cls,
                sel!(canBecomeMainWindow),
                nswindow_can_become_main,
                c"B@:".as_ptr(),
            );
        }
    });
}

#[cfg(target_os = "macos")]
fn configure_macos_overlay_nswindow(
    app: &AppHandle,
    window: &WebviewWindow,
    mon_x: f64,
    mon_y: f64,
    mon_w: f64,
    mon_h: f64,
    main_h: f64,
) {
    let win = window.clone();
    let _ = app.run_on_main_thread(move || {
        use objc2::rc::Retained;
        use objc2::{msg_send, sel};
        use objc2_app_kit::{NSWindow, NSWindowCollectionBehavior};
        use objc2_foundation::{NSPoint, NSRect, NSSize};

        let Ok(ns_win_ptr) = win.ns_window() else {
            return;
        };
        let Some(ns_window) = (unsafe { Retained::retain(ns_win_ptr as *mut NSWindow) }) else {
            return;
        };

        install_nonactivating_panel_hook(&ns_window);

        // Prevent clicking on the overlay from activating Elocutio or raising the Studio window
        // in front of the target app.
        unsafe {
            let responds: bool =
                msg_send![&*ns_window, respondsToSelector: sel!(_setPreventsActivation:)];
            if responds {
                let _: () = msg_send![&*ns_window, _setPreventsActivation: true];
            }
        }

        // NSStatusWindowLevel (25) floats above normal application windows and full-screen spaces
        // without stealing key focus. Setting level=25 before setCollectionBehavior causes
        // _isNonactivatingPanel to return YES so WindowServer joins full-screen spaces.
        ns_window.setLevel(25);
        ns_window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        ns_window.setOpaque(false);
        ns_window.setHasShadow(false);
        ns_window.setMovable(false);

        let appkit_x = mon_x;
        let appkit_y = main_h - (mon_y + mon_h);
        let frame = NSRect::new(NSPoint::new(appkit_x, appkit_y), NSSize::new(mon_w, mon_h));
        ns_window.setFrame_display(frame, true);
        ns_window.orderFrontRegardless();
    });
}

#[cfg(target_os = "macos")]
fn sync_overlay_window_to_display(
    app: &AppHandle,
    mon_x: f64,
    mon_y: f64,
    mon_w: f64,
    mon_h: f64,
    main_h: f64,
    force_order_front: bool,
) {
    let mut needs_update = force_order_front;
    {
        let mut guard = lock_state();
        let changed = (guard.monitor_origin.0 - mon_x).abs() > 0.5
            || (guard.monitor_origin.1 - mon_y).abs() > 0.5
            || (guard.monitor_size.0 - mon_w).abs() > 0.5
            || (guard.monitor_size.1 - mon_h).abs() > 0.5
            || (guard.main_display_height - main_h).abs() > 0.5;
        if changed {
            guard.monitor_origin = (mon_x, mon_y);
            guard.monitor_size = (mon_w, mon_h);
            guard.main_display_height = main_h;
            needs_update = true;
            eprintln!(
                "elo overlay display synced: quartz=({mon_x}, {mon_y}, {mon_w}x{mon_h}) main_h={main_h}"
            );
        }
    }

    if !needs_update {
        return;
    }

    let Some(win) = app.get_webview_window("elo-overlay") else {
        return;
    };
    let _ = app.run_on_main_thread(move || {
        use objc2::rc::Retained;
        use objc2_app_kit::NSWindow;
        use objc2_foundation::{NSPoint, NSRect, NSSize};

        let Ok(ns_win_ptr) = win.ns_window() else {
            return;
        };
        let Some(ns_window) = (unsafe { Retained::retain(ns_win_ptr as *mut NSWindow) }) else {
            return;
        };

        let appkit_x = mon_x;
        let appkit_y = main_h - (mon_y + mon_h);
        let frame = NSRect::new(NSPoint::new(appkit_x, appkit_y), NSSize::new(mon_w, mon_h));
        let cur = ns_window.frame();
        if (cur.origin.x - frame.origin.x).abs() > 0.5
            || (cur.origin.y - frame.origin.y).abs() > 0.5
            || (cur.size.width - frame.size.width).abs() > 0.5
            || (cur.size.height - frame.size.height).abs() > 0.5
        {
            ns_window.setFrame_display(frame, true);
        }
        ns_window.setLevel(25);
        ns_window.orderFrontRegardless();
    });
}

#[cfg(target_os = "windows")]
static PREV_WND_PROC: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

#[cfg(target_os = "windows")]
fn configure_windows_overlay_hwnd(
    app: &AppHandle,
    window: &WebviewWindow,
    phys_x: i32,
    phys_y: i32,
    phys_w: i32,
    phys_h: i32,
) {
    let win = window.clone();
    let _ = app.run_on_main_thread(move || {
        use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{
            CallWindowProcW, GWL_EXSTYLE, GWLP_WNDPROC, GetWindowLongPtrW, GetWindowLongW,
            HWND_TOPMOST, MA_ACTIVATE, MA_NOACTIVATE, STYLESTRUCT, SW_SHOWNOACTIVATE,
            SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowLongPtrW, SetWindowLongW,
            SetWindowPos, ShowWindow, WM_MOUSEACTIVATE, WM_STYLECHANGING, WNDPROC,
            WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        };

        let _ = win.set_focusable(false);
        let Ok(hwnd) = win.hwnd() else {
            return;
        };

        unsafe {
            let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE);
            let new_ex_style = ex_style | (WS_EX_NOACTIVATE.0 as i32) | (WS_EX_TOOLWINDOW.0 as i32);
            SetWindowLongW(hwnd, GWL_EXSTYLE, new_ex_style);

            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                phys_x,
                phys_y,
                phys_w,
                phys_h,
                SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );

            unsafe extern "system" fn overlay_subclass_proc(
                hwnd: HWND,
                msg: u32,
                wparam: WPARAM,
                lparam: LPARAM,
            ) -> LRESULT {
                if msg == WM_MOUSEACTIVATE {
                    if OVERLAY_INPUT_FOCUSED.load(Ordering::SeqCst) {
                        LRESULT(MA_ACTIVATE as isize)
                    } else {
                        LRESULT(MA_NOACTIVATE as isize)
                    }
                } else {
                    if msg == WM_STYLECHANGING
                        && wparam.0 == (GWL_EXSTYLE.0 as usize)
                        && lparam.0 != 0
                    {
                        // tao's WindowState::apply_diff rewrites GWL_EXSTYLE from scratch when
                        // toggling WS_EX_TRANSPARENT | WS_EX_LAYERED; keep WS_EX_TOOLWINDOW
                        // (and WS_EX_NOACTIVATE while input isn't focused) intact.
                        unsafe {
                            let styles = &mut *(lparam.0 as *mut STYLESTRUCT);
                            styles.styleNew |= WS_EX_TOOLWINDOW.0;
                            if !OVERLAY_INPUT_FOCUSED.load(Ordering::Relaxed) {
                                styles.styleNew |= WS_EX_NOACTIVATE.0;
                            }
                        }
                    }
                    let prev = PREV_WND_PROC.load(Ordering::Relaxed);
                    if prev != 0 {
                        unsafe {
                            let prev_fn: WNDPROC = std::mem::transmute(prev);
                            CallWindowProcW(prev_fn, hwnd, msg, wparam, lparam)
                        }
                    } else {
                        unsafe {
                            windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(
                                hwnd, msg, wparam, lparam,
                            )
                        }
                    }
                }
            }

            // Installing the hook twice would store the hook as its own "previous" procedure and
            // recurse until the stack overflows.
            let hook = overlay_subclass_proc as *const () as usize as isize;
            if GetWindowLongPtrW(hwnd, GWLP_WNDPROC) != hook {
                let old_proc = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, hook);
                PREV_WND_PROC.store(old_proc, Ordering::SeqCst);
            }

            // Transition tao's internal WindowFlags::VISIBLE = true so set_ignore_cursor_events
            // never hides the window via ShowWindow(SW_HIDE), and keep focusable=false so
            // tao shows with SW_SHOWNOACTIVATE.
            let _ = win.show();

            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                phys_x,
                phys_y,
                phys_w,
                phys_h,
                SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            if windows_debug_enabled() {
                eprintln!(
                    "[elo-win-debug] overlay hwnd configured: phys=({phys_x}, {phys_y}, {phys_w}x{phys_h})"
                );
            }
        }
    });
}

#[cfg(target_os = "windows")]
fn sync_overlay_window_to_display(
    app: &AppHandle,
    logical_bounds: (f64, f64, f64, f64, f64),
    phys_rect: (i32, i32, i32, i32),
    force_order_front: bool,
) {
    let (mon_x, mon_y, mon_w, mon_h, main_h) = logical_bounds;
    let (phys_x, phys_y, phys_w, phys_h) = phys_rect;
    let mut needs_update = force_order_front;
    {
        let mut guard = lock_state();
        let changed = (guard.monitor_origin.0 - mon_x).abs() > 0.5
            || (guard.monitor_origin.1 - mon_y).abs() > 0.5
            || (guard.monitor_size.0 - mon_w).abs() > 0.5
            || (guard.monitor_size.1 - mon_h).abs() > 0.5
            || (guard.main_display_height - main_h).abs() > 0.5
            || guard.physical_monitor_rect != phys_rect;
        if changed {
            guard.monitor_origin = (mon_x, mon_y);
            guard.monitor_size = (mon_w, mon_h);
            guard.main_display_height = main_h;
            guard.physical_monitor_rect = phys_rect;
            needs_update = true;
            if windows_debug_enabled() {
                eprintln!(
                    "[elo-win-debug] overlay display synced: logical=({mon_x:.1}, {mon_y:.1}, {mon_w:.1}x{mon_h:.1}) phys=({phys_x}, {phys_y}, {phys_w}x{phys_h})"
                );
            }
        }
    }

    if !needs_update {
        return;
    }

    let Some(win) = app.get_webview_window("elo-overlay") else {
        return;
    };
    let (phys_x, phys_y, phys_w, phys_h) = windows_physical_bounds(mon_x, mon_y, mon_w, mon_h);
    let _ = app.run_on_main_thread(move || {
        use windows::Win32::UI::WindowsAndMessaging::{
            HWND_TOPMOST, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowPos,
            ShowWindow,
        };

        if !win.is_visible().unwrap_or(true) {
            let _ = win.show();
        }
        let Ok(hwnd) = win.hwnd() else {
            return;
        };

        unsafe {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                phys_x,
                phys_y,
                phys_w,
                phys_h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
    });
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn sync_overlay_window_to_display(
    _app: &AppHandle,
    mon_x: f64,
    mon_y: f64,
    mon_w: f64,
    mon_h: f64,
    main_h: f64,
    _force_order_front: bool,
) {
    let mut guard = lock_state();
    guard.monitor_origin = (mon_x, mon_y);
    guard.monitor_size = (mon_w, mon_h);
    guard.main_display_height = main_h;
}

fn set_window_ignore_cursor(app: &AppHandle, ignore: bool) {
    let prev = IGNORING_CURSOR.swap(ignore, Ordering::Relaxed);
    if prev != ignore
        && let Some(window) = app.get_webview_window("elo-overlay")
    {
        let _ = window.set_ignore_cursor_events(ignore);
    }
}

/// The selection widget's size: two icon buttons in a pill.
const PILL_WIDTH: f64 = 92.0;
const PILL_HEIGHT: f64 = 42.0;
/// The gap between the selection and the widget.
const PILL_GAP: f64 = 6.0;

/// Where the widget sits for a selection: just below its bottom-left corner, or above it when
/// there is no room below. Always on screen, whatever the selection geometry.
fn compute_selection_pill_rect(selection: EloRect, mon_w: f64, mon_h: f64) -> EloRect {
    let screen_max_x = (mon_w - PILL_WIDTH - 8.0).max(8.0);
    let screen_max_y = (mon_h - PILL_HEIGHT - 8.0).max(32.0);
    let below = selection.y + selection.height + PILL_GAP;
    let y = if below <= screen_max_y {
        below
    } else {
        selection.y - PILL_HEIGHT - PILL_GAP
    };
    EloRect {
        x: clamp_between(selection.x, 8.0, screen_max_x),
        y: clamp_between(y, 32.0, screen_max_y),
        width: PILL_WIDTH,
        height: PILL_HEIGHT,
    }
}

/// The sentences of `chars` as `(start, end)` char ranges, without surrounding whitespace.
///
/// A sentence ends after `.`, `!` or `?` followed by whitespace (or the end of the text), and at
/// every line break. That is deliberately simple: an abbreviation such as "e.g. this" splits a
/// sentence, which only means a sentence correction is offered for a shorter span.
fn sentence_ranges(chars: &[char]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0usize;
    let push = |start: usize, end: usize, ranges: &mut Vec<(usize, usize)>| {
        let mut s = start;
        let mut e = end;
        while s < e && chars[s].is_whitespace() {
            s += 1;
        }
        while e > s && chars[e - 1].is_whitespace() {
            e -= 1;
        }
        if s < e {
            ranges.push((s, e));
        }
    };
    for (index, &c) in chars.iter().enumerate() {
        let ends_sentence = c == '\n'
            || c == '\r'
            || (matches!(c, '.' | '!' | '?')
                && chars.get(index + 1).is_none_or(|next| next.is_whitespace()));
        if ends_sentence {
            push(start, index + 1, &mut ranges);
            start = index + 1;
        }
    }
    push(start, chars.len(), &mut ranges);
    ranges
}

/// Builds a whole-sentence correction for every sentence that holds at least two alerts with a
/// suggestion, and links those alerts to it.
///
/// The corrected sentence applies each alert's first suggestion. The diff segments come straight
/// from those edits rather than from a text diff, so they show exactly what each fix changes.
fn build_sentence_fixes(source_text: &str, alerts: &mut [EloAlert]) -> Vec<EloSentenceFix> {
    const MIN_ALERTS: usize = 2;
    let chars: Vec<char> = source_text.chars().collect();
    let mut fixes = Vec::new();

    for (start, end) in sentence_ranges(&chars) {
        let mut members: Vec<usize> = alerts
            .iter()
            .enumerate()
            .filter(|(_, alert)| {
                alert.char_start >= start
                    && alert.char_end <= end
                    && alert.char_start < alert.char_end
                    && !alert.suggestions.is_empty()
            })
            .map(|(index, _)| index)
            .collect();
        if members.len() < MIN_ALERTS {
            continue;
        }
        members.sort_by_key(|&index| alerts[index].char_start);

        let mut segments: Vec<EloDiffSegment> = Vec::new();
        let mut push = |kind: &str, text: String| {
            if text.is_empty() {
                return;
            }
            match segments.last_mut() {
                Some(last) if last.kind == kind => last.text.push_str(&text),
                _ => segments.push(EloDiffSegment {
                    kind: kind.to_string(),
                    text,
                }),
            }
        };
        let mut cursor = start;
        let mut overlapping = false;
        for &index in &members {
            let alert = &alerts[index];
            if alert.char_start < cursor {
                overlapping = true;
                break;
            }
            push("equal", chars[cursor..alert.char_start].iter().collect());
            let original: String = chars[alert.char_start..alert.char_end].iter().collect();
            let suggestion = &alert.suggestions[0];
            match suggestion.kind.as_str() {
                // An insertion keeps the flagged text and adds after it.
                "insert_after" => {
                    let added = suggestion
                        .replacement
                        .strip_prefix(original.as_str())
                        .unwrap_or(&suggestion.replacement)
                        .to_string();
                    push("equal", original);
                    push("insert", added);
                }
                _ => {
                    push("delete", original);
                    push("insert", suggestion.replacement.clone());
                }
            }
            cursor = alert.char_end;
        }
        if overlapping {
            continue;
        }
        push("equal", chars[cursor..end].iter().collect());

        let corrected: String = segments
            .iter()
            .filter(|segment| segment.kind != "delete")
            .map(|segment| segment.text.as_str())
            .collect();
        let original: String = chars[start..end].iter().collect();
        if corrected == original {
            continue;
        }
        let id = format!("sentence:{start}:{end}");
        for &index in &members {
            alerts[index].sentence_fix_id = Some(id.clone());
        }
        fixes.push(EloSentenceFix {
            id,
            char_start: start,
            char_end: end,
            original,
            corrected,
            alert_ids: members
                .iter()
                .map(|&index| alerts[index].id.clone())
                .collect(),
            segments,
        });
    }
    fixes
}

/// Clamps `value` to `[low, high]` without ever panicking.
///
/// Unlike `f64::clamp`, an inverted range (`low > high`) or a NaN bound is not a programming
/// error here: bounds come from live screen and field geometry. An inverted range resolves to
/// `high`; a NaN bound is ignored.
fn clamp_between(value: f64, low: f64, high: f64) -> f64 {
    value.max(low).min(high)
}

fn categorize_lint_kind(
    kind: LintKind,
) -> (&'static str, &'static str, &'static str, &'static str) {
    match kind {
        LintKind::Spelling | LintKind::Typo => {
            ("correctness", "Correctness", "Spelling", "#E5484D")
        }
        LintKind::Punctuation => ("correctness", "Correctness", "Punctuation", "#E5484D"),
        LintKind::Capitalization => ("correctness", "Correctness", "Capitalization", "#E5484D"),
        LintKind::Grammar
        | LintKind::Agreement
        | LintKind::BoundaryError
        | LintKind::Eggcorn
        | LintKind::Malapropism
        | LintKind::Nonstandard
        | LintKind::WordOrder => ("correctness", "Correctness", "Grammar", "#E5484D"),
        LintKind::Redundancy | LintKind::Repetition => {
            ("clarity", "Clarity", "Conciseness", "#2563EB")
        }
        LintKind::Readability => ("clarity", "Clarity", "Readability", "#2563EB"),
        LintKind::WordChoice | LintKind::Enhancement => {
            ("engagement", "Engagement", "Vocabulary", "#10B981")
        }
        LintKind::Usage | LintKind::Regionalism => {
            ("delivery", "Delivery", "Conventions", "#7C3AED")
        }
        LintKind::Style | LintKind::Formatting | LintKind::Miscellaneous => {
            ("style", "Style guide", "Style", "#191F70")
        }
    }
}

fn extract_context_snippets(chars: &[char], start: usize, end: usize) -> (String, String) {
    let len = chars.len();
    let safe_start = start.min(len);
    let safe_end = end.min(len).max(safe_start);

    // Find sentence/line start up to 48 chars before safe_start
    let min_before = safe_start.saturating_sub(48);
    let mut before_idx = safe_start;
    while before_idx > min_before {
        let ch = chars[before_idx - 1];
        if ch == '\n' || ch == '.' || ch == '!' || ch == '?' {
            break;
        }
        before_idx -= 1;
    }
    let mut before: String = chars[before_idx..safe_start].iter().collect();
    if before_idx > 0
        && !matches!(
            chars.get(before_idx.saturating_sub(1)),
            Some('\n' | '.' | '!' | '?')
        )
    {
        before = format!("…{}", before.trim_start());
    }

    // Find sentence/line end up to 48 chars after safe_end
    let max_after = (safe_end + 48).min(len);
    let mut after_idx = safe_end;
    while after_idx < max_after {
        let ch = chars[after_idx];
        if ch == '\n' {
            break;
        }
        after_idx += 1;
        if ch == '.' || ch == '!' || ch == '?' {
            break;
        }
    }
    let mut after: String = chars[safe_end..after_idx].iter().collect();
    if after_idx < len
        && !matches!(
            chars.get(after_idx.saturating_sub(1)),
            Some('.' | '!' | '?' | '\n')
        )
    {
        after = format!("{}…", after.trim_end());
    }

    (before, after)
}

fn category_score(word_count: usize, count: usize, weight: f64) -> f64 {
    if word_count == 0 || count == 0 {
        return 100.0;
    }
    let effective_words = (word_count.max(25)) as f64;
    let rate = (count as f64 / effective_words) * 50.0;
    let exponent = -0.18 * weight * (rate + 0.6 * (count as f64).powf(0.7));
    (100.0 * exponent.exp()).clamp(15.0, 99.0)
}

fn calculate_writing_score(word_count: usize, alerts: &[EloAlert]) -> u32 {
    if word_count == 0 || alerts.is_empty() {
        return 100;
    }

    let mut correctness = 0usize;
    let mut clarity = 0usize;
    let mut engagement = 0usize;
    let mut delivery = 0usize;
    let mut style = 0usize;

    for alert in alerts {
        match alert.category.as_str() {
            "correctness" => correctness += 1,
            "clarity" => clarity += 1,
            "engagement" => engagement += 1,
            "delivery" => delivery += 1,
            _ => style += 1,
        }
    }

    let s_corr = category_score(word_count, correctness, 1.0);
    let s_clar = category_score(word_count, clarity, 0.75);
    let s_eng = category_score(word_count, engagement, 0.60);
    let s_del = category_score(word_count, delivery, 0.65);
    let s_sty = category_score(word_count, style, 0.50);

    let weighted_cat_avg =
        0.38 * s_corr + 0.22 * s_clar + 0.15 * s_eng + 0.15 * s_del + 0.10 * s_sty;

    let weighted_issues = (correctness as f64) * 1.0
        + (clarity as f64) * 0.75
        + (engagement as f64) * 0.60
        + (delivery as f64) * 0.65
        + (style as f64) * 0.50;
    let effective_words = (word_count.max(25)) as f64;
    let overall_rate = (weighted_issues / effective_words) * 50.0;
    let overall_decay = 100.0 * (-0.11 * (overall_rate + 0.55 * weighted_issues.powf(0.75))).exp();

    let combined = (0.45 * weighted_cat_avg + 0.55 * overall_decay).round() as u32;
    combined.clamp(18, 99)
}

/// The text a suggestion puts in place of the flagged span.
fn suggestion_replacement(original: &str, suggestion: &Suggestion) -> String {
    match suggestion {
        Suggestion::ReplaceWith(r) => r.iter().collect::<String>(),
        Suggestion::InsertAfter(s) => format!("{original}{}", s.iter().collect::<String>()),
        Suggestion::Remove => String::new(),
    }
}

/// Keeps the first suggestion for each equivalent replacement in card order.
pub(crate) fn deduplicate_lint_suggestions(original: &str, suggestions: &mut Vec<Suggestion>) {
    let mut seen = HashSet::new();
    suggestions.retain(|suggestion| {
        seen.insert(suggestion_replacement(original, suggestion).replace('’', "'"))
    });
}

/// The name the frontend uses for a card command.
fn card_command_name(command: crate::config::CardCommand) -> &'static str {
    use crate::config::CardCommand;
    match command {
        CardCommand::Focus => "focus",
        CardCommand::NextSuggestion => "next",
        CardCommand::PreviousSuggestion => "prev",
        CardCommand::NextReplacement => "next_repl",
        CardCommand::PreviousReplacement => "prev_repl",
        CardCommand::Accept => "accept",
        CardCommand::Dismiss => "dismiss",
        CardCommand::Close => "close",
    }
}

/// Delivers a card command to the frontend at once.
///
/// The command rides on a single snapshot event carrying a fresh `card_command_seq`. The stored
/// snapshot never holds the command, so the frontend's poll of [`current_snapshot`] cannot replay
/// a keypress.
fn emit_card_command(app: &AppHandle, command: crate::config::CardCommand) {
    let snapshot = {
        let mut guard = lock_state();
        guard.snapshot.card_command_seq = guard.snapshot.card_command_seq.wrapping_add(1);
        let mut snapshot = guard.snapshot.clone();
        snapshot.card_command = Some(card_command_name(command).to_string());
        snapshot
    };
    let _ = app.emit("elo-overlay-snapshot", &snapshot);
}

/// An order-independent fingerprint of the user dictionary's words.
///
/// The cached linter is rebuilt when this changes, which catches a word being replaced as well
/// as one being added or removed (a word count alone misses the former).
fn dictionary_fingerprint(dictionary: &harper_core::spell::MutableDictionary) -> u64 {
    use harper_core::spell::Dictionary;
    use std::hash::{Hash, Hasher};

    let mut count = 0u64;
    let mut sum = 0u64;
    for word in dictionary.words_iter() {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        word.hash(&mut hasher);
        sum = sum.wrapping_add(hasher.finish());
        count += 1;
    }
    sum ^ count.rotate_left(32)
}

/// The broker's app policy: whether Elocutio may read the given app.
///
/// The config is often locked by an async task when the broker asks. Guessing "allowed" then
/// would read apps the user blocked, so a busy config falls back to the last decision made for
/// that app, and to "not allowed" for an app not seen before.
fn integration_policy(
    config: Arc<AsyncMutex<Config>>,
) -> impl FnMut(&str) -> bool + Send + Sync + 'static {
    let mut last_known: HashMap<String, bool> = HashMap::new();
    move |bundle_id| match config.try_lock() {
        Ok(mut cfg) => {
            let enabled = cfg.resolve_integration(bundle_id);
            last_known.insert(bundle_id.to_string(), enabled);
            enabled
        }
        Err(_) => last_known.get(bundle_id).copied().unwrap_or(false),
    }
}

/// Adds a dismissed lint to the ignore list and saves the config.
///
/// The config is used right away when it is free. When an async task holds it, the update is
/// queued on the async runtime instead of being dropped, and the overlay is refreshed once it
/// lands so the dismissed underline does not linger.
fn ignore_lint_in_config(config: &Arc<AsyncMutex<Config>>, lint: Lint, source_text: String) {
    fn ignore(cfg: &mut Config, lint: &Lint, source_text: &str) {
        let dict = Config::dictionary_from_user_dictionary(cfg.mutable_dictionary.clone());
        let doc = Document::new_markdown_default(source_text, &dict);
        cfg.ignored_lints.ignore_lint(lint, &doc);
    }

    let applied_now = match config.try_lock() {
        Ok(mut cfg) => {
            ignore(&mut cfg, &lint, &source_text);
            true
        }
        Err(_) => false,
    };
    let config = config.clone();
    tauri::async_runtime::spawn(async move {
        let mut cfg = config.lock().await;
        if !applied_now {
            ignore(&mut cfg, &lint, &source_text);
        }
        let _ = cfg.save_to_system().await;
        drop(cfg);
        if !applied_now {
            request_refresh();
        }
    });
}

/// Drops an alert from the stored snapshot once it has been acted on.
fn remove_alert_from_snapshot(alert_id: &str) {
    let mut guard = lock_state();
    guard.snapshot.alerts.retain(|a| a.id != alert_id);
    if guard.snapshot.alerts.is_empty() {
        guard.frontend_card_rect = None;
    }
}

enum ActiveAlertEntry {
    BrokerLint {
        id: String,
        actionable: ActionableLint,
        suggestions: Vec<Suggestion>,
        pid: i32,
        revision: u64,
        original: String,
        context_before: String,
        context_after: String,
    },
    SpanReplacement {
        id: String,
        rule_name: String,
        category: String,
        char_start: usize,
        char_end: usize,
        original: String,
        context_before: String,
        context_after: String,
        replacements: Vec<String>,
        pid: i32,
        revision: u64,
    },
}

impl ActiveAlertEntry {
    fn id(&self) -> &str {
        match self {
            Self::BrokerLint { id, .. } | Self::SpanReplacement { id, .. } => id,
        }
    }
}

type ActiveLints = Vec<ActiveAlertEntry>;

/// Verifies that `[expected_start, expected_end)` in `live_text` still holds `expected_original`,
/// or uniquely remaps the span using surrounding context after an unrelated edit elsewhere.
pub fn verify_or_remap_span(
    live_text: &str,
    expected_start: usize,
    expected_end: usize,
    expected_original: &str,
    context_before: &str,
    context_after: &str,
) -> Option<(usize, usize)> {
    let wanted: Vec<char> = expected_original.chars().collect();
    if wanted.is_empty() {
        return None;
    }
    let chars: Vec<char> = live_text.chars().collect();
    if expected_end <= chars.len()
        && expected_start < expected_end
        && chars[expected_start..expected_end] == wanted[..]
    {
        return Some((expected_start, expected_end));
    }

    let before_tail: Vec<char> = context_before
        .chars()
        .rev()
        .take(12)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let after_head: Vec<char> = context_after.chars().take(12).collect();

    let mut matches = Vec::new();
    let len = wanted.len();
    if chars.len() < len {
        return None;
    }
    for start in 0..=chars.len() - len {
        let end = start + len;
        if chars[start..end] != wanted[..] {
            continue;
        }
        let before_ok = before_tail.is_empty()
            || (start >= before_tail.len()
                && chars[start - before_tail.len()..start] == before_tail[..]);
        let after_ok = after_head.is_empty()
            || (end + after_head.len() <= chars.len()
                && chars[end..end + after_head.len()] == after_head[..]);
        if ((!before_tail.is_empty() || !after_head.is_empty()) && (before_ok || after_ok))
            || (before_tail.is_empty() && after_head.is_empty())
        {
            matches.push((start, end));
        }
    }

    if matches.len() == 1 {
        Some(matches[0])
    } else {
        None
    }
}

fn verify_live_target(
    broker: &mut DynBroker,
    expected_pid: i32,
    expected_start: usize,
    expected_end: usize,
    expected_original: &str,
    context_before: &str,
    context_after: &str,
) -> Option<(String, usize, usize)> {
    if expected_pid > 0
        && let Some(live_pid) = broker.focused_pid()
        && live_pid != expected_pid
    {
        return None;
    }
    let live_text = broker
        .active_field_text()
        .or_else(|| broker.focused_text().ok().flatten().map(|ft| ft.text))?;
    let (start, end) = verify_or_remap_span(
        &live_text,
        expected_start,
        expected_end,
        expected_original,
        context_before,
        context_after,
    )?;
    Some((live_text, start, end))
}

/// Runs one command from the frontend. Returns whether the field should be re-read right away.
fn handle_command(
    command: OverlayCommand,
    broker: &mut DynBroker,
    active_lints: &mut ActiveLints,
    config: &Arc<AsyncMutex<Config>>,
) -> bool {
    match command {
        OverlayCommand::ApplyAlert {
            alert_id,
            suggestion_index,
        } => {
            let Some(pos) = active_lints.iter().position(|entry| entry.id() == alert_id) else {
                if windows_debug_enabled() {
                    eprintln!(
                        "[elo-win-debug] ApplyAlert ignored: alert_id={alert_id:?} not in active_lints (len={})",
                        active_lints.len()
                    );
                }
                return false;
            };
            let entry = active_lints.remove(pos);
            match entry {
                ActiveAlertEntry::BrokerLint {
                    mut actionable,
                    suggestions,
                    pid,
                    revision,
                    original,
                    context_before,
                    context_after,
                    ..
                } => {
                    let _ = revision;
                    let Some((_, _, _)) = verify_live_target(
                        broker,
                        pid,
                        actionable.lint.span.start,
                        actionable.lint.span.end,
                        &original,
                        &context_before,
                        &context_after,
                    ) else {
                        remove_alert_from_snapshot(&alert_id);
                        return true;
                    };
                    if let Some(suggestion) = suggestions
                        .get(suggestion_index)
                        .cloned()
                        .or_else(|| suggestions.first().cloned())
                    {
                        if !broker.records_accepted_edit_on_apply() {
                            let chars: Vec<char> = actionable.source_text.chars().collect();
                            let orig = actionable.lint.get_str(&chars);
                            let replacement = suggestion_replacement(&orig, &suggestion);
                            let category = actionable.lint.lint_kind.to_string();
                            let _ = crate::voice::record_accepted(&orig, &replacement, &category);
                        }
                        actionable.apply_suggestion(suggestion);
                        let _ = crate::voice::refresh_feedback();
                    }
                }
                ActiveAlertEntry::SpanReplacement {
                    rule_name,
                    category,
                    char_start,
                    char_end,
                    original,
                    context_before,
                    context_after,
                    replacements,
                    pid,
                    revision,
                    ..
                } => {
                    let _ = revision;
                    let Some((live_text, start, end)) = verify_live_target(
                        broker,
                        pid,
                        char_start,
                        char_end,
                        &original,
                        &context_before,
                        &context_after,
                    ) else {
                        remove_alert_from_snapshot(&alert_id);
                        return true;
                    };
                    if let Some(replacement) = replacements
                        .get(suggestion_index)
                        .cloned()
                        .or_else(|| replacements.first().cloned())
                    {
                        let edit = SpanEdit {
                            start,
                            end,
                            text: replacement.clone(),
                            voice_replacement: Some(replacement),
                            category,
                            rule_name: Box::leak(rule_name.into_boxed_str()),
                        };
                        if let Err(error) = broker.replace_target_span(&live_text, edit) {
                            eprintln!("Could not apply alert replacement: {error}");
                        }
                        let _ = crate::voice::refresh_feedback();
                    }
                }
            }
            if let Ok(cfg) = config.try_lock() {
                let _ = crate::personalization_db::sync_and_status(&cfg);
            }
            remove_alert_from_snapshot(&alert_id);
            true
        }
        OverlayCommand::DismissAlert { alert_id } => dismiss_alert(&alert_id, active_lints, config),
        OverlayCommand::ReplaceFieldText { new_text } => {
            if let Err(error) = broker.replace_target_text(&new_text) {
                eprintln!("Could not replace the field text: {error}");
            }
            let mut guard = lock_state();
            guard.snapshot.source_text = new_text;
            guard.snapshot.alerts.clear();
            true
        }
        OverlayCommand::ApplySentenceFix { fix_id } => {
            let fix = {
                let mut guard = lock_state();
                let found_idx = guard
                    .snapshot
                    .sentence_fixes
                    .iter()
                    .position(|fix| fix.id == fix_id);
                let fix = found_idx.map(|idx| guard.snapshot.sentence_fixes.remove(idx));
                if let Some(ref f) = fix {
                    guard
                        .snapshot
                        .alerts
                        .retain(|alert| !f.alert_ids.contains(&alert.id));
                    if guard.snapshot.alerts.is_empty() {
                        guard.frontend_card_rect = None;
                    }
                }
                fix
            };
            let Some(fix) = fix else {
                if windows_debug_enabled() {
                    eprintln!(
                        "[elo-win-debug] ApplySentenceFix ignored: fix_id={fix_id:?} not found"
                    );
                }
                return false;
            };
            active_lints.retain(|entry| !fix.alert_ids.contains(&entry.id().to_string()));
            let pid = lock_state().snapshot.pid;
            let Some((live_text, start, end)) = verify_live_target(
                broker,
                pid,
                fix.char_start,
                fix.char_end,
                &fix.original,
                "",
                "",
            ) else {
                eprintln!("Sentence changed before correction could be applied");
                return true;
            };
            let edit = SpanEdit {
                start,
                end,
                text: fix.corrected.clone(),
                voice_replacement: Some(fix.corrected.clone()),
                category: "SentenceCorrection".to_string(),
                rule_name: "SentenceCorrection",
            };
            if let Err(error) = broker.replace_target_span(&live_text, edit) {
                eprintln!("Could not apply the sentence correction: {error}");
            }
            let _ = crate::voice::refresh_feedback();
            true
        }
        OverlayCommand::DismissSentenceFix { fix_id } => {
            let alert_ids = {
                let mut guard = lock_state();
                let ids = guard
                    .snapshot
                    .sentence_fixes
                    .iter()
                    .find(|fix| fix.id == fix_id)
                    .map(|fix| fix.alert_ids.clone())
                    .unwrap_or_default();
                guard.snapshot.sentence_fixes.retain(|fix| fix.id != fix_id);
                ids
            };
            let mut changed = false;
            for alert_id in alert_ids {
                changed |= dismiss_alert(&alert_id, active_lints, config);
            }
            changed
        }
        OverlayCommand::ReplaceSelection {
            char_start,
            char_end,
            original,
            new_text,
        } => {
            let source_text = lock_state().snapshot.source_text.clone();
            let Some((start, end)) =
                locate_selection(&source_text, char_start, char_end, &original)
            else {
                eprintln!("The selection changed before the rewrite could be applied");
                return true;
            };
            let edit = SpanEdit {
                start,
                end,
                text: new_text,
                // A generative rewrite is not a correction to learn word choices from.
                voice_replacement: None,
                category: "SelectionRewrite".to_string(),
                rule_name: "SelectionRewrite",
            };
            if let Err(error) = broker.replace_target_span(&source_text, edit) {
                eprintln!("Could not apply the selection rewrite: {error}");
            }
            true
        }
        OverlayCommand::RefreshNow => true,
    }
}

/// Dismisses one alert: records the dismissal, ignores the lint from now on, and removes it from
/// the snapshot. Returns whether the alert was found.
fn dismiss_alert(
    alert_id: &str,
    active_lints: &mut ActiveLints,
    config: &Arc<AsyncMutex<Config>>,
) -> bool {
    let Some(pos) = active_lints.iter().position(|entry| entry.id() == alert_id) else {
        return false;
    };
    match active_lints.remove(pos) {
        ActiveAlertEntry::BrokerLint {
            actionable,
            suggestions,
            ..
        } => {
            let chars: Vec<char> = actionable.source_text.chars().collect();
            let original = actionable.lint.get_str(&chars);
            let category = actionable.lint.lint_kind.to_string();
            let first_repl = suggestions
                .first()
                .map(|s| suggestion_replacement(&original, s))
                .unwrap_or_default();
            let _ = crate::voice::record_dismissed(&original, &first_repl, &category);
            let _ = crate::voice::refresh_feedback();
            crate::events::record_suggestion_event(
                crate::events::EventKind::Dismissed,
                &actionable.rule_name,
                actionable.lint.span.len(),
                0,
            );
            ignore_lint_in_config(config, actionable.lint, actionable.source_text);
        }
        ActiveAlertEntry::SpanReplacement {
            rule_name,
            category,
            original,
            replacements,
            ..
        } => {
            let first_repl = replacements.first().cloned().unwrap_or_default();
            let _ = crate::voice::record_dismissed(&original, &first_repl, &category);
            let _ = crate::voice::refresh_feedback();
            crate::events::record_suggestion_event(
                crate::events::EventKind::Dismissed,
                &rule_name,
                original.chars().count(),
                0,
            );
        }
    }
    remove_alert_from_snapshot(alert_id);
    true
}

/// Where a selection the frontend saw now sits in `source_text`: at the same offsets when the
/// text there is unchanged, otherwise at the one place the selected text occurs.
fn locate_selection(
    source_text: &str,
    char_start: usize,
    char_end: usize,
    original: &str,
) -> Option<(usize, usize)> {
    let chars: Vec<char> = source_text.chars().collect();
    let wanted: Vec<char> = original.chars().collect();
    if wanted.is_empty() {
        return None;
    }
    if char_start <= char_end && chars.get(char_start..char_end) == Some(wanted.as_slice()) {
        return Some((char_start, char_end));
    }
    let mut matches = (0..=chars.len().saturating_sub(wanted.len()))
        .filter(|&position| chars[position..].starts_with(&wanted));
    let position = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some((position, position + wanted.len()))
}

/// The global cursor position in screen points.
fn global_cursor_position() -> Option<egui::Pos2> {
    #[cfg(target_os = "macos")]
    {
        use core_graphics::event::CGEvent;
        use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

        let source = CGEventSource::new(CGEventSourceStateID::CombinedSessionState).ok()?;
        let location = CGEvent::new(source).ok()?.location();
        Some(egui::pos2(location.x as f32, location.y as f32))
    }
    #[cfg(not(target_os = "macos"))]
    {
        crate::hook_cursor_position()
    }
}

/// Whether the cursor is over something the overlay must receive clicks for, plus the cursor in
/// overlay-local coordinates when it matters.
fn hit_test(state: &SharedOverlayState, cursor: Option<egui::Pos2>) -> (bool, Option<(f64, f64)>) {
    if !state.snapshot.service_enabled || !state.snapshot.field_active {
        return (false, None);
    }
    let logical = cursor.map(|cursor| {
        (
            f64::from(cursor.x) - state.monitor_origin.0,
            f64::from(cursor.y) - state.monitor_origin.1,
        )
    });
    if state.is_dragging {
        return (true, logical);
    }
    let Some((lx, ly)) = logical else {
        return (false, None);
    };

    let over_widget = state
        .frontend_widget_rect
        .or(state.snapshot.widget_rect)
        .is_some_and(|wr| wr.contains(lx, ly, 10.0));
    let over_card = state
        .frontend_card_rect
        .is_some_and(|cr| cr.contains(lx, ly, 14.0));
    let over_alert = state
        .snapshot
        .alerts
        .iter()
        .any(|a| a.rect.contains(lx, ly, 6.0));
    (over_widget || over_card || over_alert, logical)
}

/// Whether the hover popover should be visible: only when the cursor is over a
/// flagged lint span or inside the open popover card (or while dragging).
fn should_show_hover_popover(state: &SharedOverlayState, cursor: Option<egui::Pos2>) -> bool {
    if !state.snapshot.service_enabled || !state.snapshot.field_active {
        return false;
    }
    if state.is_dragging {
        return true;
    }
    let Some(cursor) = cursor else {
        return false;
    };
    let lx = f64::from(cursor.x) - state.monitor_origin.0;
    let ly = f64::from(cursor.y) - state.monitor_origin.1;
    let over_card = state
        .frontend_card_rect
        .is_some_and(|cr| cr.contains(lx, ly, 14.0));
    let over_alert = state
        .snapshot
        .alerts
        .iter()
        .any(|a| a.rect.contains(lx, ly, 6.0));
    over_card || over_alert
}

/// Keeps the overlay click-through everywhere except over the `"elo"` widget, underlined words,
/// or the open suggestion card, and turns clicks there into frontend events.
///
/// This runs on its own thread, independent of the polling loop: a target app that stalls
/// Accessibility calls must never leave the overlay stuck clickable over that app.
fn run_hit_test_loop(app: &AppHandle) {
    let mut prev_mouse_down = false;
    let mut press_origin: Option<(f64, f64)> = None;
    let mut hover_outside_since: Option<Instant> = None;
    let mut was_hover_active = false;

    loop {
        let idle = !OVERLAY_RUNNING.load(Ordering::Relaxed) || {
            let guard = lock_state();
            !guard.snapshot.field_active && !guard.is_dragging
        };
        thread::sleep(if idle {
            HIT_TEST_IDLE_INTERVAL
        } else {
            HIT_TEST_INTERVAL
        });

        let cursor_pos = global_cursor_position();
        let (cursor_over_interactive, logical_cursor, hover_active) = {
            let state = lock_state();
            let (over, logical) = hit_test(&state, cursor_pos);
            let hover = should_show_hover_popover(&state, cursor_pos);
            (over, logical, hover)
        };
        if was_hover_active && !hover_active {
            let _ = app.emit("elo-overlay-hover-leave", ());
        }
        was_hover_active = hover_active;

        CURSOR_OVER_INTERACTIVE.store(cursor_over_interactive, Ordering::Relaxed);
        set_window_ignore_cursor(app, !cursor_over_interactive);

        let mouse_down = is_left_mouse_button_down();
        if cursor_over_interactive && let Some((lx, ly)) = logical_cursor {
            hover_outside_since = None;
            if mouse_down && !prev_mouse_down {
                press_origin = Some((lx, ly));
            } else if !mouse_down
                && prev_mouse_down
                && let Some((px, py)) = press_origin.take()
                && (lx - px).hypot(ly - py) <= 10.0
            {
                let _ = app.emit("elo-overlay-click", serde_json::json!({ "x": lx, "y": ly }));
            }
        } else {
            if mouse_down && !prev_mouse_down {
                hover_outside_since = None;
                let had_card = lock_state().frontend_card_rect.take().is_some();
                if OVERLAY_INPUT_FOCUSED.load(Ordering::Relaxed) {
                    set_overlay_input_focus(false);
                }
                if had_card {
                    let _ = app.emit("elo-overlay-outside-click", ());
                    request_refresh();
                }
            } else if cfg!(target_os = "windows")
                && !mouse_down
                && !OVERLAY_INPUT_FOCUSED.load(Ordering::Relaxed)
            {
                let has_card = {
                    let guard = lock_state();
                    !guard.is_dragging && guard.frontend_card_rect.is_some()
                };
                if has_card {
                    let elapsed = hover_outside_since
                        .get_or_insert_with(Instant::now)
                        .elapsed();
                    if elapsed >= Duration::from_millis(120) {
                        hover_outside_since = None;
                        let _ = app.emit("elo-overlay-hover-leave", ());
                    }
                } else {
                    hover_outside_since = None;
                }
            } else {
                hover_outside_since = None;
            }
            if !mouse_down {
                press_origin = None;
            }
        }
        prev_mouse_down = mouse_down;
    }
}

/// The polling loop: reads the focused field over Accessibility, lints it, and publishes the
/// snapshot the `"elo-overlay"` frontend renders. Returns when a newer loop generation replaces
/// it or its command channel closes.
fn run_overlay_loop(
    app: &AppHandle,
    config: &Arc<AsyncMutex<Config>>,
    suggestion_count: &Arc<crate::config::SuggestionCount>,
    command_rx: &Receiver<OverlayCommand>,
    generation: u64,
) {
    let mut broker = crate::create_broker(Box::new(integration_policy(config.clone())));

    let mut active_lints: ActiveLints = Vec::new();
    let mut next_poll = Instant::now();
    let mut last_emitted_hash: u64 = 0;
    let mut last_observed_text_hash: Option<u64> = None;
    let mut text_revision: u64 = 0;
    let mut window_movement = WindowMovementState::default();
    let mut cached_linter_state: Option<(
        harper_core::Dialect,
        u64,
        usize,
        harper_core::linting::LintGroup,
        Arc<harper_core::spell::MergedDictionary>,
    )> = None;
    let mut display_name_cache: HashMap<String, String> = HashMap::new();

    loop {
        if LOOP_GENERATION.load(Ordering::SeqCst) != generation {
            return;
        }
        heartbeat();

        // Sleep until the next poll is due, waking at once for a command.
        let mut force_refresh = false;
        match command_rx.recv_timeout(next_poll.saturating_duration_since(Instant::now())) {
            Ok(command) => {
                force_refresh |= handle_command(command, &mut broker, &mut active_lints, config);
                while let Ok(command) = command_rx.try_recv() {
                    force_refresh |=
                        handle_command(command, &mut broker, &mut active_lints, config);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        heartbeat();

        if !force_refresh && Instant::now() < next_poll {
            continue;
        }
        let idle = !OVERLAY_RUNNING.load(Ordering::Relaxed) || !lock_state().snapshot.field_active;
        next_poll = Instant::now()
            + if idle {
                IDLE_POLL_INTERVAL
            } else {
                ACTIVE_POLL_INTERVAL
            };

        // Card shortcuts are delivered before the freeze below, so they work while the card is
        // open, which is exactly when they are used.
        if let Some(command) = config
            .try_lock()
            .ok()
            .and_then(|mut cfg| cfg.card_command.take())
        {
            emit_card_command(app, command);
        }

        // Keep the snapshot stable while interacting with the overlay (Windows freezes only while
        // dragging or typing into the overlay's own rewrite input so editor typing still dismisses
        // open popovers; macOS retains its original freeze behavior).
        if !force_refresh && !is_studio_window_focused() {
            let interacting = {
                let guard = lock_state();
                guard.snapshot.field_active
                    && should_freeze_overlay_snapshot(
                        cfg!(target_os = "windows"),
                        guard.is_dragging,
                        CURSOR_OVER_INTERACTIVE.load(Ordering::Relaxed),
                        guard.frontend_card_rect.is_some(),
                        OVERLAY_INPUT_FOCUSED.load(Ordering::Relaxed),
                    )
            };
            if interacting {
                continue;
            }
        }

        let service_enabled = OVERLAY_RUNNING.load(Ordering::Relaxed);
        let ax_trusted =
            broker.accessibility_permission_status() == AccessibilityPermissionStatus::Granted;

        if !service_enabled || !ax_trusted {
            window_movement.clear();
            active_lints.clear();
            suggestion_count.set(0);
            {
                let mut guard = lock_state();
                guard.snapshot.service_enabled = service_enabled;
                guard.snapshot.ax_trusted = ax_trusted;
                guard.snapshot.field_active = false;
                guard.snapshot.alerts.clear();
                guard.snapshot.widget_rect = None;
                guard.snapshot.field_rect = None;
            }
            set_window_ignore_cursor(app, true);
            continue;
        }

        let target_window_moving = match broker.active_target_window_frame() {
            Some((hwnd, frame, is_moving)) => window_movement.observe(
                hwnd,
                WindowFrame::from_rect(frame),
                is_moving,
                Instant::now(),
            ),
            None => {
                window_movement.clear();
                false
            }
        };

        if target_window_moving {
            active_lints.clear();
            suggestion_count.set(0);
            next_poll = Instant::now() + Duration::from_millis(80);
            let snap = {
                let mut guard = lock_state();
                guard.frontend_card_rect = None;
                guard.snapshot.service_enabled = service_enabled;
                guard.snapshot.ax_trusted = ax_trusted;
                guard.snapshot.field_active = false;
                guard.snapshot.field_rect = None;
                guard.snapshot.widget_rect = None;
                guard.snapshot.alerts.clear();
                guard.snapshot.selection = None;
                guard.snapshot.sentence_fixes.clear();
                guard.snapshot.clone()
            };
            set_window_ignore_cursor(app, true);
            let state_hash = snapshot_state_hash(&snap, 0.0, 0.0, 0.0, 0.0);
            if state_hash != last_emitted_hash {
                last_emitted_hash = state_hash;
                if windows_debug_enabled() {
                    eprintln!("[elo-win-debug] hiding overlay while target window moves/resizes");
                }
                let _ = app.emit("elo-overlay-snapshot", &snap);
            }
            continue;
        }

        // Snapshot config for linting (reusing the compiled LintGroup unless dictionary/dialect changed)
        let (ignored_lints, disabled_supplemental_rules, context_rerank_enabled) = {
            let Ok(cfg) = config.try_lock() else {
                continue;
            };
            let dictionary_key = dictionary_fingerprint(&cfg.mutable_dictionary);
            let dialect = cfg.dialect;
            let rule_epoch = crate::commands::LINTER_RULE_EPOCH.load(Ordering::Relaxed);
            let needs_rebuild = cached_linter_state
                .as_ref()
                .is_none_or(|(d, key, ep, _, _)| {
                    *d != dialect || *key != dictionary_key || *ep != rule_epoch
                });
            if needs_rebuild {
                let dict = Config::dictionary_from_user_dictionary(cfg.mutable_dictionary.clone());
                let linter = cfg.create_linter();
                cached_linter_state = Some((dialect, dictionary_key, rule_epoch, linter, dict));
            }
            (
                cfg.ignored_lints.clone(),
                cfg.disabled_supplemental_rules(),
                cfg.context_rerank_enabled,
            )
        };

        let Some((_, _, _, ref mut linter, ref dictionary)) = cached_linter_state else {
            continue;
        };
        let mut lint_callback = |text: &str| {
            let doc = Document::new_markdown_default(text, dictionary);
            let mut organized = linter.organized_lints(&doc);
            let quoted = elocutio_analysis::quoted_char_ranges(text);
            for (rule_name, lints) in organized.iter_mut() {
                ignored_lints.remove_ignored(lints, &doc);
                lints.retain(|lint| {
                    !elocutio_analysis::is_in_quoted_range(lint.span.start, lint.span.end, &quoted)
                        && !(rule_name == "PronounVerbAgreement" && lint.suggestions.is_empty())
                });
            }
            if context_rerank_enabled {
                crate::context_ranker::rerank_organized_lints(
                    text,
                    &mut organized,
                    linter,
                    dictionary,
                );
            }
            organized
        };

        let boxes = broker.get_boxes(&mut lint_callback);
        heartbeat();
        let has_active_field = broker.has_active_field();
        let raw_field_rect = broker.active_field_rect();
        let tone = broker.detected_tone();
        let bundle_id = broker
            .focused_bundle_id()
            .ok()
            .flatten()
            .unwrap_or_default();
        let app_name = if bundle_id.is_empty() {
            String::new()
        } else if let Some(cached_name) = display_name_cache.get(&bundle_id) {
            cached_name.clone()
        } else {
            let name = broker
                .focused_app_display_name()
                .unwrap_or_else(|| broker.integration_display_name(&bundle_id));
            display_name_cache.insert(bundle_id.clone(), name.clone());
            name
        };

        let cursor_pos = broker.cursor_position();
        #[cfg(target_os = "windows")]
        let WindowsMonitorBounds {
            logical: (mon_x, mon_y, mon_w, mon_h, main_h),
            physical: phys_rect,
        } = resolve_windows_monitor_bounds(app, raw_field_rect, cursor_pos);
        #[cfg(not(target_os = "windows"))]
        let (mon_x, mon_y, mon_w, mon_h, main_h) =
            active_display_quartz_bounds(app, raw_field_rect, cursor_pos);
        let work_area =
            active_display_work_area(raw_field_rect, cursor_pos, mon_x, mon_y, mon_w, mon_h);
        let app_changed = lock_state().snapshot.app_bundle_id != bundle_id && has_active_field;
        #[cfg(target_os = "windows")]
        sync_overlay_window_to_display(
            app,
            (mon_x, mon_y, mon_w, mon_h, main_h),
            phys_rect,
            app_changed,
        );
        #[cfg(not(target_os = "windows"))]
        sync_overlay_window_to_display(app, mon_x, mon_y, mon_w, mon_h, main_h, app_changed);

        let target_pid = broker.focused_pid().unwrap_or(0);
        let mut new_active_lints: ActiveLints = Vec::new();
        let mut alerts: Vec<EloAlert> = Vec::new();
        let mut source_text = String::new();

        if let Some(items) = boxes {
            for actionable in items {
                if source_text.is_empty() && !actionable.source_text.is_empty() {
                    source_text = actionable.source_text.clone();
                }
                let chars: Vec<char> = actionable.source_text.chars().collect();
                if actionable.lint.span.is_empty() || actionable.lint.span.end > chars.len() {
                    continue;
                }
                let original = actionable.lint.get_str(&chars);
                let (category, category_label, subcategory, color) =
                    categorize_lint_kind(actionable.lint.lint_kind);
                let (context_before, context_after) = extract_context_snippets(
                    &chars,
                    actionable.lint.span.start,
                    actionable.lint.span.end,
                );

                let mut raw_suggestions = actionable.lint.suggestions.clone();
                deduplicate_lint_suggestions(&original, &mut raw_suggestions);
                let suggestions: Vec<EloSuggestion> = raw_suggestions
                    .iter()
                    .map(|s| match s {
                        Suggestion::ReplaceWith(repl_chars) => {
                            let repl: String = repl_chars.iter().collect();
                            EloSuggestion {
                                kind: "replace".to_string(),
                                label: if repl.is_empty() {
                                    "Remove".to_string()
                                } else {
                                    repl.clone()
                                },
                                replacement: repl,
                            }
                        }
                        Suggestion::InsertAfter(_) => {
                            let combined = suggestion_replacement(&original, s);
                            EloSuggestion {
                                kind: "insert_after".to_string(),
                                label: combined.clone(),
                                replacement: combined,
                            }
                        }
                        Suggestion::Remove => EloSuggestion {
                            kind: "remove".to_string(),
                            label: "Remove".to_string(),
                            replacement: String::new(),
                        },
                    })
                    .collect();

                let id = format!(
                    "{}:{}:{}",
                    actionable.rule_name, actionable.lint.span.start, actionable.lint.span.end
                );

                // Avoid overlapping duplicate spans
                if alerts.iter().any(|existing: &EloAlert| {
                    actionable.lint.span.start < existing.char_end
                        && existing.char_start < actionable.lint.span.end
                }) {
                    continue;
                }

                let (example_incorrect, example_correct) =
                    elocutio_analysis::grammar_example_for_rule(&actionable.rule_name)
                        .map(|(a, b)| (Some(a.to_string()), Some(b.to_string())))
                        .unwrap_or((None, None));
                let rect = EloRect::from_rect(actionable.rect, mon_x, mon_y);
                let char_start = actionable.lint.span.start;
                let char_end = actionable.lint.span.end;
                alerts.push(EloAlert {
                    id: id.clone(),
                    rule_name: actionable.rule_name.clone(),
                    category: category.to_string(),
                    category_label: category_label.to_string(),
                    subcategory: subcategory.to_string(),
                    color: color.to_string(),
                    original: original.clone(),
                    message: actionable.lint.message.clone(),
                    context_before: context_before.clone(),
                    context_after: context_after.clone(),
                    suggestions,
                    char_start,
                    char_end,
                    rect,
                    sentence_fix_id: None,
                    source: "local".to_string(),
                    example_incorrect,
                    example_correct,
                    revision: text_revision,
                });

                new_active_lints.push(ActiveAlertEntry::BrokerLint {
                    id,
                    actionable,
                    suggestions: raw_suggestions,
                    pid: target_pid,
                    revision: text_revision,
                    original,
                    context_before,
                    context_after,
                });
            }
        }

        if source_text.is_empty() && has_active_field {
            if let Some(text) = broker.active_field_text() {
                source_text = text;
            } else if let Ok(Some(ft)) = broker.focused_text() {
                source_text = ft.text;
            }
        }

        let current_text_hash = if has_active_field {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            source_text.hash(&mut hasher);
            Some(hasher.finish())
        } else {
            None
        };
        if current_text_hash != last_observed_text_hash {
            text_revision = text_revision.saturating_add(1);
            for alert in &mut alerts {
                alert.revision = text_revision;
            }
        }

        // Merge supplemental deterministic local rules (subject-verb, less/fewer, word choice, conciseness).
        if has_active_field && !source_text.is_empty() {
            let source_chars: Vec<char> = source_text.chars().collect();
            let fallback_rect = raw_field_rect
                .map(|r| EloRect::from_rect(r, mon_x, mon_y))
                .unwrap_or_default();

            for edit in elocutio_analysis::supplemental_local_edits(&source_text) {
                if disabled_supplemental_rules.contains(edit.rule_name)
                    || edit.char_end > source_chars.len()
                    || edit.char_start >= edit.char_end
                    || alerts.iter().any(|existing| {
                        edit.char_start < existing.char_end && existing.char_start < edit.char_end
                    })
                {
                    continue;
                }
                let (category, category_label, subcategory, color) = match edit.category {
                    elocutio_core::Category::Grammar => {
                        ("correctness", "Correctness", "Grammar", "#E5484D")
                    }
                    elocutio_core::Category::Conciseness => {
                        ("clarity", "Clarity", "Conciseness", "#2563EB")
                    }
                    elocutio_core::Category::WordChoice => {
                        ("engagement", "Engagement", "Word choice", "#10B981")
                    }
                    _ => ("correctness", "Correctness", "Grammar", "#E5484D"),
                };
                let (context_before, context_after) =
                    extract_context_snippets(&source_chars, edit.char_start, edit.char_end);
                let suggestions: Vec<EloSuggestion> = edit
                    .replacements
                    .iter()
                    .map(|repl| EloSuggestion {
                        kind: "replace".to_string(),
                        label: repl.clone(),
                        replacement: repl.clone(),
                    })
                    .collect();
                let id = format!("{}:{}:{}", edit.rule_name, edit.char_start, edit.char_end);
                alerts.push(EloAlert {
                    id: id.clone(),
                    rule_name: edit.rule_name.to_string(),
                    category: category.to_string(),
                    category_label: category_label.to_string(),
                    subcategory: subcategory.to_string(),
                    color: color.to_string(),
                    original: edit.original.clone(),
                    message: edit.explanation,
                    context_before: context_before.clone(),
                    context_after: context_after.clone(),
                    suggestions,
                    char_start: edit.char_start,
                    char_end: edit.char_end,
                    rect: EloRect {
                        x: fallback_rect.x,
                        y: fallback_rect.y,
                        width: 0.0,
                        height: 0.0,
                    },
                    sentence_fix_id: None,
                    source: "local".to_string(),
                    example_incorrect: edit.example_incorrect,
                    example_correct: edit.example_correct,
                    revision: text_revision,
                });
                new_active_lints.push(ActiveAlertEntry::SpanReplacement {
                    id,
                    rule_name: edit.rule_name.to_string(),
                    category: category.to_string(),
                    char_start: edit.char_start,
                    char_end: edit.char_end,
                    original: edit.original,
                    context_before,
                    context_after,
                    replacements: edit.replacements,
                    pid: target_pid,
                    revision: text_revision,
                });
            }

            // Merge fresh or safely remapped LLM suggestions from llm_cache.
            let live_llm_hash = crate::llm_cache::text_hash(&source_text);
            if let Ok(Some(cached)) = crate::llm_cache::read()
                && (cached.pid == target_pid || cached.pid == 0)
            {
                let exact_hash = cached.text_hash == live_llm_hash;
                for suggestion in cached.suggestions {
                    let (char_start, char_end) = if exact_hash {
                        (suggestion.char_start, suggestion.char_end)
                    } else if let Some(remapped) = verify_or_remap_span(
                        &source_text,
                        suggestion.char_start,
                        suggestion.char_end,
                        &suggestion.original,
                        "",
                        "",
                    ) {
                        remapped
                    } else {
                        continue;
                    };
                    if char_end > source_chars.len()
                        || char_start >= char_end
                        || alerts.iter().any(|existing| {
                            char_start < existing.char_end && existing.char_start < char_end
                        })
                    {
                        continue;
                    }
                    let (category, category_label, subcategory, color) = match suggestion.category {
                        elocutio_core::Category::Spelling => {
                            ("correctness", "Correctness", "Spelling", "#E5484D")
                        }
                        elocutio_core::Category::Punctuation => {
                            ("correctness", "Correctness", "Punctuation", "#E5484D")
                        }
                        elocutio_core::Category::Capitalization => {
                            ("correctness", "Correctness", "Capitalization", "#E5484D")
                        }
                        elocutio_core::Category::Grammar => {
                            ("correctness", "Correctness", "Grammar", "#E5484D")
                        }
                        elocutio_core::Category::Conciseness | elocutio_core::Category::Clarity => {
                            ("clarity", "Clarity", "Conciseness", "#2563EB")
                        }
                        elocutio_core::Category::WordChoice => {
                            ("engagement", "Engagement", "Word choice", "#10B981")
                        }
                        elocutio_core::Category::Tone => {
                            ("delivery", "Delivery", "Tone", "#7C3AED")
                        }
                        elocutio_core::Category::Style
                        | elocutio_core::Category::Consistency
                        | elocutio_core::Category::Formatting => {
                            ("style", "Style guide", "Style", "#191F70")
                        }
                    };
                    let (context_before, context_after) =
                        extract_context_snippets(&source_chars, char_start, char_end);
                    let mut replacements = vec![suggestion.replacement.clone()];
                    let mut suggestions = vec![if suggestion.replacement.is_empty() {
                        EloSuggestion {
                            kind: "remove".to_string(),
                            label: "Remove".to_string(),
                            replacement: String::new(),
                        }
                    } else {
                        EloSuggestion {
                            kind: "replace".to_string(),
                            label: suggestion.replacement.clone(),
                            replacement: suggestion.replacement.clone(),
                        }
                    }];
                    for alt in &suggestion.alternatives {
                        if !alt.is_empty() && !replacements.contains(alt) {
                            replacements.push(alt.clone());
                            suggestions.push(EloSuggestion {
                                kind: "replace".to_string(),
                                label: alt.clone(),
                                replacement: alt.clone(),
                            });
                        }
                    }
                    let id = format!("llm:{}:{}:{}", category, char_start, char_end);
                    alerts.push(EloAlert {
                        id: id.clone(),
                        rule_name: format!("llm:{category}"),
                        category: category.to_string(),
                        category_label: category_label.to_string(),
                        subcategory: subcategory.to_string(),
                        color: color.to_string(),
                        original: suggestion.original.clone(),
                        message: suggestion.explanation,
                        context_before: context_before.clone(),
                        context_after: context_after.clone(),
                        suggestions,
                        char_start,
                        char_end,
                        rect: EloRect {
                            x: fallback_rect.x,
                            y: fallback_rect.y,
                            width: 0.0,
                            height: 0.0,
                        },
                        sentence_fix_id: None,
                        source: "llm".to_string(),
                        example_incorrect: suggestion.example_incorrect,
                        example_correct: suggestion.example_correct,
                        revision: text_revision,
                    });
                    new_active_lints.push(ActiveAlertEntry::SpanReplacement {
                        id,
                        rule_name: format!("llm:{category}"),
                        category: category.to_string(),
                        char_start,
                        char_end,
                        original: suggestion.original,
                        context_before,
                        context_after,
                        replacements,
                        pid: target_pid,
                        revision: text_revision,
                    });
                }
            }
        }

        let sentence_fixes = build_sentence_fixes(&source_text, &mut alerts);

        // The selection is only meaningful against the text it was read with.
        let selection = broker
            .active_selection()
            .filter(|_| has_active_field)
            .map(|selection| EloSelection {
                char_start: selection.char_start,
                char_end: selection.char_end,
                text: selection.text,
                rect: EloRect::from_rect(selection.rect, mon_x, mon_y),
            });

        let metrics = elocutio_analysis::compute_text_metrics(&source_text);
        let word_count = metrics.word_count;
        let score = calculate_writing_score(word_count, &alerts);
        suggestion_count.set(alerts.len());
        active_lints = new_active_lints;

        let field_rect = raw_field_rect.map(|r| EloRect::from_rect(r, mon_x, mon_y));
        let occluders: Vec<EloRect> = broker
            .occluding_rects()
            .iter()
            .map(|r| EloRect::from_rect(*r, mon_x, mon_y))
            .collect();

        let (snapshot, dismissed_by_typing) = {
            let mut guard = lock_state();
            let dismissed = !OVERLAY_INPUT_FOCUSED.load(Ordering::Relaxed)
                && dismiss_popover_on_text_change(
                    cfg!(target_os = "windows"),
                    &mut guard,
                    last_observed_text_hash,
                    current_text_hash,
                );
            // The widget shows only while text is selected, just under the selection, and hides
            // when another window covers it.
            let widget_rect = selection
                .as_ref()
                .filter(|_| has_active_field)
                .map(|selection| compute_selection_pill_rect(selection.rect, mon_w, mon_h))
                .filter(|wr| {
                    !occluders.iter().any(|occ| {
                        wr.x < occ.x + occ.width
                            && wr.x + wr.width > occ.x
                            && wr.y < occ.y + occ.height
                            && wr.y + wr.height > occ.y
                    })
                });

            let snap = EloOverlaySnapshot {
                service_enabled,
                ax_trusted,
                field_active: has_active_field && field_rect.is_some(),
                pid: target_pid,
                app_bundle_id: bundle_id,
                app_name,
                field_rect,
                work_area: Some(work_area),
                widget_rect,
                alerts,
                tone,
                score,
                word_count,
                sentence_count: metrics.sentence_count,
                readability_score: metrics.readability_score,
                readability_label: metrics.readability_label,
                revision: text_revision,
                source_text,
                selection,
                sentence_fixes,
                card_command: None,
                card_command_seq: guard.snapshot.card_command_seq,
            };
            guard.snapshot = snap.clone();
            (snap, dismissed)
        };
        last_observed_text_hash = current_text_hash;
        if dismissed_by_typing {
            let _ = app.emit("elo-overlay-outside-click", ());
        }

        // Emit update event when snapshot changes
        let state_hash = snapshot_state_hash(&snapshot, mon_x, mon_y, mon_w, mon_h);

        if state_hash != last_emitted_hash {
            last_emitted_hash = state_hash;
            if windows_debug_enabled() {
                eprintln!(
                    "[elo-win-debug] snapshot: bundle={:?} active={} field_active={} text_len={} raw_field_rect={:?} field_rect={:?} mon=({:.1},{:.1},{:.1}x{:.1}) alerts={} has_sel={} widget_rect={:?}",
                    snapshot.app_bundle_id,
                    has_active_field,
                    snapshot.field_active,
                    snapshot.source_text.len(),
                    raw_field_rect,
                    snapshot.field_rect,
                    mon_x,
                    mon_y,
                    mon_w,
                    mon_h,
                    snapshot.alerts.len(),
                    snapshot.selection.is_some(),
                    snapshot.widget_rect,
                );
            }
            let _ = app.emit("elo-overlay-snapshot", &snapshot);
        }
    }
}

/// Resets stale macOS TCC Accessibility entry for `app.elocutio.desktop` when untrusted
/// and triggers the system Accessibility prompt + opens System Settings -> Accessibility.
pub fn reset_and_request_accessibility(
    broker: &std::sync::RwLock<DynBroker>,
) -> AccessibilityPermissionStatus {
    let current = broker
        .read()
        .map(|b| b.accessibility_permission_status())
        .unwrap_or(AccessibilityPermissionStatus::NotGranted);

    if current == AccessibilityPermissionStatus::Granted {
        return AccessibilityPermissionStatus::Granted;
    }

    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("tccutil")
            .args(["reset", "Accessibility", "app.elocutio.desktop"])
            .status();
        let _ = std::process::Command::new("open")
            .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
            .spawn();
    }

    let status = broker
        .read()
        .map(|b| b.request_accessibility_permission())
        .unwrap_or(AccessibilityPermissionStatus::NotGranted);

    request_refresh();
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    const MON_W: f64 = 1728.0;
    const MON_H: f64 = 1117.0;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> EloRect {
        EloRect {
            x,
            y,
            width,
            height,
        }
    }

    fn assert_on_screen(widget: EloRect) {
        assert!(
            (8.0..=MON_W - widget.width - 8.0).contains(&widget.x),
            "{widget:?}"
        );
        assert!(
            (32.0..=MON_H - widget.height - 8.0).contains(&widget.y),
            "{widget:?}"
        );
    }

    #[test]
    fn equivalent_card_replacements_keep_the_first_option() {
        let plain = Suggestion::ReplaceWith("There's".chars().collect());
        let curly = Suggestion::ReplaceWith("There’s".chars().collect());
        let distinct = Suggestion::ReplaceWith("There".chars().collect());
        let mut suggestions = vec![distinct.clone(), plain.clone(), curly, plain.clone()];
        deduplicate_lint_suggestions("Their", &mut suggestions);
        assert_eq!(suggestions, vec![distinct, plain]);
    }

    #[test]
    fn the_widget_sits_just_below_the_selection() {
        let widget = compute_selection_pill_rect(rect(200.0, 300.0, 240.0, 22.0), MON_W, MON_H);
        assert_eq!(widget.x, 200.0);
        assert_eq!(widget.y, 300.0 + 22.0 + PILL_GAP);
    }

    #[test]
    fn the_widget_flips_above_a_selection_at_the_bottom_of_the_screen() {
        let widget = compute_selection_pill_rect(rect(200.0, 1090.0, 240.0, 20.0), MON_W, MON_H);
        assert_eq!(widget.y, 1090.0 - PILL_HEIGHT - PILL_GAP);
        assert_on_screen(widget);
    }

    #[test]
    fn selections_at_the_screen_edges_do_not_panic() {
        for selection in [
            rect(100.0, -50.0, 400.0, 10.0),
            rect(100.0, 1200.0, 400.0, 20.0),
            rect(-500.0, 1100.0, 50.0, 17.0),
            rect(5000.0, 500.0, 50.0, 17.0),
            rect(f64::NAN, f64::NAN, 10.0, 10.0),
        ] {
            let widget = compute_selection_pill_rect(selection, MON_W, MON_H);
            assert!(widget.x.is_finite() && widget.y.is_finite(), "{widget:?}");
            if selection.x.is_finite() {
                assert_on_screen(widget);
            }
        }
    }

    fn sentences(text: &str) -> Vec<String> {
        let chars: Vec<char> = text.chars().collect();
        sentence_ranges(&chars)
            .into_iter()
            .map(|(start, end)| chars[start..end].iter().collect())
            .collect()
    }

    #[test]
    fn text_splits_into_sentences() {
        assert_eq!(
            sentences("lets go. I want this! Done?  Yes\nNext line"),
            ["lets go.", "I want this!", "Done?", "Yes", "Next line"]
        );
        // Standalone CR paragraph breaks from Microsoft Word also split sentences cleanly.
        assert_eq!(
            sentences("Sincerely,\r\rTheir There are an apple"),
            ["Sincerely,", "Their There are an apple"]
        );
        // A full stop inside a number or a file name does not end a sentence.
        assert_eq!(
            sentences("Pay 3.50 for v1.2 now."),
            ["Pay 3.50 for v1.2 now."]
        );
        assert!(sentences("   ").is_empty());
    }

    fn alert(
        id: &str,
        start: usize,
        end: usize,
        original: &str,
        kind: &str,
        repl: &str,
    ) -> EloAlert {
        EloAlert {
            id: id.to_string(),
            rule_name: "Test".to_string(),
            category: "correctness".to_string(),
            category_label: "Correctness".to_string(),
            subcategory: "Spelling".to_string(),
            color: "#E5484D".to_string(),
            original: original.to_string(),
            message: String::new(),
            context_before: String::new(),
            context_after: String::new(),
            suggestions: vec![EloSuggestion {
                kind: kind.to_string(),
                label: repl.to_string(),
                replacement: repl.to_string(),
            }],
            char_start: start,
            char_end: end,
            rect: EloRect::default(),
            sentence_fix_id: None,
            source: "local".to_string(),
            example_incorrect: None,
            example_correct: None,
            revision: 1,
        }
    }

    #[test]
    fn a_sentence_with_several_alerts_gets_one_correction() {
        let text = "lets worry about it later. It appears when someone select text.";
        let select_start = text.find("select").expect("the word is in the text");
        let text_start = text.find("text.").expect("the word is in the text");
        let mut alerts = vec![
            alert("a", 0, 4, "lets", "replace", "Let's"),
            alert(
                "b",
                select_start,
                select_start + 6,
                "select",
                "replace",
                "selects",
            ),
            alert(
                "c",
                text_start,
                text_start + 4,
                "text",
                "insert_after",
                "text,",
            ),
        ];
        let fixes = build_sentence_fixes(text, &mut alerts);

        // The first sentence has a single alert, so it keeps the word-level card.
        assert_eq!(fixes.len(), 1);
        let fix = &fixes[0];
        assert_eq!(fix.original, "It appears when someone select text.");
        assert_eq!(fix.corrected, "It appears when someone selects text,.");
        assert_eq!(fix.alert_ids, ["b", "c"]);
        assert_eq!(alerts[0].sentence_fix_id, None);
        assert_eq!(alerts[1].sentence_fix_id.as_deref(), Some(fix.id.as_str()));
        assert_eq!(alerts[2].sentence_fix_id.as_deref(), Some(fix.id.as_str()));

        let kinds: Vec<(&str, &str)> = fix
            .segments
            .iter()
            .map(|segment| (segment.kind.as_str(), segment.text.as_str()))
            .collect();
        assert_eq!(
            kinds,
            [
                ("equal", "It appears when someone "),
                ("delete", "select"),
                ("insert", "selects"),
                ("equal", " text"),
                ("insert", ","),
                ("equal", "."),
            ]
        );
    }

    #[test]
    fn alerts_without_suggestions_do_not_make_a_sentence_correction() {
        let text = "teh cat sat on teh mat.";
        let mut alerts = vec![
            alert("a", 0, 3, "teh", "replace", "the"),
            alert("b", 15, 18, "teh", "replace", "the"),
        ];
        alerts[1].suggestions.clear();
        assert!(build_sentence_fixes(text, &mut alerts).is_empty());

        alerts[1] = alert("b", 15, 18, "teh", "replace", "the");
        let fixes = build_sentence_fixes(text, &mut alerts);
        assert_eq!(fixes[0].corrected, "the cat sat on the mat.");
    }

    #[test]
    fn a_selection_is_relocated_or_refused() {
        let text = "one two three two";
        // Unchanged offsets are trusted as they are.
        assert_eq!(locate_selection(text, 4, 7, "two"), Some((4, 7)));
        // Moved, and the text occurs twice: refused rather than guessed.
        assert_eq!(locate_selection(text, 0, 3, "two"), None);
        assert_eq!(locate_selection(text, 4, 13, "two three"), Some((4, 13)));
        // The text moved: found again at its one occurrence.
        assert_eq!(locate_selection(text, 0, 5, "three"), Some((8, 13)));
        assert_eq!(locate_selection(text, 0, 3, "four"), None);
        assert_eq!(locate_selection(text, 0, 0, ""), None);
    }

    #[test]
    fn clamp_between_tolerates_inverted_ranges() {
        assert_eq!(clamp_between(5.0, 0.0, 10.0), 5.0);
        assert_eq!(clamp_between(-5.0, 0.0, 10.0), 0.0);
        assert_eq!(clamp_between(50.0, 0.0, 10.0), 10.0);
        assert_eq!(clamp_between(5.0, 10.0, 0.0), 0.0);
    }

    fn active_state() -> SharedOverlayState {
        let mut state = SharedOverlayState::default();
        state.snapshot.field_active = true;
        state.snapshot.widget_rect = Some(rect(500.0, 500.0, 104.0, 38.0));
        state.monitor_origin = (100.0, 0.0);
        state
    }

    #[test]
    fn hit_testing_finds_the_widget_in_overlay_coordinates() {
        let state = active_state();
        let over_widget = egui::pos2(650.0, 520.0);
        assert_eq!(
            hit_test(&state, Some(over_widget)),
            (true, Some((550.0, 520.0)))
        );
        assert!(!hit_test(&state, Some(egui::pos2(10.0, 10.0))).0);
        assert!(!hit_test(&state, None).0);
    }

    #[test]
    fn hit_testing_is_click_through_when_there_is_nothing_to_click() {
        let mut state = active_state();
        state.snapshot.service_enabled = false;
        assert!(!hit_test(&state, Some(egui::pos2(650.0, 520.0))).0);

        let mut state = active_state();
        state.snapshot.field_active = false;
        assert!(!hit_test(&state, Some(egui::pos2(650.0, 520.0))).0);
    }

    #[test]
    fn dragging_keeps_the_overlay_clickable_everywhere() {
        let mut state = active_state();
        state.is_dragging = true;
        assert!(hit_test(&state, Some(egui::pos2(10.0, 10.0))).0);
    }

    #[test]
    fn a_heartbeat_goes_stale() {
        let stale_ms = u64::try_from(LOOP_STALE_AFTER.as_millis()).unwrap();
        assert!(!heartbeat_is_fresh(0, 10));
        assert!(heartbeat_is_fresh(1_000, 1_000));
        assert!(heartbeat_is_fresh(1_000, 1_000 + stale_ms - 1));
        assert!(!heartbeat_is_fresh(1_000, 1_000 + stale_ms));
    }

    #[test]
    fn restart_backoff_doubles_and_caps() {
        assert_eq!(restart_backoff(1), Duration::from_millis(250));
        assert_eq!(restart_backoff(2), Duration::from_millis(500));
        assert_eq!(restart_backoff(6), Duration::from_secs(8));
        assert_eq!(restart_backoff(60), Duration::from_secs(8));
    }

    #[test]
    fn a_supervised_thread_restarts_after_a_panic_then_gives_up() {
        use std::sync::atomic::AtomicU32;
        let runs = Arc::new(AtomicU32::new(0));
        let gave_up = Arc::new(AtomicBool::new(false));
        let body_runs = runs.clone();
        let flag = gave_up.clone();
        let handle = spawn_supervised(
            "supervised-test",
            move || {
                // Panic once, then finish normally.
                if body_runs.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("first run fails");
                }
            },
            move || flag.store(true, Ordering::SeqCst),
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert!(!gave_up.load(Ordering::SeqCst));
    }

    #[test]
    fn hover_popover_visibility_requires_cursor_over_lint_or_popover() {
        let mut state = SharedOverlayState::default();
        state.snapshot.service_enabled = true;
        state.snapshot.field_active = true;
        state.snapshot.alerts.push(EloAlert {
            id: "SpellCheck:0:5".to_string(),
            rule_name: "SpellCheck".to_string(),
            category: "correctness".to_string(),
            category_label: "Correctness".to_string(),
            subcategory: "Spelling".to_string(),
            color: "#E5484D".to_string(),
            original: "Moing".to_string(),
            message: "Unknown word".to_string(),
            context_before: String::new(),
            context_after: " forward".to_string(),
            suggestions: Vec::new(),
            char_start: 0,
            char_end: 5,
            rect: rect(120.0, 200.0, 48.0, 18.0),
            sentence_fix_id: None,
            source: "local".to_string(),
            example_incorrect: None,
            example_correct: None,
            revision: 1,
        });

        // Lints exist in the active field, but cursor is elsewhere -> hidden.
        assert!(!should_show_hover_popover(
            &state,
            Some(egui::pos2(20.0, 20.0))
        ));
        assert!(!should_show_hover_popover(&state, None));

        // Cursor hovers over the flagged lint span -> visible.
        assert!(should_show_hover_popover(
            &state,
            Some(egui::pos2(140.0, 210.0))
        ));

        // Popover card opens below the span and cursor moves inside it -> stays visible.
        state.frontend_card_rect = Some(rect(120.0, 224.0, 220.0, 140.0));
        assert!(should_show_hover_popover(
            &state,
            Some(egui::pos2(180.0, 280.0))
        ));

        // Cursor moves away from both the lint span and the popover card -> hidden.
        assert!(!should_show_hover_popover(
            &state,
            Some(egui::pos2(500.0, 500.0))
        ));
    }

    #[test]
    fn the_dictionary_fingerprint_sees_replaced_words() {
        use harper_core::DictWordMetadata;
        use harper_core::spell::MutableDictionary;

        let dictionary = |words: &[&str]| {
            let mut dictionary = MutableDictionary::new();
            for word in words {
                dictionary.append_word_str(word, DictWordMetadata::default());
            }
            dictionary_fingerprint(&dictionary)
        };
        assert_eq!(
            dictionary(&["alpha", "beta"]),
            dictionary(&["beta", "alpha"])
        );
        // Same word count, different words: a count-based key missed this.
        assert_ne!(
            dictionary(&["alpha", "beta"]),
            dictionary(&["alpha", "gamma"])
        );
        assert_ne!(dictionary(&["alpha"]), dictionary(&["alpha", "beta"]));
    }

    #[test]
    fn adding_a_word_to_user_dictionary_clears_subsequent_lints() {
        use harper_core::DictWordMetadata;

        let mut config = Config::new();
        let sample = "We tested blorple yesterday.";
        let fp_before = dictionary_fingerprint(&config.mutable_dictionary);
        let dict_before =
            Config::dictionary_from_user_dictionary(config.mutable_dictionary.clone());
        let mut linter_before = config.create_linter();
        let doc_before = Document::new_markdown_default(sample, &dict_before);
        let lints_before = linter_before.organized_lints(&doc_before);
        assert!(
            lints_before.values().flatten().any(|lint| {
                let chars: Vec<char> = sample.chars().collect();
                lint.get_str(&chars) == "blorple"
            }),
            "expected blorple to be flagged before adding to dictionary"
        );

        config
            .mutable_dictionary
            .append_word_str("blorple", DictWordMetadata::default());
        let fp_after = dictionary_fingerprint(&config.mutable_dictionary);
        assert_ne!(fp_before, fp_after);

        let dict_after = Config::dictionary_from_user_dictionary(config.mutable_dictionary.clone());
        let mut linter_after = config.create_linter();
        let doc_after = Document::new_markdown_default(sample, &dict_after);
        let lints_after = linter_after.organized_lints(&doc_after);
        assert!(
            !lints_after.values().flatten().any(|lint| {
                let chars: Vec<char> = sample.chars().collect();
                lint.get_str(&chars) == "blorple"
            }),
            "expected blorple to be ignored after adding to dictionary"
        );
    }

    #[test]
    fn a_busy_config_never_reads_an_unknown_or_blocked_app() {
        let config = Arc::new(AsyncMutex::new(Config::new()));
        config.try_lock().unwrap().block_app("com.example.Blocked");
        let mut policy = integration_policy(config.clone());
        assert!(policy("com.example.Editor"));
        assert!(!policy("com.example.Blocked"));

        let _busy = config.try_lock().unwrap();
        assert!(
            policy("com.example.Editor"),
            "falls back to the last decision"
        );
        assert!(!policy("com.example.Blocked"));
        assert!(!policy("com.example.Unseen"), "never guesses allowed");
    }

    #[test]
    fn card_commands_are_delivered_once_and_never_stored() {
        let mut state = SharedOverlayState::default();
        state.snapshot.card_command_seq = 7;
        let snapshot = serde_json::to_value(&state.snapshot).unwrap();
        assert_eq!(snapshot["card_command_seq"], 7);
        assert!(snapshot["card_command"].is_null());
        assert_eq!(
            card_command_name(crate::config::CardCommand::Accept),
            "accept"
        );
    }

    #[test]
    fn multi_monitor_rect_clamping_keeps_rect_within_bounds() {
        let card = rect(100.0, 50.0, 320.0, 180.0);
        let clamped = card.clamp_to_bounds(0.0, 0.0, 1920.0, 1080.0, 16.0);
        assert_eq!(clamped, card);

        // Clamping overflow off the right and bottom edges
        let overflowing = rect(1800.0, 1000.0, 320.0, 180.0);
        let clamped_overflow = overflowing.clamp_to_bounds(0.0, 0.0, 1920.0, 1080.0, 16.0);
        assert_eq!(clamped_overflow.x, 1920.0 - 320.0 - 16.0);
        assert_eq!(clamped_overflow.y, 1080.0 - 180.0 - 16.0);
        assert_eq!(clamped_overflow.width, 320.0);
        assert_eq!(clamped_overflow.height, 180.0);

        // Clamping underflow off the left and top edges
        let underflowing = rect(-100.0, -50.0, 320.0, 180.0);
        let clamped_underflow = underflowing.clamp_to_bounds(0.0, 0.0, 1920.0, 1080.0, 16.0);
        assert_eq!(clamped_underflow.x, 16.0);
        assert_eq!(clamped_underflow.y, 16.0);

        // Clamping on secondary monitor with negative origin
        let sec_monitor_card = rect(-1000.0, 500.0, 300.0, 200.0);
        let sec_clamped = sec_monitor_card.clamp_to_bounds(-1920.0, 0.0, 0.0, 1080.0, 16.0);
        assert_eq!(sec_clamped.x, -1000.0);
        assert_eq!(sec_clamped.y, 500.0);

        // Overflow on secondary monitor
        let sec_overflow = rect(100.0, 1200.0, 300.0, 200.0);
        let sec_overflow_clamped = sec_overflow.clamp_to_bounds(-1920.0, 0.0, 0.0, 1080.0, 16.0);
        assert_eq!(sec_overflow_clamped.x, 0.0 - 300.0 - 16.0);
        assert_eq!(sec_overflow_clamped.y, 1080.0 - 200.0 - 16.0);
    }

    #[test]
    fn physical_monitor_rects_convert_to_the_brokers_logical_units() {
        // A 150% monitor to the right of a 2560-px primary: field and cursor coordinates from
        // the broker are physical / 1.5, so the overlay origin must be too.
        let (x, y, w, h) = super::physical_to_logical_monitor_rect(2560, 0, 3840, 2160, 1.5);
        assert_eq!((x, y, w, h), (2560.0 / 1.5, 0.0, 2560.0, 1440.0));

        // A field at physical x = 3000 on that monitor sits 440 physical px (≈293 logical) in.
        let field_logical_x = 3000.0 / 1.5;
        assert!((field_logical_x - x - 440.0 / 1.5).abs() < 1e-9);

        // Negative origins (a monitor left of the primary) and bad scales stay sane.
        assert_eq!(
            super::physical_to_logical_monitor_rect(-1920, -200, 1920, 1080, 1.25),
            (-1536.0, -160.0, 1536.0, 864.0)
        );
        assert_eq!(
            super::physical_to_logical_monitor_rect(0, 0, 1920, 1080, 0.0),
            (0.0, 0.0, 1920.0, 1080.0)
        );
        assert_eq!(
            super::physical_to_logical_monitor_rect(0, 0, 1920, 1080, f64::NAN),
            (0.0, 0.0, 1920.0, 1080.0)
        );
    }

    #[test]
    fn overlay_state_transitions_clear_card_and_handle_input_focus() {
        let mut state = active_state();
        state.frontend_card_rect = Some(rect(200.0, 200.0, 300.0, 150.0));
        assert!(state.frontend_card_rect.is_some());

        // Simulating dismiss / outside click
        state.frontend_card_rect = None;
        assert!(state.frontend_card_rect.is_none());

        // Input focus toggle
        set_overlay_input_focus(true);
        assert!(OVERLAY_INPUT_FOCUSED.load(Ordering::SeqCst));
        set_overlay_input_focus(false);
        assert!(!OVERLAY_INPUT_FOCUSED.load(Ordering::SeqCst));
    }

    #[test]
    fn windows_curated_apps_and_matrix_lookup_matches_known_targets() {
        use crate::app_matrix::{is_windows_untested, windows_overlay_supported};
        use crate::config::integration_bundle_matches;

        // Supported apps
        assert!(windows_overlay_supported("notepad.exe"));
        assert!(windows_overlay_supported(
            r"C:\Windows\System32\notepad.exe"
        ));
        assert!(windows_overlay_supported(r"c:\windows\notepad.exe"));

        // Untested apps
        assert!(is_windows_untested("chrome.exe"));
        assert!(is_windows_untested(
            r"C:\Program Files\Google\Chrome\Application\chrome.exe"
        ));
        assert!(is_windows_untested("code.exe"));
        assert!(is_windows_untested(
            r"C:\Users\User\AppData\Local\Programs\Microsoft VS Code\Code.exe"
        ));

        // Unknown app
        assert!(!windows_overlay_supported("unknown_app_xyz.exe"));
        assert!(!is_windows_untested("unknown_app_xyz.exe"));

        // Integration bundle matching
        assert!(integration_bundle_matches(
            "notepad.exe",
            r"C:\Windows\System32\notepad.exe"
        ));
        assert!(integration_bundle_matches(
            "chrome.exe",
            r"C:\Program Files\Google\Chrome\Application\chrome.exe"
        ));
        assert!(integration_bundle_matches(
            "com.apple.Notes",
            "com.apple.Notes"
        ));
        assert!(!integration_bundle_matches("notepad.exe", "calc.exe"));
    }

    #[test]
    fn work_area_uses_logical_units_on_scaled_monitors() {
        // A 150% 3840x2160 monitor right of a 2560-px primary, with a 72-px (physical) taskbar.
        let (mon_x, mon_y, _, _) =
            super::physical_to_logical_monitor_rect(2560, 0, 3840, 2160, 1.5);
        let work = super::overlay_work_area_from_physical((2560, 0, 3840, 2088), 1.5, mon_x, mon_y);
        assert!(work.x.abs() < 1e-9 && work.y.abs() < 1e-9);
        assert!((work.width - 2560.0).abs() < 1e-9);
        assert!((work.height - 1392.0).abs() < 1e-9);

        // A card near the bottom of that monitor must flip above the word instead of using the
        // physical height (2088), which would leave it running off-screen.
        let span = rect(300.0, 1330.0, 80.0, 22.0);
        let pop = compute_popover_rect(span, 246.0, 200.0, work, 8.0);
        assert!(pop.y + pop.height <= span.y - 8.0);
        assert!(pop.y + pop.height <= work.y + work.height);
    }

    #[test]
    fn popover_places_below_span_when_room_available() {
        let work_area = rect(0.0, 0.0, 1920.0, 1032.0);
        let span = rect(240.0, 300.0, 72.0, 22.0);
        let pop = compute_popover_rect(span, 246.0, 180.0, work_area, 8.0);

        assert!(pop.y >= span.y + span.height + 8.0);
        assert!(pop.y + pop.height <= work_area.y + work_area.height - 12.0);
    }

    #[test]
    fn popover_flips_strictly_above_span_near_bottom_of_work_area() {
        let work_area = rect(0.0, 0.0, 1920.0, 1032.0);
        let span = rect(320.0, 960.0, 84.0, 22.0);
        let pop = compute_popover_rect(span, 246.0, 200.0, work_area, 8.0);

        assert!(pop.y + pop.height <= span.y - 8.0);
        assert!(pop.y >= work_area.y + 12.0);
    }

    #[test]
    fn popover_clamps_horizontally_within_work_area() {
        let work_area = rect(0.0, 0.0, 1280.0, 720.0);
        let span = rect(1220.0, 200.0, 50.0, 22.0);
        let pop = compute_popover_rect(span, 246.0, 180.0, work_area, 8.0);

        assert!(pop.x + pop.width <= work_area.x + work_area.width - 12.0);
        assert!(pop.x >= work_area.x + 12.0);
    }

    #[test]
    fn snapshot_freeze_allows_typing_detection_only_on_windows() {
        // Non-Windows (macOS) freezes whenever cursor hovers interactive regions or a card is open.
        assert!(should_freeze_overlay_snapshot(
            false, false, true, false, false
        ));
        assert!(should_freeze_overlay_snapshot(
            false, false, false, true, false
        ));
        // Windows freezes only when dragging or typing inside the overlay input.
        assert!(!should_freeze_overlay_snapshot(
            true, false, true, true, false
        ));
        assert!(should_freeze_overlay_snapshot(
            true, true, false, false, false
        ));
        assert!(should_freeze_overlay_snapshot(
            true, false, false, false, true
        ));
    }

    #[test]
    fn typing_text_change_dismisses_open_popover_on_windows_only() {
        let mut state = active_state();
        state.frontend_card_rect = Some(rect(100.0, 200.0, 246.0, 180.0));

        // Non-Windows (macOS) does not auto-dismiss on text change.
        assert!(!dismiss_popover_on_text_change(
            false,
            &mut state,
            Some(42),
            Some(99)
        ));
        assert!(state.frontend_card_rect.is_some());

        // Windows keeps card when text hash is unchanged, and dismisses when it changes.
        assert!(!dismiss_popover_on_text_change(
            true,
            &mut state,
            Some(42),
            Some(42)
        ));
        assert!(state.frontend_card_rect.is_some());

        assert!(dismiss_popover_on_text_change(
            true,
            &mut state,
            Some(42),
            Some(99)
        ));
        assert!(state.frontend_card_rect.is_none());
    }

    #[test]
    fn physical_to_logical_monitor_rect_handles_ultrawide_and_dpi_scaling() {
        // 3440x1440 ultrawide at 125% scaling
        assert_eq!(
            physical_to_logical_monitor_rect(0, 0, 3440, 1440, 1.25),
            (0.0, 0.0, 2752.0, 1152.0)
        );
        // Secondary left ultrawide at 150% scaling with negative physical origin
        assert_eq!(
            physical_to_logical_monitor_rect(-3840, 0, 3840, 1600, 1.5),
            (-2560.0, 0.0, 2560.0, 1066.6666666666667)
        );
        // Degenerate zero scale safely falls back to 1.0
        assert_eq!(
            physical_to_logical_monitor_rect(0, 0, 1920, 1080, 0.0),
            (0.0, 0.0, 1920.0, 1080.0)
        );
    }

    #[test]
    fn windows_debug_env_flag_parses_truthy_values() {
        assert!(is_truthy_debug_env(Some("1")));
        assert!(is_truthy_debug_env(Some(" true ")));
        assert!(is_truthy_debug_env(Some("yes")));
        assert!(is_truthy_debug_env(Some("ON")));
        assert!(!is_truthy_debug_env(Some("0")));
        assert!(!is_truthy_debug_env(Some("")));
        assert!(!is_truthy_debug_env(None));
    }

    #[test]
    fn window_movement_state_suppresses_during_drag_resize_and_settle() {
        let t0 = Instant::now();
        let initial = WindowFrame {
            x: 100.0,
            y: 100.0,
            width: 1200.0,
            height: 800.0,
        };
        let mut tracker = WindowMovementState::default();

        // First observation of a stationary window does not suppress.
        assert!(!tracker.observe(42, initial, false, t0));

        // Moving the window frame suppresses and starts the settle window.
        let moved = WindowFrame {
            x: 140.0,
            ..initial
        };
        assert!(tracker.observe(42, moved, false, t0 + Duration::from_millis(50)));
        // Sub-threshold jitter stays suppressed during settle debounce, then clears after settle.
        assert!(tracker.observe(42, moved, false, t0 + Duration::from_millis(200)));
        assert!(!tracker.observe(
            42,
            moved,
            false,
            t0 + Duration::from_millis(50) + WINDOW_MOVEMENT_SETTLE_DELAY
        ));

        // OS-reported moving/resizing flag also suppresses and resets on new hwnd.
        assert!(tracker.observe(42, moved, true, t0 + Duration::from_secs(1)));
        assert!(!tracker.observe(99, initial, false, t0 + Duration::from_secs(1)));
    }

    #[test]
    fn verify_or_remap_span_handles_exact_shift_ambiguous_and_stale() {
        // Exact match at original span
        assert_eq!(
            verify_or_remap_span("We is ready.", 3, 5, "is", "We ", " ready."),
            Some((3, 5))
        );

        // Unrelated edit before the suggestion shifts offsets uniquely via context
        assert_eq!(
            verify_or_remap_span("Today, We is ready.", 3, 5, "is", "We ", " ready."),
            Some((10, 12))
        );

        // Ambiguous repeated phrase with identical context is rejected
        assert_eq!(
            verify_or_remap_span("We is ready and We is ready.", 3, 5, "is", "We ", " ready."),
            Some((3, 5))
        );
        assert_eq!(
            verify_or_remap_span(
                "Note: We is ready and We is ready.",
                3,
                5,
                "is",
                "We ",
                " ready."
            ),
            None
        );

        // Text changed inside the span -> rejected
        assert_eq!(
            verify_or_remap_span("We are ready.", 3, 5, "is", "We ", " ready."),
            None
        );
    }
}
