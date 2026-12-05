use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use windows::core::PCWSTR;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};
use windows::Win32::UI::Accessibility::HWINEVENTHOOK;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::Shell::ExtractIconExW;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::diagnose;
use crate::localization::{self, LanguageId, Strings};
use crate::models::AppUsageData;
use crate::native_interop::{
    self, Color, TIMER_COUNTDOWN, TIMER_POLL, TIMER_RESET_POLL, TIMER_SYSTEM, TIMER_UPDATE_CHECK,
    WM_APP_TRAY,
    WM_APP_USAGE_UPDATED,
};
use crate::poller;
use crate::sysinfo;
use crate::theme;
use crate::tray_icon;
use crate::updater::{self, InstallChannel, ReleaseDescriptor, UpdateCheckResult};

/// Wrapper to make HWND sendable across threads (safe for PostMessage usage)
#[derive(Clone, Copy)]
struct SendHwnd(isize);

unsafe impl Send for SendHwnd {}

impl SendHwnd {
    fn from_hwnd(hwnd: HWND) -> Self {
        Self(hwnd.0 as isize)
    }
    fn to_hwnd(self) -> HWND {
        HWND(self.0 as *mut _)
    }
}

/// Shared application state
struct AppState {
    hwnd: SendHwnd,
    taskbar_hwnd: Option<HWND>,
    tray_notify_hwnd: Option<HWND>,
    win_event_hook: Option<HWINEVENTHOOK>,
    is_dark: bool,
    embedded: bool,
    language_override: Option<LanguageId>,
    language: LanguageId,
    install_channel: InstallChannel,

    session_percent: f64,
    session_text: String,
    weekly_percent: f64,
    weekly_text: String,
    fable_weekly_percent: f64,
    fable_weekly_text: String,
    codex_session_percent: f64,
    codex_session_text: String,
    codex_weekly_percent: f64,
    codex_weekly_text: String,
    antigravity_session_percent: f64,
    antigravity_session_text: String,
    antigravity_weekly_percent: f64,
    antigravity_weekly_text: String,
    kimi_session_percent: f64,
    kimi_session_text: String,
    kimi_weekly_percent: f64,
    kimi_weekly_text: String,
    /// Grok Bot (Cursor plan) included usage for the current billing cycle.
    grok_percent: f64,
    grok_text: String,
    show_claude_code: bool,
    show_fable: bool,
    show_codex: bool,
    show_antigravity: bool,
    show_kimi: bool,
    show_grok: bool,
    /// Show CPU / RAM / commit / disk / network next to the usage bars.
    show_system: bool,

    data: Option<AppUsageData>,

    poll_interval_ms: u32,
    retry_count: u32,
    force_notify_auth_error: bool,
    auth_error_paused_polling: bool,
    auth_watch_mode: poller::CredentialWatchMode,
    auth_watch_snapshot: poller::CredentialWatchSnapshot,
    last_poll_ok: bool,
    /// Number of 5-second "past reset" polls fired since the data was last
    /// fresh. Capped so a provider that keeps reporting a stale reset time
    /// cannot keep the widget polling every 5 seconds forever.
    reset_poll_attempts: u32,
    update_status: UpdateStatus,
    last_update_check_unix: Option<u64>,

    /// Taskbar the widget is embedded in right now.
    taskbar_index: usize,
    /// Taskbar the user chose (persisted). Differs from `taskbar_index` only
    /// while that taskbar is temporarily gone — monitor asleep, explorer
    /// still rebuilding — in which case the widget parks on a fallback and
    /// moves back as soon as the wanted taskbar exists again.
    wanted_taskbar_index: usize,
    tray_offset: i32,
    dragging: bool,
    drag_start_mouse_x: i32,
    drag_start_client_x: i32,
    drag_start_offset: i32,

    widget_visible: bool,
}

#[derive(Clone, Debug)]
enum UpdateStatus {
    Idle,
    Checking,
    Applying,
    UpToDate,
    Available(ReleaseDescriptor),
}

const RETRY_BASE_MS: u32 = 30_000; // 30 seconds

/// Interval of the fast poll used right after a usage window's reset time.
const RESET_POLL_MS: u32 = 5_000;
/// Give up fast polling after this many attempts (1 minute at 5 s) and fall
/// back to the regular interval until the data is fresh again.
const MAX_RESET_POLL_ATTEMPTS: u32 = 12;

/// Set while a poll thread is running. Timers fire independently of how long
/// a poll takes (a CLI token refresh alone can block for 45 s), so without
/// this guard every tick stacks another poll — and another CLI process — on
/// top of the one still running.
static POLL_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

struct PollInFlightGuard;

impl Drop for PollInFlightGuard {
    fn drop(&mut self) {
        POLL_IN_FLIGHT.store(false, Ordering::SeqCst);
    }
}

const POLL_1_MIN: u32 = 60_000;
const POLL_5_MIN: u32 = 300_000;
const POLL_15_MIN: u32 = 900_000;
const POLL_1_HOUR: u32 = 3_600_000;

// Menu item IDs for update frequency
const IDM_FREQ_1MIN: u16 = 10;
const IDM_FREQ_5MIN: u16 = 11;
const IDM_FREQ_15MIN: u16 = 12;
const IDM_FREQ_1HOUR: u16 = 13;
const IDM_START_WITH_WINDOWS: u16 = 20;
const IDM_RESET_POSITION: u16 = 30;
const IDM_VERSION_ACTION: u16 = 31;
const IDM_LANG_SYSTEM: u16 = 40;
const IDM_LANG_ENGLISH: u16 = 41;
const IDM_LANG_DUTCH: u16 = 42;
const IDM_LANG_SPANISH: u16 = 43;
const IDM_LANG_FRENCH: u16 = 44;
const IDM_LANG_GERMAN: u16 = 45;
const IDM_LANG_JAPANESE: u16 = 46;
const IDM_LANG_KOREAN: u16 = 47;
const IDM_LANG_TRADITIONAL_CHINESE: u16 = 48;
const IDM_LANG_RUSSIAN: u16 = 49;
const IDM_LANG_PORTUGUESE_BRAZIL: u16 = 50;
const IDM_MODEL_CLAUDE_CODE: u16 = 60;
const IDM_MODEL_CODEX: u16 = 61;
const IDM_MODEL_ANTIGRAVITY: u16 = 62;
const IDM_MODEL_KIMI: u16 = 63;
const IDM_MODEL_GROK: u16 = 64;
const IDM_SHOW_SYSTEM: u16 = 70;
const IDM_RING_LAYOUT: u16 = 71;

/// Refresh interval for the local system stats block.
const SYSTEM_POLL_MS: u32 = 2_000;

const WM_DPICHANGED_MSG: u32 = 0x02E0;
const WM_APP_UPDATE_CHECK_COMPLETE: u32 = WM_APP + 2;
/// Posted by the taskbar watchdog when the user's preferred taskbar exists
/// again after the widget had to park on a fallback one.
const WM_APP_REATTACH: u32 = WM_APP + 4;
const TRAY_ICON_UPDATE_REPOSITION_SUPPRESS_MS: u64 = 750;

/// How often the watchdog thread polls for an explorer.exe restart (which
/// recreates the taskbar and wipes our tray-icon registration).
const TASKBAR_WATCH_INTERVAL_SECS: u64 = 2;

static SUPPRESS_TRAY_REPOSITION_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);

/// Current system DPI (96 = 100% scaling, 144 = 150%, 192 = 200%, etc.)
static CURRENT_DPI: AtomicU32 = AtomicU32::new(96);

/// Scale a base pixel value (designed at 96 DPI) to the current DPI.
fn sc(px: i32) -> i32 {
    let dpi = CURRENT_DPI.load(Ordering::Relaxed);
    (px as f64 * dpi as f64 / 96.0).round() as i32
}

/// Re-query the monitor DPI for our window and update the cached value.
/// Uses GetDpiForWindow which returns the live DPI (unlike GetDpiForSystem
/// which is cached at process startup and never changes).
fn refresh_dpi() {
    let hwnd = {
        let state = lock_state();
        state.as_ref().map(|s| s.hwnd.to_hwnd())
    };
    if let Some(hwnd) = hwnd {
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        if dpi > 0 {
            CURRENT_DPI.store(dpi, Ordering::Relaxed);
        }
    }
}

/// Spacing below which two relaunches are treated as a storm (e.g. explorer.exe
/// crash-looping); when detected we back off instead of spawning in a tight loop.
const RELAUNCH_THROTTLE_SECS: u64 = 10;
const RELAUNCH_BACKOFF_SECS: u64 = 30;
/// Environment flag set on a relaunched child so it waits for the previous
/// instance's single-instance mutex instead of exiting immediately.
const ENV_RELAUNCH: &str = "CCUM_RELAUNCH";
/// Unix timestamp (seconds) of the relaunch that spawned this process, passed to
/// the child so it can detect a relaunch storm.
const ENV_LAST_RELAUNCH_UNIX: &str = "CCUM_LAST_RELAUNCH_UNIX";

/// Relaunch the widget as a fresh process after explorer.exe has restarted.
///
/// When the shell restarts it destroys our embedded child window outright (the
/// window is gone, not merely orphaned - `IsWindow` returns false) and leaves
/// the UI thread parked in `GetMessage` with no window to recreate in place.
/// Spawning a clean new process - which re-embeds into the freshly created
/// taskbar - and exiting this one is the robust recovery. The child is flagged
/// via `ENV_RELAUNCH` so it waits for this instance's single-instance mutex to
/// be released before taking over (see the guard in `run`).
fn relaunch_self() {
    // Back off if we are relaunching very soon after the relaunch that spawned
    // us: that signals the shell is crash-looping, not a one-off restart.
    let now = now_unix_secs();
    let last = std::env::var(ENV_LAST_RELAUNCH_UNIX)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    if last != 0 && now.saturating_sub(last) < RELAUNCH_THROTTLE_SECS {
        diagnose::log("relaunch storm detected; backing off before relaunching");
        std::thread::sleep(Duration::from_secs(RELAUNCH_BACKOFF_SECS));
    }

    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            diagnose::log_error("watchdog: unable to resolve current executable", error);
            return;
        }
    };

    let args: Vec<String> = std::env::args().skip(1).collect();
    match std::process::Command::new(exe)
        .args(&args)
        .env(ENV_RELAUNCH, "1")
        .env(ENV_LAST_RELAUNCH_UNIX, now.to_string())
        .spawn()
    {
        Ok(_) => {
            diagnose::log("watchdog: relaunched fresh instance, exiting old one");
            std::process::exit(0);
        }
        Err(error) => {
            diagnose::log_error("watchdog: unable to spawn relaunched instance", error);
        }
    }
}

/// Detect explorer.exe restarts and recover from them.
///
/// Once explorer destroys the taskbar, our embedded child window is destroyed
/// and the UI message loop is dead, so recovery cannot happen in-process. This
/// dedicated thread (independent of the dead message loop) polls the taskbar
/// handle and, when it changes, relaunches the widget as a fresh process.
fn spawn_taskbar_watchdog() {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(TASKBAR_WATCH_INTERVAL_SECS));
        let (stored, wanted, hwnd) = {
            let state = lock_state();
            match state.as_ref() {
                Some(s) => (s.taskbar_hwnd, s.wanted_taskbar_index, s.hwnd),
                None => (None, 0, SendHwnd(0)),
            }
        };
        // Only relevant once we have embedded into a taskbar at least once.
        let Some(old) = stored else {
            continue;
        };
        let taskbars = native_interop::find_taskbars();
        if !taskbars.is_empty() && !taskbars.iter().any(|taskbar| taskbar.hwnd == old) {
            let new = taskbars[0].hwnd;
            diagnose::log(format!(
                "watchdog: taskbar changed old={:?} new={:?} -> relaunching",
                old.0, new.0
            ));
            relaunch_self();
            continue;
        }
        // Parked on a fallback taskbar (the wanted one was missing at attach
        // time)? Move back now that it exists. Must happen on the UI thread.
        if let Some(target) = taskbars.get(wanted) {
            if target.hwnd != old {
                diagnose::log(format!(
                    "watchdog: preferred taskbar index={wanted} is back -> re-attaching"
                ));
                unsafe {
                    let _ = PostMessageW(hwnd.to_hwnd(), WM_APP_REATTACH, WPARAM(0), LPARAM(0));
                }
            }
        }
    });
}

fn load_embedded_app_icons() -> (HICON, HICON) {
    unsafe {
        let mut exe_buf = [0u16; 260];
        let len = GetModuleFileNameW(None, &mut exe_buf) as usize;
        if len == 0 {
            return (HICON::default(), HICON::default());
        }

        let mut large_icon = HICON::default();
        let mut small_icon = HICON::default();
        let extracted = ExtractIconExW(
            PCWSTR::from_raw(exe_buf.as_ptr()),
            0,
            Some(&mut large_icon),
            Some(&mut small_icon),
            1,
        );

        if extracted == 0 {
            (HICON::default(), HICON::default())
        } else {
            (large_icon, small_icon)
        }
    }
}

unsafe impl Send for AppState {}

static STATE: Mutex<Option<AppState>> = Mutex::new(None);

/// Optional instance profile from `--profile <name>`. A profile gets its own
/// settings file, single-instance mutex and startup entry, so two widgets can
/// run side by side — e.g. the usage bars on the laptop taskbar and a
/// system-stats-only instance on an external monitor's taskbar.
static PROFILE: OnceLock<Option<String>> = OnceLock::new();

pub fn set_profile(name: Option<String>) {
    let _ = PROFILE.set(name);
}

fn profile() -> Option<&'static str> {
    PROFILE.get().and_then(|p| p.as_deref())
}

/// `-<profile>` for a named profile, empty for the default instance.
fn profile_suffix() -> String {
    profile().map(|p| format!("-{p}")).unwrap_or_default()
}

/// Lock STATE safely, recovering from poisoned mutex
fn lock_state() -> MutexGuard<'static, Option<AppState>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

fn settings_path() -> PathBuf {
    let appdata = std::env::var("APPDATA").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(appdata)
        .join("ClaudeCodeUsageMonitor")
        .join(format!("settings{}.json", profile_suffix()))
}

#[derive(Debug, Serialize, Deserialize)]
struct SettingsFile {
    #[serde(default)]
    tray_offset: i32,
    #[serde(default)]
    taskbar_index: usize,
    #[serde(default = "default_poll_interval")]
    poll_interval_ms: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_update_check_unix: Option<u64>,
    #[serde(default = "default_widget_visible")]
    widget_visible: bool,
    #[serde(default = "default_show_claude_code")]
    show_claude_code: bool,
    #[serde(default = "default_show_fable")]
    show_fable: bool,
    #[serde(default = "default_show_codex")]
    show_codex: bool,
    #[serde(default = "default_show_antigravity")]
    show_antigravity: bool,
    #[serde(default = "default_show_kimi")]
    show_kimi: bool,
    #[serde(default = "default_show_grok")]
    show_grok: bool,
    #[serde(default = "default_show_system")]
    show_system: bool,
    /// "claude" shows Antigravity's Claude/GPT quota group instead of Gemini.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    antigravity_group: Option<String>,
    /// "rings" draws one compact progress ring per provider (details on hover);
    /// anything else (or absent) keeps the labelled bars.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    layout: Option<String>,
    /// Grok (xAI) subscription credits via the `grok` CLI (ring layout only).
    #[serde(default = "default_show_xai_grok")]
    show_xai_grok: bool,
}

impl Default for SettingsFile {
    fn default() -> Self {
        Self {
            tray_offset: 0,
            taskbar_index: 0,
            poll_interval_ms: default_poll_interval(),
            language: None,
            last_update_check_unix: None,
            widget_visible: true,
            show_claude_code: true,
            show_fable: true,
            show_codex: false,
            show_antigravity: false,
            show_kimi: false,
            show_grok: default_show_grok(),
            show_system: true,
            antigravity_group: None,
            layout: None,
            show_xai_grok: default_show_xai_grok(),
        }
    }
}

fn default_show_kimi() -> bool {
    false
}

/// Grok reads the cursor-agent login of this Windows user, so by default only
/// the main (unnamed) instance shows it; named profiles opt in via the menu.
fn default_show_grok() -> bool {
    profile().is_none()
}

/// The grok CLI login belongs to this Windows user: main instance only by default.
fn default_show_xai_grok() -> bool {
    profile().is_none()
}

fn default_show_system() -> bool {
    true
}

fn default_poll_interval() -> u32 {
    POLL_15_MIN
}

fn default_widget_visible() -> bool {
    true
}

fn default_show_claude_code() -> bool {
    true
}

fn default_show_fable() -> bool {
    true
}

fn default_show_codex() -> bool {
    false
}

fn default_show_antigravity() -> bool {
    false
}

fn load_settings() -> SettingsFile {
    let content = match std::fs::read_to_string(settings_path()) {
        Ok(c) => c,
        // A named profile that has never been saved starts as a system-stats
        // only widget; the default instance keeps the usual Claude bars.
        Err(_) if profile().is_some() => {
            return SettingsFile {
                show_claude_code: false,
                show_fable: false,
                show_codex: false,
                show_antigravity: false,
                show_kimi: false,
                show_grok: false,
                show_system: true,
                show_xai_grok: false,
                ..SettingsFile::default()
            }
        }
        Err(_) => return SettingsFile::default(),
    };
    let mut settings: SettingsFile = serde_json::from_str(&content).unwrap_or_default();
    if !settings.show_claude_code
        && !settings.show_codex
        && !settings.show_antigravity
        && !settings.show_kimi
        && !settings.show_grok
        && !settings.show_system
    {
        settings.show_claude_code = true;
    }
    settings
}

fn save_settings(settings: &SettingsFile) {
    let path = settings_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(settings) {
        let _ = std::fs::write(path, json);
    }
}

fn save_state_settings() {
    let state = lock_state();
    if let Some(s) = state.as_ref() {
        save_settings(&SettingsFile {
            tray_offset: s.tray_offset,
            taskbar_index: s.wanted_taskbar_index,
            poll_interval_ms: s.poll_interval_ms,
            language: s
                .language_override
                .map(|language| language.code().to_string()),
            last_update_check_unix: s.last_update_check_unix,
            widget_visible: s.widget_visible,
            show_claude_code: s.show_claude_code,
            show_fable: s.show_fable,
            show_codex: s.show_codex,
            show_antigravity: s.show_antigravity,
            show_kimi: s.show_kimi,
            show_grok: s.show_grok,
            show_system: s.show_system,
            antigravity_group: poller::antigravity_claude_group().then(|| "claude".to_string()),
            layout: ring_layout_enabled().then(|| "rings".to_string()),
            show_xai_grok: SHOW_XAI_GROK.load(Ordering::Relaxed),
        });
    }
}

fn tray_icon_data_from_state() -> Vec<tray_icon::TrayIconData> {
    let state = lock_state();
    match state.as_ref() {
        Some(s) if s.last_poll_ok => {
            let mut icons = Vec::new();
            if s.show_claude_code {
                let mut tooltip = format!(
                    "{} 5h: {} | 7d: {}",
                    s.language.strings().claude_code_model,
                    s.session_text,
                    s.weekly_text
                );
                if s.show_fable {
                    tooltip.push_str(&format!(" | Fable 7d: {}", s.fable_weekly_text));
                }
                icons.push(tray_icon::TrayIconData {
                    kind: tray_icon::TrayIconKind::Claude,
                    percent: Some(s.session_percent),
                    tooltip,
                });
            }
            if s.show_codex {
                icons.push(tray_icon::TrayIconData {
                    kind: tray_icon::TrayIconKind::Codex,
                    percent: Some(s.codex_session_percent),
                    tooltip: format!(
                        "{} 5h: {} | 7d: {}",
                        s.language.strings().codex_model,
                        s.codex_session_text,
                        s.codex_weekly_text
                    ),
                });
            }
            if s.show_antigravity {
                icons.push(tray_icon::TrayIconData {
                    kind: tray_icon::TrayIconKind::Antigravity,
                    percent: Some(s.antigravity_session_percent),
                    tooltip: format!(
                        "{} 5h: {} | 7d: {}",
                        s.language.strings().antigravity_model,
                        s.antigravity_session_text,
                        s.antigravity_weekly_text
                    ),
                });
            }
            if s.show_kimi {
                icons.push(tray_icon::TrayIconData {
                    kind: tray_icon::TrayIconKind::Kimi,
                    percent: Some(s.kimi_session_percent),
                    tooltip: format!(
                        "{} 5h: {} | 7d: {}",
                        s.language.strings().kimi_model,
                        s.kimi_session_text,
                        s.kimi_weekly_text
                    ),
                });
            }
            icons
        }
        Some(s) => {
            let mut icons = Vec::new();
            if s.show_claude_code {
                icons.push(tray_icon::TrayIconData {
                    kind: tray_icon::TrayIconKind::Claude,
                    percent: None,
                    tooltip: s.language.strings().window_title.to_string(),
                });
            }
            if s.show_codex {
                icons.push(tray_icon::TrayIconData {
                    kind: tray_icon::TrayIconKind::Codex,
                    percent: None,
                    tooltip: s.language.strings().codex_window_title.to_string(),
                });
            }
            if s.show_antigravity {
                icons.push(tray_icon::TrayIconData {
                    kind: tray_icon::TrayIconKind::Antigravity,
                    percent: None,
                    tooltip: s.language.strings().antigravity_window_title.to_string(),
                });
            }
            if s.show_kimi {
                icons.push(tray_icon::TrayIconData {
                    kind: tray_icon::TrayIconKind::Kimi,
                    percent: None,
                    tooltip: s.language.strings().kimi_window_title.to_string(),
                });
            }
            icons
        }
        None => Vec::new(),
    }
}

fn sync_tray_icons(hwnd: HWND) {
    let icons = tray_icon_data_from_state();
    tray_icon::sync(hwnd, &icons);
}

fn toggle_widget_visibility(hwnd: HWND) {
    let new_visible = {
        let mut state = lock_state();
        if let Some(s) = state.as_mut() {
            s.widget_visible = !s.widget_visible;
            s.widget_visible
        } else {
            return;
        }
    };
    save_state_settings();
    unsafe {
        if new_visible {
            position_at_taskbar();
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            render_layered();
        } else {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

fn attach_to_taskbar(hwnd: HWND, requested_index: usize) -> bool {
    let taskbars = native_interop::find_taskbars();
    if taskbars.is_empty() {
        diagnose::log("taskbar not found; using fallback popup window");
        return false;
    }

    let index = requested_index.min(taskbars.len().saturating_sub(1));
    let taskbar = taskbars[index];
    diagnose::log(format!(
        "taskbar selected index={index} count={} hwnd={:?} rect=({}, {}, {}, {})",
        taskbars.len(),
        taskbar.hwnd,
        taskbar.rect.left,
        taskbar.rect.top,
        taskbar.rect.right,
        taskbar.rect.bottom
    ));

    let old_hook = {
        let mut state = lock_state();
        state.as_mut().and_then(|s| s.win_event_hook.take())
    };
    if let Some(hook) = old_hook {
        native_interop::unhook_win_event(hook);
    }

    native_interop::embed_in_taskbar(hwnd, taskbar.hwnd);

    let tray_notify = native_interop::find_child_window(taskbar.hwnd, "TrayNotifyWnd");
    if tray_notify.is_some() {
        diagnose::log("TrayNotifyWnd found");
    } else {
        diagnose::log("TrayNotifyWnd not found");
    }

    let hook = tray_notify.and_then(|tray_hwnd| {
        let thread_id = native_interop::get_window_thread_id(tray_hwnd);
        native_interop::set_tray_event_hook(thread_id, on_tray_location_changed)
    });
    if hook.is_some() {
        diagnose::log("tray event hook installed");
    } else {
        diagnose::log("tray event hook could not be installed");
    }

    let mut state = lock_state();
    if let Some(s) = state.as_mut() {
        s.taskbar_hwnd = Some(taskbar.hwnd);
        s.tray_notify_hwnd = tray_notify;
        s.win_event_hook = hook;
        s.taskbar_index = index;
        s.embedded = true;
    }
    true
}

fn taskbar_at_point(pt: POINT) -> Option<(usize, native_interop::TaskbarWindow)> {
    native_interop::find_taskbars()
        .into_iter()
        .enumerate()
        .find(|(_, taskbar)| {
            pt.x >= taskbar.rect.left
                && pt.x < taskbar.rect.right
                && pt.y >= taskbar.rect.top
                && pt.y < taskbar.rect.bottom
        })
}

fn tray_left_for_taskbar(taskbar_hwnd: HWND, taskbar_rect: RECT) -> i32 {
    let mut tray_left = taskbar_rect.right;
    if let Some(tray_hwnd) = native_interop::find_child_window(taskbar_hwnd, "TrayNotifyWnd") {
        if let Some(tray_rect) = native_interop::get_window_rect_safe(tray_hwnd) {
            tray_left = tray_rect.left;
        }
    }
    tray_left
}

fn clamp_offset_for_taskbar(taskbar_hwnd: HWND, taskbar_rect: RECT, offset: i32) -> i32 {
    let tray_left = tray_left_for_taskbar(taskbar_hwnd, taskbar_rect);
    let max_offset = (tray_left - taskbar_rect.left - total_widget_width()).max(0);
    offset.clamp(0, max_offset)
}

fn offset_for_drop_point(
    taskbar_hwnd: HWND,
    taskbar_rect: RECT,
    pt: POINT,
    drag_start_client_x: i32,
) -> i32 {
    let tray_left = tray_left_for_taskbar(taskbar_hwnd, taskbar_rect);
    let desired_left = pt.x - taskbar_rect.left - drag_start_client_x;
    let offset = tray_left - taskbar_rect.left - total_widget_width() - desired_left;
    clamp_offset_for_taskbar(taskbar_hwnd, taskbar_rect, offset)
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn update_check_interval() -> Duration {
    Duration::from_secs(24 * 60 * 60)
}

fn auto_update_check_due(last_update_check_unix: Option<u64>) -> bool {
    let Some(last_update_check_unix) = last_update_check_unix else {
        return true;
    };

    now_unix_secs().saturating_sub(last_update_check_unix) >= update_check_interval().as_secs()
}

fn schedule_auto_update_check(hwnd: HWND) {
    let delay_ms = {
        let state = lock_state();
        let Some(s) = state.as_ref() else {
            return;
        };

        if auto_update_check_due(s.last_update_check_unix) {
            None
        } else {
            let elapsed = now_unix_secs().saturating_sub(s.last_update_check_unix.unwrap_or(0));
            let remaining_secs = update_check_interval().as_secs().saturating_sub(elapsed);
            Some((remaining_secs.saturating_mul(1000)).min(u32::MAX as u64) as u32)
        }
    };

    unsafe {
        let _ = KillTimer(hwnd, TIMER_UPDATE_CHECK);
        if let Some(delay_ms) = delay_ms {
            SetTimer(hwnd, TIMER_UPDATE_CHECK, delay_ms.max(1), None);
        }
    }
}

fn refresh_usage_texts(state: &mut AppState) {
    if !state.last_poll_ok {
        return;
    }

    let strings = state.language.strings();
    let Some(data) = state.data.as_ref() else {
        return;
    };

    if let Some(claude_code) = data.claude_code.as_ref() {
        state.session_text = poller::format_line(&claude_code.session, strings);
        state.weekly_text = poller::format_line(&claude_code.weekly, strings);
        state.fable_weekly_text = match claude_code.model_weekly.as_ref() {
            Some(section) => poller::format_line(section, strings),
            None => "--".to_string(),
        };
    } else if state.show_claude_code {
        state.session_text = "!".to_string();
        state.weekly_text = "!".to_string();
        state.fable_weekly_text = "!".to_string();
    }

    if let Some(codex) = data.codex.as_ref() {
        state.codex_session_text =
            if codex.session.resets_at.is_none() && codex.session.percentage == 0.0 {
                "--".to_string()
            } else {
                poller::format_line(&codex.session, strings)
            };
        state.codex_weekly_text = poller::format_line(&codex.weekly, strings);
    } else if state.show_codex {
        state.codex_session_text = "!".to_string();
        state.codex_weekly_text = "!".to_string();
    }

    if let Some(antigravity) = data.antigravity.as_ref() {
        state.antigravity_session_text = poller::format_line(&antigravity.session, strings);
        state.antigravity_weekly_text =
            if antigravity.weekly.resets_at.is_none() && antigravity.weekly.percentage == 0.0 {
                "--".to_string()
            } else {
                poller::format_line(&antigravity.weekly, strings)
            };
        *ANTIGRAVITY_BARS.lock().unwrap_or_else(|p| p.into_inner()) = AntigravityBars {
            gemini: antigravity.gemini_session.as_ref().map(|section| {
                (section.percentage, poller::format_line(section, strings))
            }),
            argon: antigravity.model_weekly.as_ref().map(|section| {
                (section.percentage, poller::format_line(section, strings))
            }),
            plan_label: antigravity.plan_label.clone(),
        };
    } else if state.show_antigravity {
        state.antigravity_session_text = "!".to_string();
        state.antigravity_weekly_text = "!".to_string();
        *ANTIGRAVITY_BARS.lock().unwrap_or_else(|p| p.into_inner()) = AntigravityBars::default();
    }

    if let Some(kimi) = data.kimi.as_ref() {
        state.kimi_session_text = poller::format_line(&kimi.session, strings);
        state.kimi_weekly_text = poller::format_line(&kimi.weekly, strings);
    } else if state.show_kimi {
        state.kimi_session_text = "!".to_string();
        state.kimi_weekly_text = "!".to_string();
    }

    if let Some(grok) = data.grok.as_ref() {
        let text = poller::format_line(&grok.weekly, strings);
        state.grok_text = if data.grok_stale {
            mark_stale(&text)
        } else {
            text
        };
    } else if data.grok_unavailable {
        state.grok_text = "n/a".to_string();
    } else if state.show_grok {
        state.grok_text = "!".to_string();
    }
}

/// Subtle, width-neutral stale marker: "45%\u{00b7}6d" -> "45%~6d", "45%" -> "45%~".
fn mark_stale(text: &str) -> String {
    if text.contains('\u{00b7}') {
        text.replace('\u{00b7}', "~")
    } else {
        format!("{text}~")
    }
}

fn set_window_title(hwnd: HWND, strings: Strings) {
    unsafe {
        let title = native_interop::wide_str(strings.window_title);
        let _ = SetWindowTextW(hwnd, PCWSTR::from_raw(title.as_ptr()));
    }
}

fn show_info_message(hwnd: HWND, title: &str, message: &str) {
    unsafe {
        let title_wide = native_interop::wide_str(title);
        let message_wide = native_interop::wide_str(message);
        let _ = MessageBoxW(
            hwnd,
            PCWSTR::from_raw(message_wide.as_ptr()),
            PCWSTR::from_raw(title_wide.as_ptr()),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

fn show_error_message(hwnd: HWND, title: &str, message: &str) {
    unsafe {
        let title_wide = native_interop::wide_str(title);
        let message_wide = native_interop::wide_str(message);
        let _ = MessageBoxW(
            hwnd,
            PCWSTR::from_raw(message_wide.as_ptr()),
            PCWSTR::from_raw(title_wide.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}

fn show_update_prompt(hwnd: HWND, strings: Strings, release: &ReleaseDescriptor) -> bool {
    let message = strings
        .update_prompt_now
        .replace("{version}", &release.latest_version);

    unsafe {
        let title_wide = native_interop::wide_str(strings.update_available);
        let message_wide = native_interop::wide_str(&message);
        MessageBoxW(
            hwnd,
            PCWSTR::from_raw(message_wide.as_ptr()),
            PCWSTR::from_raw(title_wide.as_ptr()),
            MB_YESNO | MB_ICONQUESTION,
        ) == IDYES
    }
}

fn apply_language_to_state(state: &mut AppState, language_override: Option<LanguageId>) {
    state.language_override = language_override;
    state.language = localization::resolve_language(language_override);
    set_window_title(state.hwnd.to_hwnd(), state.language.strings());
    refresh_usage_texts(state);
}

fn update_language_change() -> bool {
    let mut state = lock_state();
    let Some(app_state) = state.as_mut() else {
        return false;
    };

    if app_state.language_override.is_some() {
        return false;
    }

    let new_language = localization::detect_system_language();
    if new_language == app_state.language {
        return false;
    }

    apply_language_to_state(app_state, None);
    true
}

fn version_action_label(
    strings: Strings,
    language: LanguageId,
    install_channel: InstallChannel,
    status: &UpdateStatus,
) -> String {
    let current = env!("CARGO_PKG_VERSION");
    match status {
        UpdateStatus::Idle => format!("v{current} - {}", strings.check_for_updates),
        UpdateStatus::Checking => format!("v{current} - {}", strings.checking_for_updates),
        UpdateStatus::Applying => format!("v{current} - {}", strings.applying_update),
        UpdateStatus::UpToDate => format!("v{current} - {}", strings.up_to_date_short),
        UpdateStatus::Available(release) => match install_channel {
            InstallChannel::Portable => {
                format!(
                    "v{current} - {} v{}",
                    strings.update_to, release.latest_version
                )
            }
            InstallChannel::Winget => format!(
                "v{current} - {} v{}",
                localization::update_via_winget(language),
                release.latest_version
            ),
        },
    }
}

fn begin_update_check(hwnd: HWND, interactive: bool) {
    let send_hwnd = SendHwnd::from_hwnd(hwnd);
    let (strings, install_channel) = {
        let mut state = lock_state();
        let Some(app_state) = state.as_mut() else {
            return;
        };

        if matches!(
            app_state.update_status,
            UpdateStatus::Checking | UpdateStatus::Applying
        ) {
            if interactive {
                show_info_message(
                    hwnd,
                    app_state.language.strings().updates,
                    app_state.language.strings().update_in_progress,
                );
            }
            return;
        }

        app_state.update_status = UpdateStatus::Checking;
        (app_state.language.strings(), app_state.install_channel)
    };

    std::thread::spawn(move || {
        let hwnd = send_hwnd.to_hwnd();
        let checked_at = now_unix_secs();
        match updater::check_for_updates() {
            Ok(UpdateCheckResult::UpToDate) => {
                {
                    let mut state = lock_state();
                    if let Some(s) = state.as_mut() {
                        s.update_status = UpdateStatus::UpToDate;
                        s.last_update_check_unix = Some(checked_at);
                    }
                }
                save_state_settings();
                if interactive {
                    show_info_message(hwnd, strings.updates, strings.up_to_date);
                }
                unsafe {
                    let _ = PostMessageW(hwnd, WM_APP_UPDATE_CHECK_COMPLETE, WPARAM(0), LPARAM(0));
                }
            }
            Ok(UpdateCheckResult::Available(release)) => {
                {
                    let mut state = lock_state();
                    if let Some(s) = state.as_mut() {
                        s.update_status = UpdateStatus::Available(release.clone());
                        s.last_update_check_unix = Some(checked_at);
                    }
                }
                save_state_settings();
                if interactive && show_update_prompt(hwnd, strings, &release) {
                    match install_channel {
                        InstallChannel::Portable => begin_update_apply(hwnd, release),
                        InstallChannel::Winget => begin_winget_update(hwnd),
                    }
                }
                unsafe {
                    let _ = PostMessageW(hwnd, WM_APP_UPDATE_CHECK_COMPLETE, WPARAM(0), LPARAM(0));
                }
            }
            Err(error) => {
                {
                    let mut state = lock_state();
                    if let Some(s) = state.as_mut() {
                        s.update_status = UpdateStatus::Idle;
                        s.last_update_check_unix = Some(checked_at);
                    }
                }
                save_state_settings();
                if interactive {
                    let message = format!("{}.\n\n{}", strings.update_failed, error);
                    show_error_message(hwnd, strings.updates, &message);
                }
                unsafe {
                    let _ = PostMessageW(hwnd, WM_APP_UPDATE_CHECK_COMPLETE, WPARAM(0), LPARAM(0));
                }
            }
        }
    });
}

fn begin_update_apply(hwnd: HWND, release: ReleaseDescriptor) {
    let send_hwnd = SendHwnd::from_hwnd(hwnd);
    let strings = {
        let mut state = lock_state();
        let Some(app_state) = state.as_mut() else {
            return;
        };

        if matches!(
            app_state.update_status,
            UpdateStatus::Checking | UpdateStatus::Applying
        ) {
            show_info_message(
                hwnd,
                app_state.language.strings().updates,
                app_state.language.strings().update_in_progress,
            );
            return;
        }

        app_state.update_status = UpdateStatus::Applying;
        app_state.language.strings()
    };

    std::thread::spawn(move || {
        let hwnd = send_hwnd.to_hwnd();
        match updater::begin_self_update(&release) {
            Ok(()) => unsafe {
                let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
            },
            Err(error) => {
                {
                    let mut state = lock_state();
                    if let Some(s) = state.as_mut() {
                        s.update_status = UpdateStatus::Available(release);
                    }
                }
                let message = format!("{}.\n\n{}", strings.update_failed, error);
                show_error_message(hwnd, strings.updates, &message);
                unsafe {
                    let _ = PostMessageW(hwnd, WM_APP_UPDATE_CHECK_COMPLETE, WPARAM(0), LPARAM(0));
                }
            }
        }
    });
}

fn begin_winget_update(hwnd: HWND) {
    let strings = {
        let state = lock_state();
        state.as_ref().map(|s| s.language.strings())
    }
    .unwrap_or(LanguageId::English.strings());

    match updater::begin_winget_update() {
        Ok(()) => unsafe {
            let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
        },
        Err(error) => {
            let message = format!("{}.\n\n{}", strings.update_failed, error);
            show_error_message(hwnd, strings.updates, &message);
        }
    }
}

const STARTUP_REGISTRY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const STARTUP_REGISTRY_KEY: &str = "ClaudeCodeUsageMonitor";

/// Run-key value name; a profile instance gets its own entry.
fn startup_registry_key() -> String {
    format!("{STARTUP_REGISTRY_KEY}{}", profile_suffix())
}

/// The command stored in the Run key: the bare exe path for the default
/// instance (unchanged from upstream), `"exe" --profile <name>` otherwise.
fn startup_command(exe: &str) -> String {
    let cmd = match profile() {
        Some(name) => format!("\"{exe}\" --profile {name}"),
        None => exe.to_string(),
    };
    match std::env::var("CLAUDE_CONFIG_DIR") {
        Ok(dir) if profile().is_some() => format!("{cmd} --claude-config-dir \"{dir}\""),
        _ => cmd,
    }
}

/// Returns true only if the startup registry value points to this executable.
fn is_startup_enabled() -> bool {
    unsafe {
        let path = native_interop::wide_str(STARTUP_REGISTRY_PATH);
        let key_name = native_interop::wide_str(&startup_registry_key());

        let mut hkey = HKEY::default();
        let result = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR::from_raw(path.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        );
        if result.is_err() {
            return false;
        }

        // Query the size of the value
        let mut data_size: u32 = 0;
        let result = RegQueryValueExW(
            hkey,
            PCWSTR::from_raw(key_name.as_ptr()),
            None,
            None,
            None,
            Some(&mut data_size),
        );
        if result.is_err() || data_size == 0 {
            let _ = RegCloseKey(hkey);
            return false;
        }

        // Read the value
        let mut buf = vec![0u8; data_size as usize];
        let result = RegQueryValueExW(
            hkey,
            PCWSTR::from_raw(key_name.as_ptr()),
            None,
            None,
            Some(buf.as_mut_ptr()),
            Some(&mut data_size),
        );
        let _ = RegCloseKey(hkey);
        if result.is_err() {
            return false;
        }

        // Convert the registry value (UTF-16) to a string
        let wide_slice =
            std::slice::from_raw_parts(buf.as_ptr() as *const u16, data_size as usize / 2);
        let reg_value = String::from_utf16_lossy(wide_slice)
            .trim_end_matches('\0')
            .to_string();

        // Get the current executable path
        let mut exe_buf = [0u16; 260];
        let len = GetModuleFileNameW(None, &mut exe_buf) as usize;
        if len == 0 {
            return false;
        }
        let current_exe = String::from_utf16_lossy(&exe_buf[..len]);
        let expected = startup_command(&current_exe);

        // Case-insensitive comparison (Windows paths are case-insensitive)
        reg_value.eq_ignore_ascii_case(&expected)
    }
}

fn set_startup_enabled(enable: bool) {
    unsafe {
        let path = native_interop::wide_str(STARTUP_REGISTRY_PATH);

        let mut hkey = HKEY::default();
        let result = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR::from_raw(path.as_ptr()),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        );
        if result.is_err() {
            return;
        }

        let key_name = native_interop::wide_str(&startup_registry_key());

        if enable {
            let mut exe_buf = [0u16; 260];
            let len = GetModuleFileNameW(None, &mut exe_buf) as usize;
            if len > 0 {
                let command = startup_command(&String::from_utf16_lossy(&exe_buf[..len]));
                // wide_str appends the null terminator.
                let command_wide = native_interop::wide_str(&command);
                let byte_len = command_wide.len() * 2;
                let _ = RegSetValueExW(
                    hkey,
                    PCWSTR::from_raw(key_name.as_ptr()),
                    0,
                    REG_SZ,
                    Some(std::slice::from_raw_parts(
                        command_wide.as_ptr() as *const u8,
                        byte_len,
                    )),
                );
            }
        } else {
            let _ = RegDeleteValueW(hkey, PCWSTR::from_raw(key_name.as_ptr()));
        }

        let _ = RegCloseKey(hkey);
    }
}

// Dimensions matching the C# version
const SEGMENT_W: i32 = 6;
const SEGMENT_H: i32 = 13;
const SEGMENT_GAP: i32 = 1;
const CORNER_RADIUS: i32 = 2;

const LEFT_DIVIDER_W: i32 = 3;
const DIVIDER_RIGHT_MARGIN: i32 = 6;
const LOGO_SIZE: i32 = 13;
const LOGO_RIGHT_MARGIN: i32 = 4;

const SEGMENTS_PER_BAR: i32 = 4;
const PROVIDER_GAP: i32 = 10;
const BAR_LABEL_SHORT_W: i32 = 20;
const BAR_LABEL_LONG_W: i32 = 33;
const CLAUDE_BAR_LABELS: [&str; 3] = ["5h", "Wk", "Fable"];
const ANTIGRAVITY_BAR_LABELS: [&str; 4] = ["C5h", "CWk", "G5h", "Argon"];
/// Width reserved after the Antigravity bars for "agi", "agi free", or "agi Pro".
const AGI_ROW_LABEL_W: i32 = 56;

#[derive(Clone, Default)]
struct AntigravityBars {
    gemini: Option<(f64, String)>,
    argon: Option<(f64, String)>,
    plan_label: Option<String>,
}

/// Extra Antigravity buckets and plan, set by `refresh_usage_texts`.
static ANTIGRAVITY_BARS: Mutex<AntigravityBars> = Mutex::new(AntigravityBars {
    gemini: None,
    argon: None,
    plan_label: None,
});
/// Grok has no logo mask: the bar label names the provider instead.
const GROK_BAR_LABEL: &str = "Grok";

const LOGO_MASK_SIZE: usize = 64;
static CLAUDE_LOGO_MASK: &[u8] = include_bytes!("logo_masks/claude.alpha");
static CODEX_LOGO_MASK: &[u8] = include_bytes!("logo_masks/openai.alpha");
static ANTIGRAVITY_LOGO_MASK: &[u8] = include_bytes!("logo_masks/antigravity.alpha");
static KIMI_LOGO_MASK: &[u8] = include_bytes!("logo_masks/kimi.alpha");
/// Cursor cube and Grok (xAI) mark, rasterised from the same SVG paths the
/// artron bot (OpenBot) sidebar uses.
static CURSOR_LOGO_MASK: &[u8] = include_bytes!("logo_masks/cursor.alpha");
static XAI_GROK_LOGO_MASK: &[u8] = include_bytes!("logo_masks/grok.alpha");
const BAR_RIGHT_MARGIN: i32 = 4;
const TEXT_WIDTH: i32 = 48; // "100%·6d" (Segoe UI 12px)
const MODEL_RIGHT_MARGIN: i32 = 3;
const RIGHT_MARGIN: i32 = 1;
const WIDGET_HEIGHT: i32 = 46;

// System stats block (to the right of the provider bars). Two text rows,
// mirroring the Rainmeter illustro layout the user replaced:
//   row 1: CPU xx%   RAM xx%   SWAP xx%   <ip>
//   row 2: C: used/total GB   D: ...   ↑ up   ↓ down
// Every slot has a fixed width so values don't jitter as digits change.
const SYSTEM_GAP: i32 = 12;
const SYSTEM_DIVIDER_W: i32 = 1;
const SYSTEM_ITEM_GAP: i32 = 6;
const SYS_CPU_W: i32 = 56; // "CPU 100%"
const SYS_RAM_W: i32 = 56; // "RAM 100%"
const SYS_SWAP_W: i32 = 62; // "SWAP 100%"
const SYS_NET_W: i32 = 52; // "↑999.9K/s"
const SYS_DISK_W: i32 = 62; // "C: 237/268"
const SYS_IP_W: i32 = 76; // "27.130.158.45" (15-char IPs clip slightly)
/// Values at or above this are drawn in the warning colour.
const SYS_WARN_PERCENT: f64 = 90.0;

fn system_disk_count() -> usize {
    sysinfo::latest()
        .map(|stats| stats.disks.len())
        .unwrap_or(2)
        .clamp(1, sysinfo::MAX_DISKS)
}

fn system_row1_width() -> i32 {
    sc(SYS_CPU_W) + sc(SYS_RAM_W) + sc(SYS_SWAP_W) + sc(SYS_IP_W) + sc(SYSTEM_ITEM_GAP) * 3
}

fn system_row2_width(disk_count: usize) -> i32 {
    let disks = disk_count.max(1) as i32;
    sc(SYS_DISK_W) * disks + sc(SYS_NET_W) * 2 + sc(SYSTEM_ITEM_GAP) * (disks + 1)
}

/// Width of the whole system block, including the gap and divider that
/// separate it from the provider bars when there are any.
fn system_section_width(disk_count: usize, with_divider: bool) -> i32 {
    let divider = if with_divider {
        sc(SYSTEM_GAP) + sc(SYSTEM_DIVIDER_W) + sc(SYSTEM_GAP)
    } else {
        0
    };
    divider + system_row1_width().max(system_row2_width(disk_count))
}

fn system_warn_color(is_dark: bool) -> Color {
    if is_dark {
        Color::from_hex("#F07A6A")
    } else {
        Color::from_hex("#C8402E")
    }
}

fn is_drag_handle_point(client_x: i32, client_y: i32) -> bool {
    let divider_h = sc(25);
    let divider_top = (sc(WIDGET_HEIGHT) - divider_h) / 2;
    client_x >= 0
        && client_x < sc(LEFT_DIVIDER_W)
        && client_y >= divider_top
        && client_y < divider_top + divider_h
}

fn cursor_is_on_drag_handle(hwnd: HWND) -> bool {
    unsafe {
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_err() || !ScreenToClient(hwnd, &mut pt).as_bool() {
            return false;
        }
        is_drag_handle_point(pt.x, pt.y)
    }
}

fn bar_label_width(label: &str) -> i32 {
    if label.chars().count() > 2 {
        BAR_LABEL_LONG_W
    } else {
        BAR_LABEL_SHORT_W
    }
}

fn bar_track_width() -> i32 {
    (sc(SEGMENT_W) + sc(SEGMENT_GAP)) * SEGMENTS_PER_BAR - sc(SEGMENT_GAP)
}

fn bar_slot_width(label: &str) -> i32 {
    sc(bar_label_width(label)) + bar_track_width() + sc(BAR_RIGHT_MARGIN) + sc(TEXT_WIDTH)
}

fn provider_section_width(labels: &[&str]) -> i32 {
    sc(LOGO_SIZE)
        + sc(LOGO_RIGHT_MARGIN)
        + labels.iter().map(|label| bar_slot_width(label)).sum::<i32>()
        + sc(MODEL_RIGHT_MARGIN) * (labels.len() as i32 - 1).max(0)
}

/// A provider section drawn without a logo (see `draw_provider_section`).
fn unbranded_section_width(labels: &[&str]) -> i32 {
    provider_section_width(labels) - sc(LOGO_SIZE) - sc(LOGO_RIGHT_MARGIN)
}

/// Row 1 holds the first visible provider's labeled bars; row 2 holds the
/// remaining providers side by side. Width reserves every possible bar slot
/// so it stays constant while data-dependent bars ("--") come and go.
fn total_widget_width_for_flags(
    show_claude_code: bool,
    show_fable: bool,
    show_codex: bool,
    show_antigravity: bool,
    show_kimi: bool,
    show_grok: bool,
    show_system: bool,
) -> i32 {
    if ring_layout_enabled() {
        let providers = show_claude_code as usize
            + show_codex as usize
            + show_antigravity as usize
            + show_kimi as usize
            + show_grok as usize
            + SHOW_XAI_GROK.load(Ordering::Relaxed) as usize;
        let system = if show_system { system_ring_count() } else { 0 };
        return ring_layout_width(providers, system);
    }
    let providers = provider_rows_width(
        show_claude_code,
        show_fable,
        show_codex,
        show_antigravity,
        show_kimi,
        show_grok,
    );
    let system = if show_system {
        system_section_width(system_disk_count(), providers > 0)
    } else {
        0
    };
    sc(LEFT_DIVIDER_W) + sc(DIVIDER_RIGHT_MARGIN) + providers + system + sc(RIGHT_MARGIN)
}

/// Width of the provider block: the wider of row 1 and row 2.
fn provider_rows_width(
    show_claude_code: bool,
    show_fable: bool,
    show_codex: bool,
    show_antigravity: bool,
    show_kimi: bool,
    show_grok: bool,
) -> i32 {
    let claude_labels: &[&str] = if show_fable {
        &CLAUDE_BAR_LABELS
    } else {
        &CLAUDE_BAR_LABELS[..2]
    };
    let mut sections = Vec::new();
    if show_claude_code {
        sections.push(provider_section_width(claude_labels));
    }
    if show_codex {
        // Codex only shows Wk on most plans (no 5h quota), so reserve one slot.
        sections.push(provider_section_width(&[CLAUDE_BAR_LABELS[1]]));
    }
    if show_grok {
        sections.push(unbranded_section_width(&[GROK_BAR_LABEL]));
    }
    if show_antigravity {
        let ag_labels: &[&str] = if ANTIGRAVITY_BARS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .argon
            .is_some()
        {
            &ANTIGRAVITY_BAR_LABELS
        } else {
            &ANTIGRAVITY_BAR_LABELS[..3]
        };
        sections.push(
            provider_section_width(ag_labels) + sc(MODEL_RIGHT_MARGIN) + sc(AGI_ROW_LABEL_W),
        );
    }
    if show_kimi {
        sections.push(provider_section_width(&CLAUDE_BAR_LABELS[..2]));
    }
    if sections.is_empty() {
        // System-stats-only instance: no provider block at all.
        return 0;
    }
    let row1 = sections[0];
    let row2: i32 = if sections.len() > 1 {
        sections[1..].iter().sum::<i32>() + sc(PROVIDER_GAP) * (sections.len() as i32 - 2)
    } else {
        0
    };
    row1.max(row2)
}

fn total_widget_width_for_state(state: &AppState) -> i32 {
    total_widget_width_for_flags(
        state.show_claude_code,
        state.show_fable,
        state.show_codex,
        state.show_antigravity,
        state.show_kimi,
        state.show_grok,
        state.show_system,
    )
}

fn total_widget_width() -> i32 {
    let state = lock_state();
    state
        .as_ref()
        .map(total_widget_width_for_state)
        .unwrap_or_else(|| {
            total_widget_width_for_flags(true, true, false, false, false, false, true)
        })
}

fn claude_accent_color() -> Color {
    Color::from_hex("#D97757")
}

fn codex_accent_color(is_dark: bool) -> Color {
    if is_dark {
        Color::from_hex("#F5F5F5")
    } else {
        Color::from_hex("#1F1F1F")
    }
}

fn antigravity_accent_color() -> Color {
    Color::from_hex("#4285F4")
}

fn kimi_accent_color(_is_dark: bool) -> Color {
    Color::from_hex("#FF6482")
}

fn fable_accent_color(is_dark: bool) -> Color {
    if is_dark {
        Color::from_hex("#F09A7A")
    } else {
        Color::from_hex("#A94F32")
    }
}

fn claude_usage_text_color(is_dark: bool) -> Color {
    if is_dark {
        Color::from_hex("#F09A7A")
    } else {
        Color::from_hex("#A94F32")
    }
}

fn codex_usage_text_color(is_dark: bool) -> Color {
    if is_dark {
        Color::from_hex("#F5F5F5")
    } else {
        Color::from_hex("#1F1F1F")
    }
}

fn antigravity_usage_text_color(is_dark: bool) -> Color {
    if is_dark {
        Color::from_hex("#8AB4F8")
    } else {
        Color::from_hex("#1967D2")
    }
}

fn kimi_usage_text_color(_is_dark: bool) -> Color {
    Color::from_hex("#FF6482")
}

fn grok_accent_color(is_dark: bool) -> Color {
    if is_dark {
        Color::from_hex("#9AA8FF")
    } else {
        Color::from_hex("#4353C8")
    }
}

fn grok_usage_text_color(is_dark: bool) -> Color {
    grok_accent_color(is_dark)
}

pub fn run() {
    // Enable Per-Monitor DPI Awareness V2 for crisp rendering at any scale factor
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CURRENT_DPI.store(GetDpiForSystem(), Ordering::Relaxed);
    }
    diagnose::log("window::run started");

    // Single-instance guard: exit if another instance is running, but take over
    // if the previous instance crashed and left the mutex abandoned.
    const WAIT_OBJECT_0_VALUE: u32 = 0;
    const WAIT_ABANDONED_VALUE: u32 = 0x00000080;
    const WAIT_TIMEOUT_VALUE: u32 = 0x00000102;
    let is_relaunch = std::env::var(ENV_RELAUNCH).is_ok();
    let mutex_name = native_interop::wide_str(&format!(
        "Global\\ClaudeCodeUsageMonitor{}",
        profile_suffix()
    ));
    let _mutex = unsafe {
        let handle = CreateMutexW(None, true, PCWSTR::from_raw(mutex_name.as_ptr()));
        match handle {
            Ok(h) => {
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    let timeout_ms = if is_relaunch { 10_000 } else { 2_000 };
                    if is_relaunch {
                        diagnose::log("relaunch: waiting for previous instance to exit");
                    } else {
                        diagnose::log("single-instance mutex exists; checking for abandoned/crashed instance");
                    }
                    let wait_result = WaitForSingleObject(h, timeout_ms);
                    match wait_result.0 {
                        WAIT_OBJECT_0_VALUE | WAIT_ABANDONED_VALUE => {
                            diagnose::log("taking over single-instance mutex");
                        }
                        WAIT_TIMEOUT_VALUE => {
                            diagnose::log("startup aborted: another instance is already running");
                            return;
                        }
                        _ => {
                            diagnose::log(format!(
                                "startup aborted: single-instance wait failed ({wait_result:?})"
                            ));
                            return;
                        }
                    }
                }
                h
            }
            Err(error) => {
                diagnose::log_error(
                    "startup aborted: unable to create single-instance mutex",
                    error,
                );
                return;
            }
        }
    };

    let class_name = native_interop::wide_str("ClaudeCodeUsageMonitor");

    unsafe {
        let hinstance = GetModuleHandleW(PCWSTR::null()).unwrap();
        let (large_icon, small_icon) = load_embedded_app_icons();

        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: HINSTANCE(hinstance.0),
            hIcon: large_icon,
            hIconSm: small_icon,
            hCursor: LoadCursorW(HINSTANCE::default(), IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH(std::ptr::null_mut()),
            lpszClassName: PCWSTR::from_raw(class_name.as_ptr()),
            ..Default::default()
        };

        let atom = RegisterClassExW(&wc);
        if atom == 0 {
            diagnose::log("RegisterClassExW returned 0");
        }

        let settings = load_settings();
        RING_LAYOUT.store(settings.layout.as_deref() == Some("rings"), Ordering::Relaxed);
        SHOW_XAI_GROK.store(settings.show_xai_grok, Ordering::Relaxed);
        poller::set_antigravity_claude_group(settings.antigravity_group.as_deref() == Some("claude"));
        let language_override = settings.language.as_deref().and_then(LanguageId::from_code);
        let language = localization::resolve_language(language_override);
        let install_channel = updater::current_install_channel();

        // Create as layered popup (will be reparented into taskbar)
        let title = native_interop::wide_str(language.strings().window_title);
        let initial_width = total_widget_width_for_flags(
            settings.show_claude_code,
            settings.show_fable,
            settings.show_codex,
            settings.show_antigravity,
            settings.show_kimi,
            settings.show_grok,
            settings.show_system,
        );
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_NOACTIVATE,
            PCWSTR::from_raw(class_name.as_ptr()),
            PCWSTR::from_raw(title.as_ptr()),
            WS_POPUP,
            0,
            0,
            initial_width,
            sc(WIDGET_HEIGHT),
            HWND::default(),
            HMENU::default(),
            hinstance,
            None,
        )
        .unwrap();

        if !large_icon.is_invalid() {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                WPARAM(ICON_BIG as usize),
                LPARAM(large_icon.0 as isize),
            );
        }
        if !small_icon.is_invalid() {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                WPARAM(ICON_SMALL as usize),
                LPARAM(small_icon.0 as isize),
            );
        }

        diagnose::log(format!("main window created hwnd={:?}", hwnd));

        let is_dark = theme::is_dark_mode();
        let mut embedded = false;

        {
            let mut state = lock_state();
            *state = Some(AppState {
                hwnd: SendHwnd::from_hwnd(hwnd),
                taskbar_hwnd: None,
                tray_notify_hwnd: None,
                win_event_hook: None,
                is_dark,
                embedded: false,
                language_override,
                language,
                install_channel,
                session_percent: 0.0,
                session_text: "--".to_string(),
                weekly_percent: 0.0,
                weekly_text: "--".to_string(),
                fable_weekly_percent: 0.0,
                fable_weekly_text: "--".to_string(),
                codex_session_percent: 0.0,
                codex_session_text: "--".to_string(),
                codex_weekly_percent: 0.0,
                codex_weekly_text: "--".to_string(),
                antigravity_session_percent: 0.0,
                antigravity_session_text: "--".to_string(),
                antigravity_weekly_percent: 0.0,
                antigravity_weekly_text: "--".to_string(),
                kimi_session_percent: 0.0,
                kimi_session_text: "--".to_string(),
                kimi_weekly_percent: 0.0,
                kimi_weekly_text: "--".to_string(),
                grok_percent: 0.0,
                grok_text: "--".to_string(),
                show_claude_code: settings.show_claude_code,
                show_fable: settings.show_fable,
                show_codex: settings.show_codex,
                show_antigravity: settings.show_antigravity,
                show_kimi: settings.show_kimi,
                show_grok: settings.show_grok,
                show_system: settings.show_system,
                data: None,
                poll_interval_ms: settings.poll_interval_ms,
                retry_count: 0,
                force_notify_auth_error: false,
                auth_error_paused_polling: false,
                auth_watch_mode: poller::CredentialWatchMode::ActiveSource,
                auth_watch_snapshot: Vec::new(),
                last_poll_ok: false,
                reset_poll_attempts: 0,
                update_status: UpdateStatus::Idle,
                last_update_check_unix: settings.last_update_check_unix,
                taskbar_index: settings.taskbar_index,
                wanted_taskbar_index: settings.taskbar_index,
                tray_offset: settings.tray_offset,
                dragging: false,
                drag_start_mouse_x: 0,
                drag_start_client_x: 0,
                drag_start_offset: 0,
                widget_visible: settings.widget_visible,
            });
        }

        // Try to embed in taskbar
        if attach_to_taskbar(hwnd, settings.taskbar_index) {
            embedded = true;
        }

        // If not embedded, fall back to topmost popup with SetLayeredWindowAttributes
        if !embedded {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }

        // Register system tray icon(s)
        sync_tray_icons(hwnd);

        // Position and show (only if widget_visible preference is true)
        position_at_taskbar();
        if settings.widget_visible {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        diagnose::log("window shown");

        // Initial render via UpdateLayeredWindow (for embedded) or InvalidateRect (fallback)
        render_layered();

        // Poll timer: 15 minutes. A system-stats-only instance has no
        // provider to poll, so it never touches the usage APIs.
        let has_providers = settings.show_claude_code
            || settings.show_codex
            || settings.show_antigravity
            || settings.show_kimi
            || settings.show_grok;
        let initial_poll_ms = {
            let state = lock_state();
            state
                .as_ref()
                .map(|s| s.poll_interval_ms)
                .unwrap_or(POLL_15_MIN)
        };
        if has_providers {
            SetTimer(hwnd, TIMER_POLL, initial_poll_ms, None);
        }

        // Local system stats (CPU / RAM / disk / network) every 2 s.
        if settings.show_system {
            sysinfo::start_public_ip_refresher();
            sysinfo::sample();
            SetTimer(hwnd, TIMER_SYSTEM, SYSTEM_POLL_MS, None);
        }

        // Watch for explorer.exe restarts so we can re-embed and re-add the tray
        // icon (the shell discards tray registrations when it restarts). This
        // runs on a dedicated thread, NOT a window timer: once explorer destroys
        // the taskbar, our embedded child window stops receiving all messages
        // (WM_TIMER included), so a timer would never fire again.
        spawn_taskbar_watchdog();

        // Initial poll
        if has_providers {
            let send_hwnd = SendHwnd::from_hwnd(hwnd);
            std::thread::spawn(move || {
                diagnose::log("initial poll thread started");
                do_poll(send_hwnd);
            });
        }

        // Only the default instance checks for updates; a profile instance
        // shares the same exe and would just race it.
        if profile().is_none() {
            schedule_auto_update_check(hwnd);
            let should_check_updates = {
                let state = lock_state();
                state
                    .as_ref()
                    .map(|s| auto_update_check_due(s.last_update_check_unix))
                    .unwrap_or(false)
            };
            if should_check_updates {
                begin_update_check(hwnd, false);
            }
        }

        // Initial theme check
        check_theme_change();

        // Message loop
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Render widget content and push to the layered window via UpdateLayeredWindow.
/// Renders fully opaque with the actual taskbar background colour so that
/// ClearType sub-pixel font rendering can be used for crisp, OS-native text.
fn render_layered() {
    refresh_dpi();
    let (
        hwnd_val,
        is_dark,
        embedded,
        strings,
        session_pct,
        session_text,
        weekly_pct,
        weekly_text,
        fable_weekly_pct,
        fable_weekly_text,
        codex_session_pct,
        codex_session_text,
        codex_weekly_pct,
        codex_weekly_text,
        antigravity_session_pct,
        antigravity_session_text,
        antigravity_weekly_pct,
        antigravity_weekly_text,
        kimi_session_pct,
        kimi_session_text,
        kimi_weekly_pct,
        kimi_weekly_text,
        grok_pct,
        grok_text,
        show_claude_code,
        show_fable,
        show_codex,
        show_antigravity,
        show_kimi,
        show_grok,
        show_system,
    ) = {
        let state = lock_state();
        match state.as_ref() {
            Some(s) => (
                s.hwnd,
                s.is_dark,
                s.embedded,
                s.language.strings(),
                s.session_percent,
                s.session_text.clone(),
                s.weekly_percent,
                s.weekly_text.clone(),
                s.fable_weekly_percent,
                s.fable_weekly_text.clone(),
                s.codex_session_percent,
                s.codex_session_text.clone(),
                s.codex_weekly_percent,
                s.codex_weekly_text.clone(),
                s.antigravity_session_percent,
                s.antigravity_session_text.clone(),
                s.antigravity_weekly_percent,
                s.antigravity_weekly_text.clone(),
                s.kimi_session_percent,
                s.kimi_session_text.clone(),
                s.kimi_weekly_percent,
                s.kimi_weekly_text.clone(),
                s.grok_percent,
                s.grok_text.clone(),
                s.show_claude_code,
                s.show_fable,
                s.show_codex,
                s.show_antigravity,
                s.show_kimi,
                s.show_grok,
                s.show_system,
            ),
            None => return,
        }
    };
    let system = if show_system {
        sysinfo::latest()
    } else {
        None
    };

    let hwnd = hwnd_val.to_hwnd();

    // For non-embedded fallback, just invalidate and let WM_PAINT handle it
    if !embedded {
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
        return;
    }

    let width = total_widget_width();
    let height = sc(WIDGET_HEIGHT);

    let accent = claude_accent_color();
    let codex_accent = codex_accent_color(is_dark);
    let antigravity_accent = antigravity_accent_color();
    let kimi_accent = kimi_accent_color(is_dark);
    let track = if is_dark {
        Color::from_hex("#444444")
    } else {
        Color::from_hex("#AAAAAA")
    };
    let text_color = if is_dark {
        Color::from_hex("#888888")
    } else {
        Color::from_hex("#404040")
    };
    let bg_color = if is_dark {
        Color::from_hex("#1C1C1C")
    } else {
        Color::from_hex("#F3F3F3")
    };

    unsafe {
        let screen_dc = GetDC(hwnd);

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0, // BI_RGB
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let mem_dc = CreateCompatibleDC(screen_dc);
        let dib =
            CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap_or_default();

        if dib.is_invalid() || bits.is_null() {
            let _ = DeleteDC(mem_dc);
            ReleaseDC(hwnd, screen_dc);
            return;
        }

        let old_bmp = SelectObject(mem_dc, dib);
        let pixel_count = (width * height) as usize;

        // Render once with the actual taskbar background colour.
        // Using an opaque background lets us use CLEARTYPE_QUALITY for
        // sub-pixel font rendering that matches the rest of the OS.
        paint_content(
            mem_dc,
            width,
            height,
            is_dark,
            &bg_color,
            &text_color,
            &accent,
            &track,
            strings,
            session_pct,
            &session_text,
            weekly_pct,
            &weekly_text,
            fable_weekly_pct,
            &fable_weekly_text,
            codex_session_pct,
            &codex_session_text,
            codex_weekly_pct,
            &codex_weekly_text,
            antigravity_session_pct,
            &antigravity_session_text,
            antigravity_weekly_pct,
            &antigravity_weekly_text,
            kimi_session_pct,
            &kimi_session_text,
            kimi_weekly_pct,
            &kimi_weekly_text,
            grok_pct,
            &grok_text,
            show_claude_code,
            show_fable,
            show_codex,
            show_antigravity,
            show_kimi,
            show_grok,
            &codex_accent,
            &antigravity_accent,
            &kimi_accent,
            show_system,
            system.as_ref(),
        );

        // Background pixels → alpha 1 (nearly invisible but still hittable for right-click).
        // Content pixels → fully opaque (preserves ClearType sub-pixel rendering).
        let bg_bgr = bg_color.to_colorref();
        let pixel_data = std::slice::from_raw_parts_mut(bits as *mut u32, pixel_count);
        for px in pixel_data.iter_mut() {
            let rgb = *px & 0x00FFFFFF;
            if rgb == bg_bgr {
                *px = 0x01000000;
            } else {
                *px = rgb | 0xFF000000;
            }
        }

        // Push to window via UpdateLayeredWindow
        let pt_src = POINT { x: 0, y: 0 };
        let sz = SIZE {
            cx: width,
            cy: height,
        };
        let blend = BLENDFUNCTION {
            BlendOp: 0, // AC_SRC_OVER
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: 1, // AC_SRC_ALPHA
        };

        let _ = UpdateLayeredWindow(
            hwnd,
            screen_dc,
            None,
            Some(&sz),
            mem_dc,
            Some(&pt_src),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );

        // Cleanup
        SelectObject(mem_dc, old_bmp);
        let _ = DeleteObject(dib);
        let _ = DeleteDC(mem_dc);
        ReleaseDC(hwnd, screen_dc);
    }
    // Keep an open hover tooltip in step with fresh data (countdowns, system stats).
    refresh_ring_tip(hwnd);
}

/// Paint all widget content onto a DC with a given background color.
fn paint_content(
    hdc: HDC,
    width: i32,
    height: i32,
    is_dark: bool,
    bg: &Color,
    text_color: &Color,
    accent: &Color,
    track: &Color,
    _strings: Strings,
    session_pct: f64,
    session_text: &str,
    weekly_pct: f64,
    weekly_text: &str,
    fable_weekly_pct: f64,
    fable_weekly_text: &str,
    codex_session_pct: f64,
    codex_session_text: &str,
    codex_weekly_pct: f64,
    codex_weekly_text: &str,
    antigravity_session_pct: f64,
    antigravity_session_text: &str,
    antigravity_weekly_pct: f64,
    antigravity_weekly_text: &str,
    kimi_session_pct: f64,
    kimi_session_text: &str,
    kimi_weekly_pct: f64,
    kimi_weekly_text: &str,
    grok_pct: f64,
    grok_text: &str,
    show_claude_code: bool,
    show_fable: bool,
    show_codex: bool,
    show_antigravity: bool,
    show_kimi: bool,
    show_grok: bool,
    codex_accent: &Color,
    antigravity_accent: &Color,
    kimi_accent: &Color,
    show_system: bool,
    system: Option<&sysinfo::SystemStats>,
) {
    if ring_layout_enabled() {
        let items = current_ring_items();
        paint_rings(hdc, width, height, is_dark, bg, text_color, &items);
        return;
    }
    unsafe {
        let client_rect = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };

        let bg_brush = CreateSolidBrush(COLORREF(bg.to_colorref()));
        FillRect(hdc, &client_rect, bg_brush);
        let _ = DeleteObject(bg_brush);

        // Left divider
        let divider_h = sc(25);
        let divider_top = (height - divider_h) / 2;
        let divider_bottom = divider_top + divider_h;

        let (div_left, div_right) = if is_dark {
            ((80, 80, 80), (40, 40, 40))
        } else {
            ((160, 160, 160), (230, 230, 230))
        };

        let left_brush = CreateSolidBrush(COLORREF(native_interop::colorref(
            div_left.0, div_left.1, div_left.2,
        )));
        let left_rect = RECT {
            left: 0,
            top: divider_top,
            right: sc(2),
            bottom: divider_bottom,
        };
        FillRect(hdc, &left_rect, left_brush);
        let _ = DeleteObject(left_brush);

        let right_brush = CreateSolidBrush(COLORREF(native_interop::colorref(
            div_right.0,
            div_right.1,
            div_right.2,
        )));
        let right_rect = RECT {
            left: sc(2),
            top: divider_top,
            right: sc(3),
            bottom: divider_bottom,
        };
        FillRect(hdc, &right_rect, right_brush);
        let _ = DeleteObject(right_brush);

        let content_x = sc(LEFT_DIVIDER_W) + sc(DIVIDER_RIGHT_MARGIN);
        let row2_y = height - sc(5) - sc(SEGMENT_H);
        let row1_y = row2_y - sc(10) - sc(SEGMENT_H);

        let _ = SetBkMode(hdc, TRANSPARENT);
        let _ = SetTextColor(hdc, COLORREF(text_color.to_colorref()));

        let font_name = native_interop::wide_str("Segoe UI");
        let font = CreateFontW(
            sc(-12),
            0,
            0,
            0,
            FW_MEDIUM.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_TT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            CLEARTYPE_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            PCWSTR::from_raw(font_name.as_ptr()),
        );
        let old_font = SelectObject(hdc, font);

        let visible_providers = show_claude_code as i32
            + show_codex as i32
            + show_antigravity as i32
            + show_kimi as i32
            + show_grok as i32;
        let use_model_text_colors = visible_providers > 1 || (show_claude_code && show_fable);
        let claude_value_color = if use_model_text_colors {
            claude_usage_text_color(is_dark)
        } else {
            *text_color
        };
        let codex_value_color = if use_model_text_colors {
            codex_usage_text_color(is_dark)
        } else {
            *text_color
        };
        let antigravity_value_color = if use_model_text_colors {
            antigravity_usage_text_color(is_dark)
        } else {
            *text_color
        };
        let kimi_value_color = if use_model_text_colors {
            kimi_usage_text_color(is_dark)
        } else {
            *text_color
        };
        let grok_accent = grok_accent_color(is_dark);
        let grok_value_color = if use_model_text_colors {
            grok_usage_text_color(is_dark)
        } else {
            *text_color
        };

        let antigravity_bars = ANTIGRAVITY_BARS.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let mut sections: Vec<ProviderSection> = Vec::new();
        if show_claude_code {
            let mut bars = vec![
                ProviderBar {
                    label: CLAUDE_BAR_LABELS[0],
                    percent: session_pct,
                    text: session_text,
                    accent: *accent,
                    value_color: claude_value_color,
                },
                ProviderBar {
                    label: CLAUDE_BAR_LABELS[1],
                    percent: weekly_pct,
                    text: weekly_text,
                    accent: *accent,
                    value_color: claude_value_color,
                },
            ];
            if show_fable && fable_weekly_text != "--" {
                let fable_accent = fable_accent_color(is_dark);
                bars.push(ProviderBar {
                    label: CLAUDE_BAR_LABELS[2],
                    percent: fable_weekly_pct,
                    text: fable_weekly_text,
                    accent: fable_accent,
                    value_color: fable_accent,
                });
            }
            sections.push(ProviderSection {
                mask: CLAUDE_LOGO_MASK,
                tint: *accent,
                bars,
                order: 0,
                gap: sc(PROVIDER_GAP),
                tag: None,
            });
        }
        if show_codex {
            let mut bars = Vec::new();
            // Codex has no 5h quota on most plans; only show the session bar
            // when the API actually reports one so the Wk bar sits flush with
            // the Codex logo.
            if codex_session_text != "--" {
                bars.push(ProviderBar {
                    label: CLAUDE_BAR_LABELS[0],
                    percent: codex_session_pct,
                    text: codex_session_text,
                    accent: *codex_accent,
                    value_color: codex_value_color,
                });
            }
            bars.push(ProviderBar {
                label: CLAUDE_BAR_LABELS[1],
                percent: codex_weekly_pct,
                text: codex_weekly_text,
                accent: *codex_accent,
                value_color: codex_value_color,
            });
            sections.push(ProviderSection {
                mask: CODEX_LOGO_MASK,
                tint: *codex_accent,
                bars,
                order: 2,
                gap: sc(PROVIDER_GAP),
                tag: None,
            });
        }
        if show_grok {
            // Same order as Codex: the stable sort keeps Grok right after it.
            sections.push(ProviderSection {
                mask: &[],
                tint: grok_accent,
                bars: vec![ProviderBar {
                    label: GROK_BAR_LABEL,
                    percent: grok_pct,
                    text: grok_text,
                    accent: grok_accent,
                    value_color: grok_value_color,
                }],
                order: 2,
                gap: sc(PROVIDER_GAP),
                tag: None,
            });
        }
        if show_antigravity {
            let mut bars = vec![ProviderBar {
                label: ANTIGRAVITY_BAR_LABELS[0],
                percent: antigravity_session_pct,
                text: antigravity_session_text,
                accent: *antigravity_accent,
                value_color: antigravity_value_color,
            }];
            if antigravity_weekly_text != "--" {
                bars.push(ProviderBar {
                    label: ANTIGRAVITY_BAR_LABELS[1],
                    percent: antigravity_weekly_pct,
                    text: antigravity_weekly_text,
                    accent: *antigravity_accent,
                    value_color: antigravity_value_color,
                });
            } else {
                // Reserve the weekly slot so rows stay aligned, rendered blank.
                bars.push(ProviderBar {
                    label: ANTIGRAVITY_BAR_LABELS[1],
                    percent: 0.0,
                    text: "",
                    accent: *antigravity_accent,
                    value_color: antigravity_value_color,
                });
            }
            if let Some((percent, text)) = antigravity_bars.gemini.as_ref() {
                bars.push(ProviderBar {
                    label: ANTIGRAVITY_BAR_LABELS[2],
                    percent: *percent,
                    text,
                    accent: *antigravity_accent,
                    value_color: antigravity_value_color,
                });
            } else {
                bars.push(ProviderBar {
                    label: ANTIGRAVITY_BAR_LABELS[2],
                    percent: 0.0,
                    text: "",
                    accent: *antigravity_accent,
                    value_color: antigravity_value_color,
                });
            }
            if let Some((percent, text)) = antigravity_bars.argon.as_ref() {
                bars.push(ProviderBar {
                    label: ANTIGRAVITY_BAR_LABELS[3],
                    percent: *percent,
                    text,
                    accent: *antigravity_accent,
                    value_color: antigravity_value_color,
                });
            }
            let tag = Some(match antigravity_bars.plan_label.as_deref() {
                Some(plan) => format!("agi {plan}"),
                None => "agi".to_string(),
            });
            sections.push(ProviderSection {
                mask: ANTIGRAVITY_LOGO_MASK,
                tint: *antigravity_accent,
                bars,
                order: 3,
                gap: sc(PROVIDER_GAP),
                tag,
            });
        }
        if show_kimi {
            let mut bars = Vec::new();
            // Keep the session slot visible (empty if unavailable) so the 5h/Wk
            // progress bars line up across rows.
            if kimi_session_text != "--" {
                bars.push(ProviderBar {
                    label: CLAUDE_BAR_LABELS[0],
                    percent: kimi_session_pct,
                    text: kimi_session_text,
                    accent: *kimi_accent,
                    value_color: kimi_value_color,
                });
            } else {
                bars.push(ProviderBar {
                    label: CLAUDE_BAR_LABELS[0],
                    percent: 0.0,
                    text: "",
                    accent: *kimi_accent,
                    value_color: kimi_value_color,
                });
            }
            bars.push(ProviderBar {
                label: CLAUDE_BAR_LABELS[1],
                percent: kimi_weekly_pct,
                text: kimi_weekly_text,
                accent: *kimi_accent,
                value_color: kimi_value_color,
            });
            sections.push(ProviderSection {
                mask: KIMI_LOGO_MASK,
                tint: *kimi_accent,
                bars,
                order: 1,
                gap: sc(4),
                tag: None,
            });
        }

        sections.sort_by_key(|s| s.order);
        let mut section_iter = sections.iter();
        if let Some(first) = section_iter.next() {
            draw_provider_section(hdc, content_x, row1_y, first, track, bg, text_color);
        }
        let mut row2_x = content_x;
        for section in section_iter {
            row2_x = draw_provider_section(hdc, row2_x, row2_y, section, track, bg, text_color)
                + section.gap;
        }

        // Logged-in Claude account nickname, right-aligned in the free space of row 2.
        // Hidden when Antigravity is on that row so the "agi" plan label is not crowded
        // by the Claude account nickname ("sarocha").
        if show_claude_code && !show_antigravity {
            if let Some(nick) = claude_account_nick() {
                let providers_w = provider_rows_width(
                    show_claude_code,
                    show_fable,
                    show_codex,
                    show_antigravity,
                    show_kimi,
                    show_grok,
                );
                let mut wide: Vec<u16> = nick.encode_utf16().collect();
                let mut rect = RECT {
                    left: row2_x,
                    top: row2_y,
                    right: content_x + providers_w,
                    bottom: row2_y + sc(SEGMENT_H),
                };
                if rect.right > rect.left {
                    let _ = SetTextColor(hdc, COLORREF(text_color.to_colorref()));
                    let _ = DrawTextW(
                        hdc,
                        &mut wide,
                        &mut rect,
                        DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                    );
                }
            }
        }

        if show_system {
            let providers_w = provider_rows_width(
                show_claude_code,
                show_fable,
                show_codex,
                show_antigravity,
                show_kimi,
                show_grok,
            );
            let sys_x = if providers_w > 0 {
                let divider_x = content_x + providers_w + sc(SYSTEM_GAP);
                let divider_brush = CreateSolidBrush(COLORREF(native_interop::colorref(
                    div_left.0, div_left.1, div_left.2,
                )));
                let divider_rect = RECT {
                    left: divider_x,
                    top: divider_top,
                    right: divider_x + sc(SYSTEM_DIVIDER_W),
                    bottom: divider_bottom,
                };
                FillRect(hdc, &divider_rect, divider_brush);
                let _ = DeleteObject(divider_brush);
                divider_x + sc(SYSTEM_DIVIDER_W) + sc(SYSTEM_GAP)
            } else {
                content_x
            };
            draw_system_rows(hdc, sys_x, row1_y, row2_y, system, text_color, is_dark);
        }

        SelectObject(hdc, old_font);
        let _ = DeleteObject(font);
    }
}

const CLAUDE_MAIN_ACCOUNT: &str = "artroninnovative@gmail.com";

/// Nickname of the Claude account logged in on this machine ("artron" for the
/// main account, else the email's first word: sarocha.pao@gmail.com -> sarocha).
/// Prefers the token's owner from the profile API; falls back to .claude.json
/// (which can be stale) only when the API is unavailable, and shows nothing while
/// the first lookup is in flight. Re-checks at most once a minute; honours CLAUDE_CONFIG_DIR.
static NICK_CACHE: Mutex<Option<(Instant, Option<String>)>> = Mutex::new(None);

/// Profile lookup landed with a different email: drop the cached nick and repaint now.
fn on_claude_profile_changed() {
    if let Ok(mut cache) = NICK_CACHE.lock() {
        *cache = None;
    }
    let hwnd = lock_state().as_ref().map(|s| s.hwnd);
    if let Some(hwnd) = hwnd {
        unsafe {
            let _ = PostMessageW(hwnd.to_hwnd(), WM_APP_USAGE_UPDATED, WPARAM(0), LPARAM(0));
        }
    }
}

fn claude_account_nick() -> Option<String> {
    let mut cache = NICK_CACHE.lock().ok()?;
    if let Some((at, nick)) = cache.as_ref() {
        if at.elapsed() < Duration::from_secs(60) {
            return nick.clone();
        }
    }
    let path = match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) => std::path::PathBuf::from(dir).join(".claude.json"),
        None => dirs::home_dir()?.join(".claude.json"),
    };
    let email = match crate::poller::claude_account_email_cached(on_claude_profile_changed) {
        crate::poller::ProfileEmail::Known(email) => Some(email),
        // Don't cache: the callback repaints as soon as the lookup lands.
        crate::poller::ProfileEmail::Pending => return None,
        crate::poller::ProfileEmail::Unavailable => std::fs::read_to_string(path)
            .ok()
            .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok())
            .and_then(|v| v["oauthAccount"]["emailAddress"].as_str().map(str::to_string)),
    };
    let nick = email
        .map(|email| {
            if email == CLAUDE_MAIN_ACCOUNT {
                "artron".to_string()
            } else {
                email.split(['.', '@']).next().unwrap_or(&email).to_string()
            }
        });
    *cache = Some((Instant::now(), nick.clone()));
    nick
}

/// Draw one left-aligned text slot of fixed width; returns the x after it.
fn draw_text_slot(hdc: HDC, x: i32, y: i32, width: i32, text: &str, color: &Color) -> i32 {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    let mut rect = RECT {
        left: x,
        top: y,
        right: x + width,
        bottom: y + sc(SEGMENT_H),
    };
    unsafe {
        let _ = SetTextColor(hdc, COLORREF(color.to_colorref()));
        let _ = DrawTextW(
            hdc,
            &mut wide,
            &mut rect,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
    }
    x + width
}

/// The system-stats block. `None` (no sample yet) renders placeholders so
/// the widget width doesn't jump when the first sample lands.
fn draw_system_rows(
    hdc: HDC,
    x: i32,
    row1_y: i32,
    row2_y: i32,
    system: Option<&sysinfo::SystemStats>,
    text_color: &Color,
    is_dark: bool,
) {
    let warn = system_warn_color(is_dark);
    let gap = sc(SYSTEM_ITEM_GAP);
    let color_for = |percent: f64| -> Color {
        if percent >= SYS_WARN_PERCENT {
            warn
        } else {
            *text_color
        }
    };

    let (cpu, ram, swap, ip) = match system {
        Some(s) => (
            (format!("CPU {:.0}%", s.cpu_percent), color_for(s.cpu_percent)),
            (format!("RAM {:.0}%", s.ram_percent), color_for(s.ram_percent)),
            (format!("SWAP {:.0}%", s.swap_percent), color_for(s.swap_percent)),
            s.ip.clone(),
        ),
        None => (
            ("CPU --".to_string(), *text_color),
            ("RAM --".to_string(), *text_color),
            ("SWAP --".to_string(), *text_color),
            "--".to_string(),
        ),
    };

    let mut cur = x;
    cur = draw_text_slot(hdc, cur, row1_y, sc(SYS_CPU_W), &cpu.0, &cpu.1) + gap;
    cur = draw_text_slot(hdc, cur, row1_y, sc(SYS_RAM_W), &ram.0, &ram.1) + gap;
    cur = draw_text_slot(hdc, cur, row1_y, sc(SYS_SWAP_W), &swap.0, &swap.1) + gap;
    draw_text_slot(hdc, cur, row1_y, sc(SYS_IP_W), &ip, text_color);

    let mut cur = x;
    match system {
        Some(s) if !s.disks.is_empty() => {
            for disk in s.disks.iter().take(sysinfo::MAX_DISKS) {
                let text = format!("{} {}", disk.label, sysinfo::format_disk(disk));
                cur = draw_text_slot(hdc, cur, row2_y, sc(SYS_DISK_W), &text, &color_for(disk.percent))
                    + gap;
            }
        }
        _ => {
            cur = draw_text_slot(hdc, cur, row2_y, sc(SYS_DISK_W), "C: --", text_color) + gap;
        }
    }
    let (up, down) = match system {
        Some(s) => (
            format!("\u{2191}{}", sysinfo::format_rate(s.upload_bps)),
            format!("\u{2193}{}", sysinfo::format_rate(s.download_bps)),
        ),
        None => ("\u{2191}--".to_string(), "\u{2193}--".to_string()),
    };
    cur = draw_text_slot(hdc, cur, row2_y, sc(SYS_NET_W), &up, text_color) + gap;
    draw_text_slot(hdc, cur, row2_y, sc(SYS_NET_W), &down, text_color);
}

fn do_poll(send_hwnd: SendHwnd) {
    if POLL_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        diagnose::log("poll skipped: previous poll still running");
        return;
    }
    let _in_flight = PollInFlightGuard;

    let hwnd = send_hwnd.to_hwnd();
    let (show_claude_code, show_codex, show_antigravity, show_kimi, show_grok) = {
        let state = lock_state();
        state
            .as_ref()
            .map(|s| {
                (
                    s.show_claude_code,
                    s.show_codex,
                    s.show_antigravity,
                    s.show_kimi,
                    s.show_grok,
                )
            })
            .unwrap_or((true, false, false, false, false))
    };

    if SHOW_XAI_GROK.load(Ordering::Relaxed) {
        let result = poller::poll_xai_grok();
        *XAI_GROK_DATA.lock().unwrap_or_else(|p| p.into_inner()) = Some(result);
    }

    match poller::poll(show_claude_code, show_codex, show_antigravity, show_kimi, show_grok) {
        Ok(data) => {
            let mut state = lock_state();
            if let Some(s) = state.as_mut() {
                if let Some(claude_code) = data.claude_code.as_ref() {
                    s.session_percent = claude_code.session.percentage;
                    s.weekly_percent = claude_code.weekly.percentage;
                    s.fable_weekly_percent = claude_code
                        .model_weekly
                        .as_ref()
                        .map(|section| section.percentage)
                        .unwrap_or(0.0);
                } else if s.show_claude_code {
                    s.session_percent = 0.0;
                    s.weekly_percent = 0.0;
                    s.fable_weekly_percent = 0.0;
                }
                if let Some(codex) = data.codex.as_ref() {
                    s.codex_session_percent = codex.session.percentage;
                    s.codex_weekly_percent = codex.weekly.percentage;
                } else if s.show_codex {
                    s.codex_session_percent = 0.0;
                    s.codex_weekly_percent = 0.0;
                }
                if let Some(antigravity) = data.antigravity.as_ref() {
                    s.antigravity_session_percent = antigravity.session.percentage;
                    s.antigravity_weekly_percent = antigravity.weekly.percentage;
                } else if s.show_antigravity {
                    s.antigravity_session_percent = 0.0;
                    s.antigravity_weekly_percent = 0.0;
                }
                if let Some(kimi) = data.kimi.as_ref() {
                    s.kimi_session_percent = kimi.session.percentage;
                    s.kimi_weekly_percent = kimi.weekly.percentage;
                } else if s.show_kimi {
                    s.kimi_session_percent = 0.0;
                    s.kimi_weekly_percent = 0.0;
                }
                if let Some(grok) = data.grok.as_ref() {
                    s.grok_percent = grok.weekly.percentage;
                } else if s.show_grok {
                    s.grok_percent = 0.0;
                }
                // Stop fast-poll if reset data is now fresh
                if !poller::app_is_past_reset(&data) {
                    s.reset_poll_attempts = 0;
                    unsafe {
                        let _ = KillTimer(hwnd, TIMER_RESET_POLL);
                    }
                }

                diagnose::log(format!(
                    "poll ok: claude={}%, codex={}%, kimi={}%, grok={}%",
                    data.claude_code.as_ref().map(|d| d.session.percentage).unwrap_or(-1.0),
                    data.codex.as_ref().map(|d| d.session.percentage).unwrap_or(-1.0),
                    data.kimi.as_ref().map(|d| d.session.percentage).unwrap_or(-1.0),
                    data.grok.as_ref().map(|d| d.weekly.percentage).unwrap_or(-1.0),
                ));
                crate::usage_export::write(profile(), &data);
                s.data = Some(data);
                s.last_poll_ok = true;
                refresh_usage_texts(s);

                // Recovered from errors — restore normal poll interval
                if s.retry_count > 0 {
                    s.retry_count = 0;
                    let interval = s.poll_interval_ms;
                    unsafe {
                        SetTimer(hwnd, TIMER_POLL, interval, None);
                    }
                }
                s.force_notify_auth_error = false;
                s.auth_error_paused_polling = false;
                s.auth_watch_mode = poller::CredentialWatchMode::ActiveSource;
                s.auth_watch_snapshot.clear();
            }

            unsafe {
                let _ = PostMessageW(hwnd, WM_APP_USAGE_UPDATED, WPARAM(0), LPARAM(0));
            }
        }
        Err(e) => {
            let auth_watch = match e {
                poller::PollError::AuthRequired | poller::PollError::TokenExpired
                    if show_antigravity && !show_claude_code && !show_codex =>
                {
                    Some((
                        poller::CredentialWatchMode::Antigravity,
                        poller::credential_watch_snapshot(poller::CredentialWatchMode::Antigravity),
                    ))
                }
                poller::PollError::AuthRequired | poller::PollError::TokenExpired => Some((
                    poller::CredentialWatchMode::ActiveSource,
                    poller::credential_watch_snapshot(poller::CredentialWatchMode::ActiveSource),
                )),
                poller::PollError::NoCredentials => Some((
                    poller::CredentialWatchMode::AllSources,
                    poller::credential_watch_snapshot(poller::CredentialWatchMode::AllSources),
                )),
                poller::PollError::RequestFailed => None,
            };
            // Distinguish auth-required errors from transient errors.
            let notify_auth_error = {
                let mut state = lock_state();
                let mut should_notify = false;
                if let Some(s) = state.as_mut() {
                    s.last_poll_ok = false;
                    match auth_watch {
                        Some((watch_mode, watch_snapshot)) => {
                            // Only show the balloon on the first failure so it doesn't spam.
                            if s.retry_count == 0 || s.force_notify_auth_error {
                                should_notify = true;
                            }
                            s.force_notify_auth_error = false;
                            s.auth_error_paused_polling = true;
                            s.auth_watch_mode = watch_mode;
                            s.auth_watch_snapshot = watch_snapshot;
                            s.session_text = "!".to_string();
                            s.weekly_text = "!".to_string();
                            s.codex_session_text = "!".to_string();
                            s.codex_weekly_text = "!".to_string();
                            s.antigravity_session_text = "!".to_string();
                            s.antigravity_weekly_text = "!".to_string();
                            s.kimi_session_text = "!".to_string();
                            s.kimi_weekly_text = "!".to_string();
                            s.grok_text = "!".to_string();
                            s.retry_count = s.retry_count.saturating_add(1);
                            unsafe {
                                let _ = KillTimer(hwnd, TIMER_POLL);
                                let _ = KillTimer(hwnd, TIMER_RESET_POLL);
                                let _ = KillTimer(hwnd, TIMER_COUNTDOWN);
                                SetTimer(hwnd, TIMER_POLL, s.poll_interval_ms, None);
                            }
                        }
                        _ => {
                            // Transient network / credential-missing errors: exponential backoff.
                            s.force_notify_auth_error = false;
                            s.auth_error_paused_polling = false;
                            s.auth_watch_mode = poller::CredentialWatchMode::ActiveSource;
                            s.auth_watch_snapshot.clear();
                            s.session_text = "...".to_string();
                            s.weekly_text = "...".to_string();
                            s.codex_session_text = "...".to_string();
                            s.codex_weekly_text = "...".to_string();
                            s.antigravity_session_text = "...".to_string();
                            s.antigravity_weekly_text = "...".to_string();
                            s.kimi_session_text = "...".to_string();
                            s.kimi_weekly_text = "...".to_string();
                            s.grok_text = "...".to_string();
                            s.retry_count = s.retry_count.saturating_add(1);
                            let backoff = RETRY_BASE_MS.saturating_mul(
                                1u32.checked_shl(s.retry_count - 1).unwrap_or(u32::MAX),
                            );
                            let retry_ms = backoff.min(s.poll_interval_ms);
                            unsafe {
                                let _ = KillTimer(hwnd, TIMER_RESET_POLL);
                                SetTimer(hwnd, TIMER_POLL, retry_ms, None);
                            }
                        }
                    }
                }
                should_notify
            };

            if notify_auth_error {
                let balloon = {
                    let state = lock_state();
                    state.as_ref().map(|s| {
                        if s.show_claude_code {
                            (
                                s.language.strings(),
                                tray_icon::TrayIconKind::Claude,
                                s.language.strings().token_expired_title,
                                s.language.strings().token_expired_body,
                            )
                        } else if s.show_codex {
                            (
                                s.language.strings(),
                                tray_icon::TrayIconKind::Codex,
                                s.language.strings().codex_token_expired_title,
                                s.language.strings().codex_token_expired_body,
                            )
                        } else if s.show_antigravity {
                            (
                                s.language.strings(),
                                tray_icon::TrayIconKind::Antigravity,
                                s.language.strings().antigravity_token_expired_title,
                                s.language.strings().antigravity_token_expired_body,
                            )
                        } else {
                            (
                                s.language.strings(),
                                tray_icon::TrayIconKind::Kimi,
                                s.language.strings().kimi_token_expired_title,
                                s.language.strings().kimi_token_expired_body,
                            )
                        }
                    })
                };
                if let Some((_strings, kind, title, body)) = balloon {
                    tray_icon::notify_balloon(hwnd, kind, title, body);
                }
            }

            unsafe {
                let _ = PostMessageW(hwnd, WM_APP_USAGE_UPDATED, WPARAM(0), LPARAM(0));
            }
        }
    }
}

fn schedule_countdown_timer() {
    let state = lock_state();
    let s = match state.as_ref() {
        Some(s) => s,
        None => return,
    };

    let hwnd = s.hwnd.to_hwnd();
    if !s.last_poll_ok {
        unsafe {
            let _ = KillTimer(hwnd, TIMER_COUNTDOWN);
            let _ = KillTimer(hwnd, TIMER_RESET_POLL);
        }
        return;
    }

    let data = match &s.data {
        Some(d) => d,
        None => return,
    };

    // If a reset time has passed, poll every 5s to pick up fresh data —
    // but only for a bounded number of attempts.
    if poller::app_is_past_reset(data) && s.reset_poll_attempts < MAX_RESET_POLL_ATTEMPTS {
        unsafe {
            SetTimer(hwnd, TIMER_RESET_POLL, RESET_POLL_MS, None);
        }
    }

    let delays = [
        data.claude_code
            .as_ref()
            .and_then(|usage| poller::time_until_display_change(usage.session.resets_at)),
        data.claude_code
            .as_ref()
            .and_then(|usage| poller::time_until_display_change(usage.weekly.resets_at)),
        data.codex
            .as_ref()
            .and_then(|usage| poller::time_until_display_change(usage.session.resets_at)),
        data.codex
            .as_ref()
            .and_then(|usage| poller::time_until_display_change(usage.weekly.resets_at)),
        data.antigravity
            .as_ref()
            .and_then(|usage| poller::time_until_display_change(usage.session.resets_at)),
        data.antigravity
            .as_ref()
            .and_then(|usage| poller::time_until_display_change(usage.weekly.resets_at)),
        data.grok
            .as_ref()
            .and_then(|usage| poller::time_until_display_change(usage.weekly.resets_at)),
    ];
    let min_delay = delays.into_iter().flatten().min();

    let ms = min_delay
        .unwrap_or(Duration::from_secs(60))
        .as_millis()
        .max(1000) as u32;

    unsafe {
        SetTimer(hwnd, TIMER_COUNTDOWN, ms, None);
    }
}

fn check_theme_change() {
    let new_dark = theme::is_dark_mode();
    let changed = {
        let mut state = lock_state();
        if let Some(s) = state.as_mut() {
            if s.is_dark != new_dark {
                s.is_dark = new_dark;
                true
            } else {
                false
            }
        } else {
            false
        }
    };
    if changed {
        render_layered();
    }
}

fn check_language_change() {
    if update_language_change() {
        render_layered();
    }
}

fn update_display() {
    let mut state = lock_state();
    let s = match state.as_mut() {
        Some(s) => s,
        None => return,
    };

    // Don't overwrite error text with stale cached data
    if !s.last_poll_ok {
        return;
    }

    refresh_usage_texts(s);
}

fn suppress_tray_reposition_for(duration: Duration) {
    let mut until = SUPPRESS_TRAY_REPOSITION_UNTIL
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *until = Some(Instant::now() + duration);
}

fn tray_reposition_is_suppressed() -> bool {
    let now = Instant::now();
    let mut until = SUPPRESS_TRAY_REPOSITION_UNTIL
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    match *until {
        Some(deadline) if now < deadline => true,
        Some(_) => {
            *until = None;
            false
        }
        None => false,
    }
}

fn position_at_taskbar() {
    refresh_dpi();
    // Drop the app-state lock before any Win32 call that may synchronously
    // re-enter our window procedure.
    let (hwnd, embedded, tray_offset, taskbar_hwnd) = {
        let state = lock_state();
        let s = match state.as_ref() {
            Some(s) => s,
            None => return,
        };

        // Don't fight the user's drag
        if s.dragging {
            return;
        }

        let taskbar_hwnd = match s.taskbar_hwnd {
            Some(h) => h,
            None => {
                diagnose::log("position_at_taskbar skipped: no taskbar handle");
                return;
            }
        };

        (s.hwnd.to_hwnd(), s.embedded, s.tray_offset, taskbar_hwnd)
    };

    let taskbar_rect = match native_interop::get_taskbar_rect(taskbar_hwnd) {
        Some(r) => r,
        None => {
            diagnose::log("position_at_taskbar skipped: unable to query taskbar rect");
            return;
        }
    };

    let taskbar_height = taskbar_rect.bottom - taskbar_rect.top;
    let mut tray_left = taskbar_rect.right;
    let anchor_top = taskbar_rect.top;
    let anchor_height = taskbar_height;

    if let Some(tray_hwnd) = native_interop::find_child_window(taskbar_hwnd, "TrayNotifyWnd") {
        if let Some(tray_rect) = native_interop::get_window_rect_safe(tray_hwnd) {
            tray_left = tray_rect.left;
        }
    }

    let widget_width = total_widget_width();
    let max_offset = (tray_left - taskbar_rect.left - widget_width).max(0);
    let tray_offset = tray_offset.clamp(0, max_offset);
    // Persist the clamped offset only on the taskbar the user actually chose:
    // a fallback taskbar (different width / DPI) would otherwise overwrite the
    // saved position every time a monitor blinks.
    let offset_changed = {
        let mut state = lock_state();
        if let Some(s) = state.as_mut() {
            if s.taskbar_index == s.wanted_taskbar_index && s.tray_offset != tray_offset {
                s.tray_offset = tray_offset;
                true
            } else {
                false
            }
        } else {
            false
        }
    };
    if offset_changed {
        save_state_settings();
    }

    let widget_height = sc(WIDGET_HEIGHT);
    let y = compute_anchor_y(anchor_top, anchor_height, widget_height);
    if embedded {
        // Child window: coordinates relative to parent (taskbar)
        let x = tray_left - taskbar_rect.left - widget_width - tray_offset;
        native_interop::move_window(hwnd, x, y - taskbar_rect.top, widget_width, widget_height);
        diagnose::log(format!(
            "positioned embedded widget at x={x} y={} w={widget_width} h={widget_height}",
            y - taskbar_rect.top
        ));
    } else {
        // Topmost popup: screen coordinates
        let x = tray_left - widget_width - tray_offset;
        native_interop::move_window(hwnd, x, y, widget_width, widget_height);
        diagnose::log(format!(
            "positioned fallback widget at x={x} y={y} w={widget_width} h={widget_height}"
        ));
    }
}

fn compute_anchor_y(anchor_top: i32, anchor_height: i32, widget_height: i32) -> i32 {
    let anchor_bottom = anchor_top + anchor_height;
    (anchor_bottom - widget_height).max(anchor_top)
}

/// WinEvent callback for tray icon location changes
unsafe extern "system" fn on_tray_location_changed(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    static LAST_REPOSITION: Mutex<Option<std::time::Instant>> = Mutex::new(None);

    let is_tray = {
        let state = lock_state();
        state
            .as_ref()
            .and_then(|s| s.tray_notify_hwnd)
            .map(|h| h == hwnd)
            .unwrap_or(false)
    };

    if is_tray {
        if tray_reposition_is_suppressed() {
            return;
        }

        let should_reposition = {
            let mut last = LAST_REPOSITION.lock().unwrap_or_else(|e| e.into_inner());
            let now = std::time::Instant::now();
            if last
                .map(|t| now.duration_since(t).as_millis() > 500)
                .unwrap_or(true)
            {
                *last = Some(now);
                true
            } else {
                false
            }
        };
        if should_reposition {
            position_at_taskbar();
            render_layered();
        }
    }
}

/// Main window procedure
unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            // For non-embedded fallback, paint normally
            let embedded = {
                let state = lock_state();
                state.as_ref().map(|s| s.embedded).unwrap_or(false)
            };
            if embedded {
                // Layered windows don't use WM_PAINT; just validate the region
                let mut ps = PAINTSTRUCT::default();
                let _ = BeginPaint(hwnd, &mut ps);
                let _ = EndPaint(hwnd, &ps);
            } else {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                paint(hdc, hwnd);
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_DISPLAYCHANGE | WM_DPICHANGED_MSG | WM_SETTINGCHANGE => {
            if msg == WM_DPICHANGED_MSG {
                let new_dpi = (wparam.0 & 0xFFFF) as u32;
                CURRENT_DPI.store(new_dpi, Ordering::Relaxed);
            }
            if msg == WM_SETTINGCHANGE {
                check_theme_change();
                check_language_change();
            }
            refresh_dpi();
            position_at_taskbar();
            render_layered();
            LRESULT(0)
        }
        WM_TIMER => {
            let timer_id = wparam.0;
            match timer_id {
                TIMER_POLL => {
                    let auth_watch = {
                        let state = lock_state();
                        state.as_ref().map(|s| {
                            (
                                s.auth_error_paused_polling,
                                s.auth_watch_mode,
                                s.auth_watch_snapshot.clone(),
                            )
                        })
                    };
                    match auth_watch {
                        Some((true, watch_mode, previous_snapshot)) => {
                            let current_snapshot = poller::credential_watch_snapshot(watch_mode);
                            if current_snapshot != previous_snapshot {
                                let mut state = lock_state();
                                if let Some(s) = state.as_mut() {
                                    if s.auth_error_paused_polling
                                        && s.auth_watch_mode == watch_mode
                                    {
                                        s.auth_watch_snapshot = current_snapshot;
                                    }
                                }
                                drop(state);
                                let sh = SendHwnd::from_hwnd(hwnd);
                                std::thread::spawn(move || {
                                    do_poll(sh);
                                });
                            }
                        }
                        Some((false, _, _)) => {
                            let sh = SendHwnd::from_hwnd(hwnd);
                            std::thread::spawn(move || {
                                do_poll(sh);
                            });
                        }
                        None => {}
                    }
                }
                TIMER_COUNTDOWN => {
                    update_display();
                    render_layered();
                    schedule_countdown_timer();
                }
                TIMER_RESET_POLL => {
                    let should_poll = {
                        let mut state = lock_state();
                        match state.as_mut() {
                            Some(s) if s.auth_error_paused_polling => false,
                            Some(s) if s.reset_poll_attempts >= MAX_RESET_POLL_ATTEMPTS => {
                                diagnose::log(
                                    "reset poll: giving up fast polling, data still past reset",
                                );
                                unsafe {
                                    let _ = KillTimer(hwnd, TIMER_RESET_POLL);
                                }
                                false
                            }
                            Some(s) => {
                                s.reset_poll_attempts += 1;
                                true
                            }
                            None => false,
                        }
                    };
                    if should_poll {
                        let sh = SendHwnd::from_hwnd(hwnd);
                        std::thread::spawn(move || {
                            do_poll(sh);
                        });
                    }
                }
                TIMER_SYSTEM => {
                    sysinfo::sample();
                    render_layered();
                }
                TIMER_UPDATE_CHECK => {
                    begin_update_check(hwnd, false);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_APP_USAGE_UPDATED => {
            check_theme_change();
            check_language_change();
            render_layered();
            schedule_countdown_timer();
            suppress_tray_reposition_for(Duration::from_millis(
                TRAY_ICON_UPDATE_REPOSITION_SUPPRESS_MS,
            ));
            sync_tray_icons(hwnd);
            LRESULT(0)
        }
        WM_APP_REATTACH => {
            let wanted = {
                let state = lock_state();
                state.as_ref().map(|s| s.wanted_taskbar_index).unwrap_or(0)
            };
            diagnose::log(format!("re-attaching to preferred taskbar index={wanted}"));
            if attach_to_taskbar(hwnd, wanted) {
                position_at_taskbar();
                render_layered();
                sync_tray_icons(hwnd);
            }
            LRESULT(0)
        }
        WM_APP_UPDATE_CHECK_COMPLETE => {
            schedule_auto_update_check(hwnd);
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let is_dragging = {
                let state = lock_state();
                state.as_ref().map(|s| s.dragging).unwrap_or(false)
            };
            if is_dragging {
                let cursor = LoadCursorW(HINSTANCE::default(), IDC_SIZEWE).unwrap_or_default();
                SetCursor(cursor);
                return LRESULT(1);
            }
            if cursor_is_on_drag_handle(hwnd) {
                let cursor = LoadCursorW(HINSTANCE::default(), IDC_SIZEWE).unwrap_or_default();
                SetCursor(cursor);
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_LBUTTONDOWN => {
            let client_x = (lparam.0 & 0xFFFF) as i16 as i32;
            let client_y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            if !is_drag_handle_point(client_x, client_y) {
                return LRESULT(0);
            }
            hide_ring_tip();

            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let mut state = lock_state();
            if let Some(s) = state.as_mut() {
                s.dragging = true;
                s.drag_start_mouse_x = pt.x;
                s.drag_start_client_x = client_x;
                s.drag_start_offset = s.tray_offset;
            }
            SetCapture(hwnd);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let is_dragging = {
                let state = lock_state();
                state.as_ref().map(|s| s.dragging).unwrap_or(false)
            };
            if is_dragging {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                let move_target = {
                    let mut state = lock_state();
                    let s = match state.as_mut() {
                        Some(s) => s,
                        None => return LRESULT(0),
                    };

                    // Moving mouse left = positive delta = larger offset (further left)
                    let delta = s.drag_start_mouse_x - pt.x;
                    let mut new_offset = s.drag_start_offset + delta;

                    // Clamp: offset >= 0 (can't go right of default)
                    if new_offset < 0 {
                        new_offset = 0;
                    }

                    let taskbar_hwnd = s.taskbar_hwnd;
                    let embedded = s.embedded;
                    let hwnd_val = s.hwnd.to_hwnd();

                    // Clamp: don't go past left edge of taskbar
                    if let Some(taskbar_hwnd) = taskbar_hwnd {
                        if let Some(taskbar_rect) = native_interop::get_taskbar_rect(taskbar_hwnd) {
                            let mut tray_left = taskbar_rect.right;
                            if let Some(tray_hwnd) =
                                native_interop::find_child_window(taskbar_hwnd, "TrayNotifyWnd")
                            {
                                if let Some(tray_rect) =
                                    native_interop::get_window_rect_safe(tray_hwnd)
                                {
                                    tray_left = tray_rect.left;
                                }
                            }
                            let widget_width = total_widget_width_for_state(s);
                            let max_offset = (tray_left - taskbar_rect.left - widget_width).max(0);
                            if new_offset > max_offset {
                                new_offset = max_offset;
                            }

                            s.tray_offset = new_offset;

                            let taskbar_height = taskbar_rect.bottom - taskbar_rect.top;
                            let anchor_top = taskbar_rect.top;
                            let anchor_height = taskbar_height;
                            let widget_height = sc(WIDGET_HEIGHT);
                            let y = compute_anchor_y(anchor_top, anchor_height, widget_height);
                            let x = if embedded {
                                tray_left - taskbar_rect.left - widget_width - new_offset
                            } else {
                                tray_left - widget_width - new_offset
                            };
                            Some((
                                hwnd_val,
                                embedded,
                                x,
                                y,
                                taskbar_rect.top,
                                widget_width,
                                widget_height,
                            ))
                        } else {
                            s.tray_offset = new_offset;
                            None
                        }
                    } else {
                        s.tray_offset = new_offset;
                        None
                    }
                };

                if let Some((hwnd_val, embedded, x, y, taskbar_top, widget_width, widget_height)) =
                    move_target
                {
                    if embedded {
                        native_interop::move_window(
                            hwnd_val,
                            x,
                            y - taskbar_top,
                            widget_width,
                            widget_height,
                        );
                    } else {
                        native_interop::move_window(hwnd_val, x, y, widget_width, widget_height);
                    }
                }
            } else if ring_layout_enabled() {
                let client_x = (lparam.0 & 0xFFFF) as i16 as i32;
                let client_y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                handle_ring_hover(hwnd, client_x, client_y);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE_MSG => {
            {
                let mut tip = TIP.lock().unwrap_or_else(|p| p.into_inner());
                tip.tracking = false;
            }
            hide_ring_tip();
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let drag_result = {
                let mut state = lock_state();
                if let Some(s) = state.as_mut() {
                    if s.dragging {
                        s.dragging = false;
                        Some((s.taskbar_index, s.drag_start_client_x))
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some((current_taskbar_index, drag_start_client_x)) = drag_result {
                let _ = ReleaseCapture();
                if let Some((target_index, target_taskbar)) = taskbar_at_point(pt) {
                    if target_index != current_taskbar_index {
                        let new_offset = offset_for_drop_point(
                            target_taskbar.hwnd,
                            target_taskbar.rect,
                            pt,
                            drag_start_client_x,
                        );
                        {
                            let mut state = lock_state();
                            if let Some(s) = state.as_mut() {
                                s.tray_offset = new_offset;
                                s.wanted_taskbar_index = target_index;
                            }
                        }
                        if attach_to_taskbar(hwnd, target_index) {
                            position_at_taskbar();
                            render_layered();
                        }
                    }
                }
                save_state_settings();
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            hide_ring_tip();
            show_context_menu(hwnd);
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = wparam.0 as u16;
            match id {
                1 => {
                    {
                        let mut state = lock_state();
                        if let Some(s) = state.as_mut() {
                            s.session_text = "...".to_string();
                            s.weekly_text = "...".to_string();
                            s.codex_session_text = "...".to_string();
                            s.codex_weekly_text = "...".to_string();
                            s.force_notify_auth_error = true;
                        }
                    }
                    render_layered();
                    let sh = SendHwnd::from_hwnd(hwnd);
                    std::thread::spawn(move || {
                        do_poll(sh);
                    });
                }
                IDM_VERSION_ACTION => {
                    let (install_channel, release) = {
                        let state = lock_state();
                        match state.as_ref() {
                            Some(s) => (
                                s.install_channel,
                                match &s.update_status {
                                    UpdateStatus::Available(release) => Some(release.clone()),
                                    _ => None,
                                },
                            ),
                            None => (InstallChannel::Portable, None),
                        }
                    };

                    match install_channel {
                        InstallChannel::Winget => {
                            if release.is_some() {
                                begin_winget_update(hwnd);
                            } else {
                                begin_update_check(hwnd, true);
                            }
                        }
                        InstallChannel::Portable => {
                            if let Some(release) = release {
                                begin_update_apply(hwnd, release);
                            } else {
                                begin_update_check(hwnd, true);
                            }
                        }
                    }
                }
                2 => {
                    let hook = {
                        let state = lock_state();
                        state.as_ref().and_then(|s| s.win_event_hook)
                    };
                    if let Some(h) = hook {
                        native_interop::unhook_win_event(h);
                    }
                    PostQuitMessage(0);
                }
                IDM_RESET_POSITION => {
                    {
                        let mut state = lock_state();
                        if let Some(s) = state.as_mut() {
                            s.tray_offset = 0;
                        }
                    }
                    save_state_settings();
                    position_at_taskbar();
                }
                IDM_START_WITH_WINDOWS => {
                    set_startup_enabled(!is_startup_enabled());
                }
                IDM_FREQ_1MIN | IDM_FREQ_5MIN | IDM_FREQ_15MIN | IDM_FREQ_1HOUR => {
                    let new_interval = match id {
                        IDM_FREQ_1MIN => POLL_1_MIN,
                        IDM_FREQ_5MIN => POLL_5_MIN,
                        IDM_FREQ_15MIN => POLL_15_MIN,
                        IDM_FREQ_1HOUR => POLL_1_HOUR,
                        _ => POLL_15_MIN,
                    };
                    {
                        let mut state = lock_state();
                        if let Some(s) = state.as_mut() {
                            s.poll_interval_ms = new_interval;
                        }
                    }
                    save_state_settings();
                    // Reset the poll timer with the new interval
                    SetTimer(hwnd, TIMER_POLL, new_interval, None);
                }
                IDM_MODEL_CLAUDE_CODE
                | IDM_MODEL_CODEX
                | IDM_MODEL_ANTIGRAVITY
                | IDM_MODEL_KIMI
                | IDM_MODEL_GROK => {
                    {
                        let mut state = lock_state();
                        if let Some(s) = state.as_mut() {
                            match id {
                                IDM_MODEL_CLAUDE_CODE => {
                                    if s.show_codex || s.show_antigravity || s.show_kimi
                                        || s.show_grok
                                        || !s.show_claude_code
                                    {
                                        s.show_claude_code = !s.show_claude_code;
                                    }
                                }
                                IDM_MODEL_CODEX => {
                                    if s.show_claude_code || s.show_antigravity || s.show_kimi
                                        || s.show_grok
                                        || !s.show_codex
                                    {
                                        s.show_codex = !s.show_codex;
                                    }
                                }
                                IDM_MODEL_ANTIGRAVITY => {
                                    if s.show_claude_code || s.show_codex || s.show_kimi
                                        || s.show_grok
                                        || !s.show_antigravity
                                    {
                                        s.show_antigravity = !s.show_antigravity;
                                    }
                                }
                                IDM_MODEL_KIMI => {
                                    if s.show_claude_code || s.show_codex || s.show_antigravity
                                        || s.show_grok
                                        || !s.show_kimi
                                    {
                                        s.show_kimi = !s.show_kimi;
                                    }
                                }
                                IDM_MODEL_GROK => {
                                    if s.show_claude_code
                                        || s.show_codex
                                        || s.show_antigravity
                                        || s.show_kimi
                                        || !s.show_grok
                                    {
                                        s.show_grok = !s.show_grok;
                                    }
                                }
                                _ => {}
                            }
                            s.session_text = "...".to_string();
                            s.weekly_text = "...".to_string();
                            s.codex_session_text = "...".to_string();
                            s.codex_weekly_text = "...".to_string();
                            s.antigravity_session_text = "...".to_string();
                            s.antigravity_weekly_text = "...".to_string();
                            s.kimi_session_text = "...".to_string();
                            s.kimi_weekly_text = "...".to_string();
                            s.grok_text = "...".to_string();
                        }
                    }
                    save_state_settings();
                    position_at_taskbar();
                    render_layered();
                    sync_tray_icons(hwnd);
                    let sh = SendHwnd::from_hwnd(hwnd);
                    std::thread::spawn(move || {
                        do_poll(sh);
                    });
                }
                IDM_SHOW_SYSTEM => {
                    let enabled = {
                        let mut state = lock_state();
                        match state.as_mut() {
                            Some(s) => {
                                let has_providers = s.show_claude_code
                                    || s.show_codex
                                    || s.show_antigravity
                                    || s.show_kimi
                                    || s.show_grok;
                                // Never leave the widget completely empty.
                                if has_providers || !s.show_system {
                                    s.show_system = !s.show_system;
                                }
                                s.show_system
                            }
                            None => false,
                        }
                    };
                    if enabled {
                        sysinfo::start_public_ip_refresher();
                        sysinfo::sample();
                        SetTimer(hwnd, TIMER_SYSTEM, SYSTEM_POLL_MS, None);
                    } else {
                        let _ = KillTimer(hwnd, TIMER_SYSTEM);
                    }
                    save_state_settings();
                    position_at_taskbar();
                    render_layered();
                }
                IDM_RING_LAYOUT => {
                    RING_LAYOUT.store(!ring_layout_enabled(), Ordering::Relaxed);
                    hide_ring_tip();
                    save_state_settings();
                    position_at_taskbar();
                    render_layered();
                }
                IDM_LANG_SYSTEM
                | IDM_LANG_ENGLISH
                | IDM_LANG_DUTCH
                | IDM_LANG_SPANISH
                | IDM_LANG_FRENCH
                | IDM_LANG_GERMAN
                | IDM_LANG_JAPANESE
                | IDM_LANG_KOREAN
                | IDM_LANG_TRADITIONAL_CHINESE
                | IDM_LANG_RUSSIAN
                | IDM_LANG_PORTUGUESE_BRAZIL => {
                    let language_override = match id {
                        IDM_LANG_SYSTEM => None,
                        IDM_LANG_ENGLISH => Some(LanguageId::English),
                        IDM_LANG_DUTCH => Some(LanguageId::Dutch),
                        IDM_LANG_SPANISH => Some(LanguageId::Spanish),
                        IDM_LANG_FRENCH => Some(LanguageId::French),
                        IDM_LANG_GERMAN => Some(LanguageId::German),
                        IDM_LANG_JAPANESE => Some(LanguageId::Japanese),
                        IDM_LANG_KOREAN => Some(LanguageId::Korean),
                        IDM_LANG_TRADITIONAL_CHINESE => Some(LanguageId::TraditionalChinese),
                        IDM_LANG_RUSSIAN => Some(LanguageId::Russian),
                        IDM_LANG_PORTUGUESE_BRAZIL => Some(LanguageId::PortugueseBrazil),
                        _ => None,
                    };
                    {
                        let mut state = lock_state();
                        if let Some(s) = state.as_mut() {
                            apply_language_to_state(s, language_override);
                        }
                    }
                    save_state_settings();
                    render_layered();
                }
                id if id == tray_icon::IDM_TOGGLE_WIDGET => {
                    toggle_widget_visibility(hwnd);
                }
                _ => {}
            }
            LRESULT(0)
        }
        _ if msg == WM_APP_TRAY => {
            match tray_icon::handle_message(lparam) {
                tray_icon::TrayAction::ToggleWidget => {
                    toggle_widget_visibility(hwnd);
                }
                tray_icon::TrayAction::ShowContextMenu => {
                    show_context_menu(hwnd);
                }
                tray_icon::TrayAction::None => {}
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            let hook = {
                let state = lock_state();
                state.as_ref().and_then(|s| s.win_event_hook)
            };
            if let Some(h) = hook {
                native_interop::unhook_win_event(h);
            }
            tray_icon::remove_all(hwnd);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn show_context_menu(hwnd: HWND) {
    unsafe {
        let (
            current_interval,
            strings,
            language,
            language_override,
            install_channel,
            update_status,
            widget_visible,
            show_claude_code,
            show_codex,
            show_antigravity,
            show_kimi,
            show_grok,
            show_system,
        ) = {
            let state = lock_state();
            match state.as_ref() {
                Some(s) => (
                    s.poll_interval_ms,
                    s.language.strings(),
                    s.language,
                    s.language_override,
                    s.install_channel,
                    s.update_status.clone(),
                    s.widget_visible,
                    s.show_claude_code,
                    s.show_codex,
                    s.show_antigravity,
                    s.show_kimi,
                    s.show_grok,
                    s.show_system,
                ),
                None => (
                    POLL_15_MIN,
                    LanguageId::English.strings(),
                    LanguageId::English,
                    None,
                    InstallChannel::Portable,
                    UpdateStatus::Idle,
                    true,
                    true,
                    false,
                    false,
                    false,
                    false,
                    true,
                ),
            }
        };

        let menu = CreatePopupMenu().unwrap();

        let refresh_str = native_interop::wide_str(strings.refresh);
        let _ = AppendMenuW(
            menu,
            MENU_ITEM_FLAGS(0),
            1,
            PCWSTR::from_raw(refresh_str.as_ptr()),
        );

        // Update Frequency submenu
        let freq_menu = CreatePopupMenu().unwrap();
        let freq_items: [(u16, u32, &str); 4] = [
            (IDM_FREQ_1MIN, POLL_1_MIN, strings.one_minute),
            (IDM_FREQ_5MIN, POLL_5_MIN, strings.five_minutes),
            (IDM_FREQ_15MIN, POLL_15_MIN, strings.fifteen_minutes),
            (IDM_FREQ_1HOUR, POLL_1_HOUR, strings.one_hour),
        ];
        for (id, interval, label) in freq_items {
            let label_str = native_interop::wide_str(label);
            let flags = if interval == current_interval {
                MF_CHECKED
            } else {
                MENU_ITEM_FLAGS(0)
            };
            let _ = AppendMenuW(
                freq_menu,
                flags,
                id as usize,
                PCWSTR::from_raw(label_str.as_ptr()),
            );
        }

        let freq_label = native_interop::wide_str(strings.update_frequency);
        let _ = AppendMenuW(
            menu,
            MF_POPUP,
            freq_menu.0 as usize,
            PCWSTR::from_raw(freq_label.as_ptr()),
        );

        // Models submenu
        let models_menu = CreatePopupMenu().unwrap();
        let claude_model = native_interop::wide_str(strings.claude_code_model);
        let claude_flags = if show_claude_code {
            MF_CHECKED
        } else {
            MENU_ITEM_FLAGS(0)
        };
        let _ = AppendMenuW(
            models_menu,
            claude_flags,
            IDM_MODEL_CLAUDE_CODE as usize,
            PCWSTR::from_raw(claude_model.as_ptr()),
        );

        let codex_model = native_interop::wide_str(strings.codex_model);
        let codex_flags = if show_codex {
            MF_CHECKED
        } else {
            MENU_ITEM_FLAGS(0)
        };
        let _ = AppendMenuW(
            models_menu,
            codex_flags,
            IDM_MODEL_CODEX as usize,
            PCWSTR::from_raw(codex_model.as_ptr()),
        );

        let antigravity_model = native_interop::wide_str(strings.antigravity_model);
        let antigravity_flags = if show_antigravity {
            MF_CHECKED
        } else {
            MENU_ITEM_FLAGS(0)
        };
        let _ = AppendMenuW(
            models_menu,
            antigravity_flags,
            IDM_MODEL_ANTIGRAVITY as usize,
            PCWSTR::from_raw(antigravity_model.as_ptr()),
        );

        let kimi_model = native_interop::wide_str(strings.kimi_model);
        let kimi_flags = if show_kimi {
            MF_CHECKED
        } else {
            MENU_ITEM_FLAGS(0)
        };
        let _ = AppendMenuW(
            models_menu,
            kimi_flags,
            IDM_MODEL_KIMI as usize,
            PCWSTR::from_raw(kimi_model.as_ptr()),
        );

        // Brand name, identical in every language.
        let grok_model = native_interop::wide_str("Grok");
        let grok_flags = if show_grok {
            MF_CHECKED
        } else {
            MENU_ITEM_FLAGS(0)
        };
        let _ = AppendMenuW(
            models_menu,
            grok_flags,
            IDM_MODEL_GROK as usize,
            PCWSTR::from_raw(grok_model.as_ptr()),
        );

        let models_label = native_interop::wide_str(strings.models);
        let _ = AppendMenuW(
            menu,
            MF_POPUP,
            models_menu.0 as usize,
            PCWSTR::from_raw(models_label.as_ptr()),
        );

        // Settings submenu
        let settings_menu = CreatePopupMenu().unwrap();

        let startup_str = native_interop::wide_str(strings.start_with_windows);
        let startup_flags = if is_startup_enabled() {
            MF_CHECKED
        } else {
            MENU_ITEM_FLAGS(0)
        };
        let _ = AppendMenuW(
            settings_menu,
            startup_flags,
            IDM_START_WITH_WINDOWS as usize,
            PCWSTR::from_raw(startup_str.as_ptr()),
        );

        let reset_pos_str = native_interop::wide_str(strings.reset_position);
        let _ = AppendMenuW(
            settings_menu,
            MENU_ITEM_FLAGS(0),
            IDM_RESET_POSITION as usize,
            PCWSTR::from_raw(reset_pos_str.as_ptr()),
        );

        let system_stats_str = native_interop::wide_str(strings.system_stats);
        let system_stats_flags = if show_system {
            MF_CHECKED
        } else {
            MENU_ITEM_FLAGS(0)
        };
        let _ = AppendMenuW(
            settings_menu,
            system_stats_flags,
            IDM_SHOW_SYSTEM as usize,
            PCWSTR::from_raw(system_stats_str.as_ptr()),
        );

        let ring_layout_str = native_interop::wide_str("Compact rings");
        let ring_layout_flags = if ring_layout_enabled() {
            MF_CHECKED
        } else {
            MENU_ITEM_FLAGS(0)
        };
        let _ = AppendMenuW(
            settings_menu,
            ring_layout_flags,
            IDM_RING_LAYOUT as usize,
            PCWSTR::from_raw(ring_layout_str.as_ptr()),
        );

        let language_menu = CreatePopupMenu().unwrap();
        let system_label = native_interop::wide_str(strings.system_default);
        let system_flags = if language_override.is_none() {
            MF_CHECKED
        } else {
            MENU_ITEM_FLAGS(0)
        };
        let _ = AppendMenuW(
            language_menu,
            system_flags,
            IDM_LANG_SYSTEM as usize,
            PCWSTR::from_raw(system_label.as_ptr()),
        );

        for language in LanguageId::ALL {
            let id = match language {
                LanguageId::English => IDM_LANG_ENGLISH,
                LanguageId::Dutch => IDM_LANG_DUTCH,
                LanguageId::Spanish => IDM_LANG_SPANISH,
                LanguageId::French => IDM_LANG_FRENCH,
                LanguageId::German => IDM_LANG_GERMAN,
                LanguageId::Japanese => IDM_LANG_JAPANESE,
                LanguageId::Korean => IDM_LANG_KOREAN,
                LanguageId::TraditionalChinese => IDM_LANG_TRADITIONAL_CHINESE,
                LanguageId::Russian => IDM_LANG_RUSSIAN,
                LanguageId::PortugueseBrazil => IDM_LANG_PORTUGUESE_BRAZIL,
            };
            let label_str = native_interop::wide_str(language.native_name());
            let flags = if language_override == Some(language) {
                MF_CHECKED
            } else {
                MENU_ITEM_FLAGS(0)
            };
            let _ = AppendMenuW(
                language_menu,
                flags,
                id as usize,
                PCWSTR::from_raw(label_str.as_ptr()),
            );
        }

        let language_label = native_interop::wide_str(strings.language);
        let _ = AppendMenuW(
            settings_menu,
            MF_POPUP,
            language_menu.0 as usize,
            PCWSTR::from_raw(language_label.as_ptr()),
        );

        let _ = AppendMenuW(settings_menu, MF_SEPARATOR, 0, PCWSTR::null());

        let version_label =
            version_action_label(strings, language, install_channel, &update_status);
        let version_str = native_interop::wide_str(&version_label);
        let version_flags = if matches!(
            update_status,
            UpdateStatus::Checking | UpdateStatus::Applying
        ) {
            MF_GRAYED
        } else {
            MENU_ITEM_FLAGS(0)
        };
        let _ = AppendMenuW(
            settings_menu,
            version_flags,
            IDM_VERSION_ACTION as usize,
            PCWSTR::from_raw(version_str.as_ptr()),
        );

        let settings_label = native_interop::wide_str(strings.settings);
        let _ = AppendMenuW(
            menu,
            MF_POPUP,
            settings_menu.0 as usize,
            PCWSTR::from_raw(settings_label.as_ptr()),
        );

        let widget_label = native_interop::wide_str(strings.show_widget);
        let widget_flags = if widget_visible {
            MF_CHECKED
        } else {
            MENU_ITEM_FLAGS(0)
        };
        let _ = AppendMenuW(
            menu,
            widget_flags,
            tray_icon::IDM_TOGGLE_WIDGET as usize,
            PCWSTR::from_raw(widget_label.as_ptr()),
        );

        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

        let exit_str = native_interop::wide_str(strings.exit);
        let _ = AppendMenuW(
            menu,
            MENU_ITEM_FLAGS(0),
            2,
            PCWSTR::from_raw(exit_str.as_ptr()),
        );

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, None);
        let _ = DestroyMenu(menu);
    }
}

/// Paint for non-embedded fallback (normal WM_PAINT path)
fn paint(hdc: HDC, hwnd: HWND) {
    let (
        is_dark,
        strings,
        session_pct,
        session_text,
        weekly_pct,
        weekly_text,
        fable_weekly_pct,
        fable_weekly_text,
        codex_session_pct,
        codex_session_text,
        codex_weekly_pct,
        codex_weekly_text,
        antigravity_session_pct,
        antigravity_session_text,
        antigravity_weekly_pct,
        antigravity_weekly_text,
        kimi_session_pct,
        kimi_session_text,
        kimi_weekly_pct,
        kimi_weekly_text,
        grok_pct,
        grok_text,
        show_claude_code,
        show_fable,
        show_codex,
        show_antigravity,
        show_kimi,
        show_grok,
        show_system,
    ) = {
        let state = lock_state();
        match state.as_ref() {
            Some(s) => (
                s.is_dark,
                s.language.strings(),
                s.session_percent,
                s.session_text.clone(),
                s.weekly_percent,
                s.weekly_text.clone(),
                s.fable_weekly_percent,
                s.fable_weekly_text.clone(),
                s.codex_session_percent,
                s.codex_session_text.clone(),
                s.codex_weekly_percent,
                s.codex_weekly_text.clone(),
                s.antigravity_session_percent,
                s.antigravity_session_text.clone(),
                s.antigravity_weekly_percent,
                s.antigravity_weekly_text.clone(),
                s.kimi_session_percent,
                s.kimi_session_text.clone(),
                s.kimi_weekly_percent,
                s.kimi_weekly_text.clone(),
                s.grok_percent,
                s.grok_text.clone(),
                s.show_claude_code,
                s.show_fable,
                s.show_codex,
                s.show_antigravity,
                s.show_kimi,
                s.show_grok,
                s.show_system,
            ),
            None => return,
        }
    };
    let system = if show_system {
        sysinfo::latest()
    } else {
        None
    };

    let accent = claude_accent_color();
    let codex_accent = codex_accent_color(is_dark);
    let antigravity_accent = antigravity_accent_color();
    let kimi_accent = kimi_accent_color(is_dark);
    let track = if is_dark {
        Color::from_hex("#444444")
    } else {
        Color::from_hex("#AAAAAA")
    };
    let text_color = if is_dark {
        Color::from_hex("#888888")
    } else {
        Color::from_hex("#404040")
    };
    let bg_color = if is_dark {
        Color::from_hex("#1C1C1C")
    } else {
        Color::from_hex("#F3F3F3")
    };

    unsafe {
        let mut client_rect = RECT::default();
        let _ = GetClientRect(hwnd, &mut client_rect);
        let width = client_rect.right - client_rect.left;
        let height = client_rect.bottom - client_rect.top;

        if width <= 0 || height <= 0 {
            return;
        }

        let mem_dc = CreateCompatibleDC(hdc);
        let mem_bmp = CreateCompatibleBitmap(hdc, width, height);
        let old_bmp = SelectObject(mem_dc, mem_bmp);

        paint_content(
            mem_dc,
            width,
            height,
            is_dark,
            &bg_color,
            &text_color,
            &accent,
            &track,
            strings,
            session_pct,
            &session_text,
            weekly_pct,
            &weekly_text,
            fable_weekly_pct,
            &fable_weekly_text,
            codex_session_pct,
            &codex_session_text,
            codex_weekly_pct,
            &codex_weekly_text,
            antigravity_session_pct,
            &antigravity_session_text,
            antigravity_weekly_pct,
            &antigravity_weekly_text,
            kimi_session_pct,
            &kimi_session_text,
            kimi_weekly_pct,
            &kimi_weekly_text,
            grok_pct,
            &grok_text,
            show_claude_code,
            show_fable,
            show_codex,
            show_antigravity,
            show_kimi,
            show_grok,
            &codex_accent,
            &antigravity_accent,
            &kimi_accent,
            show_system,
            system.as_ref(),
        );

        let _ = BitBlt(hdc, 0, 0, width, height, mem_dc, 0, 0, SRCCOPY);

        SelectObject(mem_dc, old_bmp);
        let _ = DeleteObject(mem_bmp);
        let _ = DeleteDC(mem_dc);
    }
}

struct ProviderBar<'a> {
    label: &'a str,
    percent: f64,
    text: &'a str,
    accent: Color,
    value_color: Color,
}

struct ProviderSection<'a> {
    mask: &'static [u8],
    tint: Color,
    bars: Vec<ProviderBar<'a>>,
    order: i32,
    gap: i32,
    /// Optional trailing label, e.g. "agi free" on the Antigravity row.
    tag: Option<String>,
}

/// Draw one provider: its logo up front, then each bar prefixed with a text
/// label (5h / Wk / Fable). Returns the x just past the section's last bar.
fn draw_provider_section(
    hdc: HDC,
    x: i32,
    y: i32,
    section: &ProviderSection,
    track: &Color,
    bg: &Color,
    label_color: &Color,
) -> i32 {
    let seg_h = sc(SEGMENT_H);
    let mut cur = x;
    unsafe {
        // An empty mask means a text-labelled provider (Grok) with no logo.
        if !section.mask.is_empty() {
            draw_logo(hdc, cur, y, sc(LOGO_SIZE), section.mask, &section.tint, bg);
            cur += sc(LOGO_SIZE) + sc(LOGO_RIGHT_MARGIN);
        }
        for (i, bar) in section.bars.iter().enumerate() {
            if i > 0 {
                cur += sc(MODEL_RIGHT_MARGIN);
            }
            // Blank placeholder slot: keep the same width so rows align,
            // but don't draw label/track/text for missing quotas.
            if bar.text.is_empty() {
                cur += sc(bar_label_width(bar.label));
                cur += bar_track_width() + sc(BAR_RIGHT_MARGIN) + sc(TEXT_WIDTH);
                continue;
            }
            let _ = SetTextColor(hdc, COLORREF(label_color.to_colorref()));
            let mut label_wide: Vec<u16> = bar.label.encode_utf16().collect();
            let mut label_rect = RECT {
                left: cur,
                top: y,
                right: cur + sc(bar_label_width(bar.label)),
                bottom: y + seg_h,
            };
            let _ = DrawTextW(
                hdc,
                &mut label_wide,
                &mut label_rect,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            cur += sc(bar_label_width(bar.label));
            draw_usage_bar(
                hdc,
                cur,
                y,
                SEGMENTS_PER_BAR,
                bar.percent,
                bar.text,
                &bar.accent,
                track,
                &bar.value_color,
            );
            cur += bar_track_width() + sc(BAR_RIGHT_MARGIN) + sc(TEXT_WIDTH);
        }
        if let Some(tag) = section.tag.as_deref() {
            cur += sc(MODEL_RIGHT_MARGIN);
            let _ = SetTextColor(hdc, COLORREF(label_color.to_colorref()));
            let mut wide: Vec<u16> = tag.encode_utf16().collect();
            let mut rect = RECT {
                left: cur,
                top: y,
                right: cur + sc(AGI_ROW_LABEL_W),
                bottom: y + seg_h,
            };
            let _ = DrawTextW(
                hdc,
                &mut wide,
                &mut rect,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
            cur += sc(AGI_ROW_LABEL_W);
        }
    }
    cur
}

/// Draw a provider logo by downscaling a 64x64 alpha mask with a box filter
/// and blending `tint` over `bg` per pixel. The widget background is a solid
/// fill, so blending against `bg` matches what AlphaBlend would produce.
fn draw_logo(hdc: HDC, x: i32, y: i32, size: i32, mask: &[u8], tint: &Color, bg: &Color) {
    if size <= 0 {
        return;
    }
    let scale = LOGO_MASK_SIZE as f64 / size as f64;
    unsafe {
        for py in 0..size {
            let y0 = (py as f64 * scale) as usize;
            let y1 = (((py + 1) as f64 * scale).ceil() as usize).min(LOGO_MASK_SIZE);
            for px in 0..size {
                let x0 = (px as f64 * scale) as usize;
                let x1 = (((px + 1) as f64 * scale).ceil() as usize).min(LOGO_MASK_SIZE);
                let mut sum: u32 = 0;
                let mut count: u32 = 0;
                for sy in y0..y1 {
                    for sx in x0..x1 {
                        sum += mask[sy * LOGO_MASK_SIZE + sx] as u32;
                        count += 1;
                    }
                }
                if count == 0 {
                    continue;
                }
                let a = sum / count;
                if a == 0 {
                    continue;
                }
                let blend = |t: u8, b: u8| ((t as u32 * a + b as u32 * (255 - a)) / 255) as u8;
                let color = native_interop::colorref(
                    blend(tint.r, bg.r),
                    blend(tint.g, bg.g),
                    blend(tint.b, bg.b),
                );
                let _ = SetPixelV(hdc, x + px, y + py, COLORREF(color));
            }
        }
    }
}

fn draw_usage_bar(
    hdc: HDC,
    bar_x: i32,
    y: i32,
    segment_count: i32,
    percent: f64,
    text: &str,
    accent: &Color,
    track: &Color,
    text_color: &Color,
) {
    let seg_w = sc(SEGMENT_W);
    let seg_h = sc(SEGMENT_H);
    let seg_gap = sc(SEGMENT_GAP);
    let corner_r = sc(CORNER_RADIUS);

    unsafe {
        let percent_clamped = percent.clamp(0.0, 100.0);
        let segment_percent = 100.0 / segment_count as f64;

        for i in 0..segment_count {
            let seg_x = bar_x + i * (seg_w + seg_gap);
            let seg_start = (i as f64) * segment_percent;
            let seg_end = seg_start + segment_percent;

            let seg_rect = RECT {
                left: seg_x,
                top: y,
                right: seg_x + seg_w,
                bottom: y + seg_h,
            };

            if percent_clamped >= seg_end {
                draw_rounded_rect(hdc, &seg_rect, accent, corner_r);
            } else if percent_clamped <= seg_start {
                draw_rounded_rect(hdc, &seg_rect, track, corner_r);
            } else {
                draw_rounded_rect(hdc, &seg_rect, track, corner_r);
                let fraction = (percent_clamped - seg_start) / segment_percent;
                let fill_width = (seg_w as f64 * fraction) as i32;
                if fill_width > 0 {
                    let fill_rect = RECT {
                        left: seg_x,
                        top: y,
                        right: seg_x + fill_width,
                        bottom: y + seg_h,
                    };
                    let rgn = CreateRoundRectRgn(
                        seg_rect.left,
                        seg_rect.top,
                        seg_rect.right + 1,
                        seg_rect.bottom + 1,
                        corner_r * 2,
                        corner_r * 2,
                    );
                    let _ = SelectClipRgn(hdc, rgn);
                    let brush = CreateSolidBrush(COLORREF(accent.to_colorref()));
                    FillRect(hdc, &fill_rect, brush);
                    let _ = DeleteObject(brush);
                    let _ = SelectClipRgn(hdc, HRGN::default());
                    let _ = DeleteObject(rgn);
                }
            }
        }

        let text_x = bar_x + segment_count * (seg_w + seg_gap) - seg_gap + sc(BAR_RIGHT_MARGIN);
        let mut text_wide: Vec<u16> = text.encode_utf16().collect();
        let mut text_rect = RECT {
            left: text_x,
            top: y,
            right: text_x + sc(TEXT_WIDTH),
            bottom: y + seg_h,
        };
        let _ = SetTextColor(hdc, COLORREF(text_color.to_colorref()));
        let _ = DrawTextW(
            hdc,
            &mut text_wide,
            &mut text_rect,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
    }
}

fn draw_rounded_rect(hdc: HDC, rect: &RECT, color: &Color, radius: i32) {
    unsafe {
        let brush = CreateSolidBrush(COLORREF(color.to_colorref()));
        let rgn = CreateRoundRectRgn(
            rect.left,
            rect.top,
            rect.right + 1,
            rect.bottom + 1,
            radius * 2,
            radius * 2,
        );
        let _ = FillRgn(hdc, rgn, brush);
        let _ = DeleteObject(rgn);
        let _ = DeleteObject(brush);
    }
}

// ---------------------------------------------------------------------------
// Ring layout (`"layout": "rings"` in settings): one small progress ring per
// provider with its logo inside, details in a hover tooltip. Keeps several
// instances side by side on a single taskbar.
// ---------------------------------------------------------------------------

/// Set from settings at startup and by the "Compact rings" menu toggle.
static RING_LAYOUT: AtomicBool = AtomicBool::new(false);

fn ring_layout_enabled() -> bool {
    RING_LAYOUT.load(Ordering::Relaxed)
}

/// `show_xai_grok` from settings (no menu toggle).
static SHOW_XAI_GROK: AtomicBool = AtomicBool::new(false);
/// Last Grok (xAI) poll; None until the first poll finishes.
static XAI_GROK_DATA: Mutex<Option<Result<poller::XaiGrokUsage, String>>> = Mutex::new(None);

fn xai_accent_color(is_dark: bool) -> Color {
    if is_dark {
        Color::from_hex("#E8E8E8")
    } else {
        Color::from_hex("#111111")
    }
}

const RING_D: i32 = 28;
const RING_GAP: i32 = 6;
/// Extra space between the provider rings and the system rings.
const RING_GROUP_GAP: i32 = 6;
const RING_THICKNESS: f64 = 3.0;
const RING_LOGO_SIZE: i32 = 14;
/// CPU, RAM and SWAP rings; one ring per fixed disk follows them.
const SYSTEM_FIXED_RINGS: usize = 3;

/// CPU + RAM + SWAP + every fixed disk (up to `sysinfo::MAX_DISKS`); stable
/// before the first sample so the width does not jump.
fn system_ring_count() -> usize {
    SYSTEM_FIXED_RINGS + system_disk_count()
}
const RING_WARN_PERCENT: f64 = 70.0;
const RING_CRIT_PERCENT: f64 = 90.0;
const WM_MOUSELEAVE_MSG: u32 = 0x02A3;

struct RingItem {
    /// Logo drawn inside the ring; empty means `label` is drawn instead.
    mask: &'static [u8],
    label: String,
    tint: Color,
    /// Arc fill %: quota left for provider rings (`remaining`), used % for system rings.
    percent: f64,
    /// Pace marker (% of the window's time still left), drawn as a dark tick.
    tick: Option<f64>,
    /// Arc shows remaining quota (green high, red low) rather than used %.
    remaining: bool,
    /// Poll failed ("!"): gray ring with a red dot.
    error: bool,
    /// No value yet ("...", "--", "n/a"): track only.
    inactive: bool,
    system: bool,
    tooltip: String,
}

/// Left edge (client x) of each ring.
fn ring_slots(items: &[RingItem]) -> Vec<i32> {
    let mut x = sc(LEFT_DIVIDER_W) + sc(DIVIDER_RIGHT_MARGIN);
    let mut slots = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            x += sc(RING_GAP);
            if item.system && !items[i - 1].system {
                x += sc(RING_GROUP_GAP);
            }
        }
        slots.push(x);
        x += sc(RING_D);
    }
    slots
}

/// Must agree with `ring_slots` for the same counts.
fn ring_layout_width(providers: usize, system: usize) -> i32 {
    let n = (providers + system).max(1) as i32;
    let mut w = sc(LEFT_DIVIDER_W) + sc(DIVIDER_RIGHT_MARGIN) + sc(RING_D) * n + sc(RING_GAP) * (n - 1);
    if providers > 0 && system > 0 {
        w += sc(RING_GROUP_GAP);
    }
    w + sc(RIGHT_MARGIN)
}

fn ring_index_at(items: &[RingItem], x: i32, y: i32) -> Option<usize> {
    if y < 0 || y >= sc(WIDGET_HEIGHT) {
        return None;
    }
    let half_gap = sc(RING_GAP) / 2;
    ring_slots(items)
        .iter()
        .position(|&left| x >= left - half_gap && x < left + sc(RING_D) + half_gap)
}

fn ring_level_color(percent: f64, is_dark: bool) -> Color {
    let hex = if percent >= RING_CRIT_PERCENT {
        if is_dark { "#F85149" } else { "#CF222E" }
    } else if percent >= RING_WARN_PERCENT {
        if is_dark { "#F0883E" } else { "#E07B00" }
    } else if is_dark {
        "#3FB950"
    } else {
        "#2DA44E"
    };
    Color::from_hex(hex)
}

/// Remaining-quota colours: green above 30% left, orange 10-30%, red below 10%.
fn ring_remaining_color(remaining: f64, is_dark: bool) -> Color {
    let used_equivalent = if remaining < 10.0 {
        RING_CRIT_PERCENT
    } else if remaining <= 30.0 {
        RING_WARN_PERCENT
    } else {
        0.0
    };
    ring_level_color(used_equivalent, is_dark)
}

fn ring_track_color(is_dark: bool) -> Color {
    if is_dark {
        Color::from_hex("#4A4A4A")
    } else {
        Color::from_hex("#D0D0D0")
    }
}

/// A usage text that carries a real value (not a placeholder or error).
fn usage_text_has_value(text: &str) -> bool {
    !matches!(text, "" | "--" | "..." | "!" | "n/a")
}

/// "78%·3d" -> "78% used · 22% left · resets in 3d"; placeholders become words.
fn tip_value(text: &str, used: f64) -> String {
    match text {
        "!" => "error (poll failed)".to_string(),
        "..." => "loading\u{2026}".to_string(),
        "--" | "" => "n/a".to_string(),
        "n/a" => "n/a".to_string(),
        _ => {
            let (pct, cd) = match text.split_once(['\u{00b7}', '~']) {
                Some((pct, cd)) => (pct, Some(cd)),
                None => (text.trim_end_matches('~'), None),
            };
            let left = (100.0 - used).clamp(0.0, 100.0);
            let mut out = format!("{pct} used \u{00b7} {left:.0}% left");
            match cd {
                Some(cd) if cd.chars().next().is_some_and(|c| c.is_ascii_digit()) => {
                    out.push_str(&format!(" \u{00b7} resets in {cd}"))
                }
                Some(cd) if !cd.is_empty() => out.push_str(&format!(" \u{00b7} resets {cd}")),
                _ => {}
            }
            out
        }
    }
}

fn push_tip_line(lines: &mut Vec<String>, label: &str, text: &str, used: f64) {
    if text != "--" {
        lines.push(format!("{label}: {}", tip_value(text, used)));
    }
}

const WEEK_SECS: f64 = 604_800.0;
const SESSION_SECS: f64 = 18_000.0;

/// Share of the window's time still to run (0..=1): the pace target for the
/// remaining quota. None when the reset time is unknown.
fn time_left_fraction(resets_at: Option<SystemTime>, window_secs: f64) -> Option<f64> {
    let reset = resets_at?;
    let left = reset
        .duration_since(SystemTime::now())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    Some((left / window_secs).clamp(0.0, 1.0))
}

/// One usage window of a provider: used %, display text, reset time.
type Window<'a> = (f64, &'a str, Option<SystemTime>);

/// Provider ring, OpenBot style: the arc is the quota REMAINING in the weekly
/// window (session/5h only when there is no weekly window) and the tick is the
/// pace target, i.e. the share of the window's time still left.
fn provider_ring(
    mask: &'static [u8],
    label: &'static str,
    tint: Color,
    session: Window,
    weekly: Window,
    mut lines: Vec<String>,
) -> RingItem {
    let ((used, main_text, resets_at), window_secs, window_label) = if weekly.1 != "--" {
        (weekly, WEEK_SECS, "weekly")
    } else {
        (session, SESSION_SECS, "5h")
    };
    let has_value = usage_text_has_value(main_text);
    let remaining = (100.0 - used).clamp(0.0, 100.0);
    let mut pace = time_left_fraction(resets_at, window_secs).map(|f| f * 100.0);
    // Quota windows that start on first use report no reset time while unused:
    // the whole window is still ahead, so the pace target is a full ring.
    let not_started = has_value && pace.is_none() && used <= 0.0;
    if not_started {
        pace = Some(100.0);
        lines.push(format!(
            "Pace ({window_label}): window not started \u{00b7} {remaining:.0}% left"
        ));
    } else if has_value {
        if let Some(pace) = pace {
            // A couple of points of slack so a fresh window doesn't read as over pace.
            let verdict = if remaining + 2.0 >= pace {
                "within pace"
            } else {
                "over pace (using faster than the clock)"
            };
            lines.push(format!(
                "Pace ({window_label}): should be \u{2264} {pace:.0}% left now \u{00b7} {remaining:.0}% left, {verdict}"
            ));
        }
    }
    RingItem {
        mask,
        label: label.to_string(),
        tint,
        percent: remaining,
        tick: pace.filter(|_| has_value),
        remaining: true,
        error: main_text == "!",
        inactive: !has_value,
        system: false,
        tooltip: lines.join("\n"),
    }
}

/// Snapshot of every ring to draw, in display order (same as the bar layout).
fn current_ring_items() -> Vec<RingItem> {
    // Gather outside the state lock: the nick lookup may call back into it.
    let show_claude = lock_state().as_ref().map(|s| s.show_claude_code).unwrap_or(false);
    let nick = if show_claude { claude_account_nick() } else { None };
    let agi = ANTIGRAVITY_BARS.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let system = sysinfo::latest();

    let state = lock_state();
    let Some(s) = state.as_ref() else {
        return Vec::new();
    };
    let is_dark = s.is_dark;
    let data = s.data.as_ref();
    // Reset times of a provider's (session, weekly) windows from the last poll.
    let resets = |usage: Option<&crate::models::UsageData>| {
        (
            usage.and_then(|u| u.session.resets_at),
            usage.and_then(|u| u.weekly.resets_at),
        )
    };
    let mut items: Vec<(i32, RingItem)> = Vec::new();

    if s.show_claude_code {
        let mut lines = vec![match nick.as_deref() {
            Some(nick) => format!("Claude Code \u{00b7} {nick}"),
            None => "Claude Code".to_string(),
        }];
        push_tip_line(&mut lines, "5h", &s.session_text, s.session_percent);
        push_tip_line(&mut lines, "Wk", &s.weekly_text, s.weekly_percent);
        if s.show_fable {
            push_tip_line(&mut lines, "Fable Wk", &s.fable_weekly_text, s.fable_weekly_percent);
        }
        let (rs, rw) = resets(data.and_then(|d| d.claude_code.as_ref()));
        items.push((
            0,
            provider_ring(
                CLAUDE_LOGO_MASK,
                "",
                claude_accent_color(),
                (s.session_percent, &s.session_text, rs),
                (s.weekly_percent, &s.weekly_text, rw),
                lines,
            ),
        ));
    }
    if s.show_kimi {
        let mut lines = vec!["Kimi".to_string()];
        push_tip_line(&mut lines, "5h", &s.kimi_session_text, s.kimi_session_percent);
        push_tip_line(&mut lines, "Wk", &s.kimi_weekly_text, s.kimi_weekly_percent);
        let (rs, rw) = resets(data.and_then(|d| d.kimi.as_ref()));
        items.push((
            1,
            provider_ring(
                KIMI_LOGO_MASK,
                "",
                kimi_accent_color(is_dark),
                (s.kimi_session_percent, &s.kimi_session_text, rs),
                (s.kimi_weekly_percent, &s.kimi_weekly_text, rw),
                lines,
            ),
        ));
    }
    if s.show_codex {
        let mut lines = vec!["Codex".to_string()];
        push_tip_line(&mut lines, "5h", &s.codex_session_text, s.codex_session_percent);
        push_tip_line(&mut lines, "Wk", &s.codex_weekly_text, s.codex_weekly_percent);
        let (rs, rw) = resets(data.and_then(|d| d.codex.as_ref()));
        items.push((
            2,
            provider_ring(
                CODEX_LOGO_MASK,
                "",
                codex_accent_color(is_dark),
                (s.codex_session_percent, &s.codex_session_text, rs),
                (s.codex_weekly_percent, &s.codex_weekly_text, rw),
                lines,
            ),
        ));
    }
    if s.show_grok {
        // `grok` internally = the Cursor plan read through cursor-agent.
        let mut lines = vec!["Cursor".to_string()];
        push_tip_line(&mut lines, "Wk", &s.grok_text, s.grok_percent);
        let (_, rw) = resets(data.and_then(|d| d.grok.as_ref()));
        items.push((
            2,
            provider_ring(
                CURSOR_LOGO_MASK,
                "",
                codex_accent_color(is_dark),
                (0.0, "--", None),
                (s.grok_percent, &s.grok_text, rw),
                lines,
            ),
        ));
    }
    if SHOW_XAI_GROK.load(Ordering::Relaxed) {
        let strings = s.language.strings();
        let xai = XAI_GROK_DATA.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let (percent, text, resets_at, tier, window_secs) = match &xai {
            Some(Ok(usage)) => (
                usage.section.percentage,
                poller::format_line(&usage.section, strings),
                usage.section.resets_at,
                usage.tier.clone(),
                usage.window_secs,
            ),
            Some(Err(_)) => (0.0, "!".to_string(), None, None, WEEK_SECS),
            None => (0.0, "...".to_string(), None, None, WEEK_SECS),
        };
        let mut lines = vec![match tier.as_deref() {
            Some(tier) => format!("Grok (xAI) \u{00b7} {tier}"),
            None => "Grok (xAI)".to_string(),
        }];
        push_tip_line(&mut lines, "Wk credits", &text, percent);
        if let Some(Err(reason)) = &xai {
            lines.push(format!("Last poll: {reason}"));
        }
        let mut item = provider_ring(
            XAI_GROK_LOGO_MASK,
            "",
            xai_accent_color(is_dark),
            (0.0, "--", None),
            (percent, &text, resets_at),
            lines,
        );
        // The billing period need not be exactly a week: re-derive the tick.
        if !item.inactive && !item.error {
            if let Some(f) = time_left_fraction(resets_at, window_secs) {
                item.tick = Some(f * 100.0);
            }
        }
        items.push((2, item));
    }
    if s.show_antigravity {
        let group = if poller::antigravity_claude_group() {
            "Claude/GPT"
        } else {
            "Gemini"
        };
        let mut lines = vec![match agi.plan_label.as_deref() {
            Some(plan) => format!("Antigravity \u{00b7} agi {plan}"),
            None => "Antigravity".to_string(),
        }];
        push_tip_line(
            &mut lines,
            &format!("{group} 5h"),
            &s.antigravity_session_text,
            s.antigravity_session_percent,
        );
        push_tip_line(
            &mut lines,
            &format!("{group} Wk"),
            &s.antigravity_weekly_text,
            s.antigravity_weekly_percent,
        );
        if poller::antigravity_claude_group() {
            if let Some((pct, text)) = agi.gemini.as_ref() {
                push_tip_line(&mut lines, "Gemini 5h", text, *pct);
            }
        }
        if let Some((pct, text)) = agi.argon.as_ref() {
            push_tip_line(&mut lines, "Argon Wk", text, *pct);
        }
        let (rs, rw) = resets(data.and_then(|d| d.antigravity.as_ref()));
        items.push((
            3,
            provider_ring(
                ANTIGRAVITY_LOGO_MASK,
                "",
                antigravity_accent_color(),
                (s.antigravity_session_percent, &s.antigravity_session_text, rs),
                (s.antigravity_weekly_percent, &s.antigravity_weekly_text, rw),
                lines,
            ),
        ));
    }
    // Same stable ordering as the bar layout.
    items.sort_by_key(|(order, _)| *order);
    let mut items: Vec<RingItem> = items.into_iter().map(|(_, item)| item).collect();

    if s.show_system {
        let tooltip = system_tooltip(system.as_ref());
        let mut values: Vec<(String, Option<f64>)> = vec![
            ("CPU".to_string(), system.as_ref().map(|st| st.cpu_percent)),
            ("RAM".to_string(), system.as_ref().map(|st| st.ram_percent)),
            ("SW".to_string(), system.as_ref().map(|st| st.swap_percent)),
        ];
        // One ring per fixed disk, labelled with its drive ("C:", "D:").
        for i in 0..system_disk_count() {
            match system.as_ref().and_then(|st| st.disks.get(i)) {
                Some(disk) => values.push((disk.label.clone(), Some(disk.percent))),
                None => values.push(("--".to_string(), None)),
            }
        }
        for (label, value) in values {
            items.push(RingItem {
                mask: &[],
                label,
                tint: Color::from_hex(if is_dark { "#C8C8C8" } else { "#404040" }),
                percent: value.unwrap_or(0.0),
                tick: None,
                remaining: false,
                error: false,
                inactive: value.is_none(),
                system: true,
                tooltip: tooltip.clone(),
            });
        }
    }
    items
}

fn system_tooltip(system: Option<&sysinfo::SystemStats>) -> String {
    let Some(st) = system else {
        return "System \u{00b7} waiting for first sample".to_string();
    };
    let mut lines = vec![
        "System".to_string(),
        format!("CPU: {:.0}%", st.cpu_percent),
        format!("RAM: {:.0}%", st.ram_percent),
        format!("SWAP (commit): {:.0}%", st.swap_percent),
    ];
    for disk in &st.disks {
        lines.push(format!(
            "{} {} GB ({:.0}%)",
            disk.label,
            sysinfo::format_disk(disk),
            disk.percent
        ));
    }
    lines.push(format!(
        "Net: \u{2191}{}  \u{2193}{}",
        sysinfo::format_rate(st.upload_bps),
        sysinfo::format_rate(st.download_bps)
    ));
    lines.push(format!("IP: {}", st.ip));
    lines.join("\n")
}

fn lerp_color(a: Color, b: Color, t: f64) -> Color {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| (x as f64 + (y as f64 - x as f64) * t).round() as u8;
    Color::new(mix(a.r, b.r), mix(a.g, b.g), mix(a.b, b.b))
}

/// Paint the ring layout: drag handle on the left, then one ring per item.
fn paint_rings(
    hdc: HDC,
    width: i32,
    height: i32,
    is_dark: bool,
    bg: &Color,
    text_color: &Color,
    items: &[RingItem],
) {
    unsafe {
        let client_rect = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        let bg_brush = CreateSolidBrush(COLORREF(bg.to_colorref()));
        FillRect(hdc, &client_rect, bg_brush);
        let _ = DeleteObject(bg_brush);

        // Drag handle: same two-tone divider as the bar layout.
        let divider_h = sc(25);
        let divider_top = (height - divider_h) / 2;
        let (div_left, div_right) = if is_dark {
            ((80, 80, 80), (40, 40, 40))
        } else {
            ((160, 160, 160), (230, 230, 230))
        };
        for (color, left, right) in [(div_left, 0, sc(2)), (div_right, sc(2), sc(3))] {
            let brush = CreateSolidBrush(COLORREF(native_interop::colorref(color.0, color.1, color.2)));
            let rect = RECT {
                left,
                top: divider_top,
                right,
                bottom: divider_top + divider_h,
            };
            FillRect(hdc, &rect, brush);
            let _ = DeleteObject(brush);
        }

        let font_name = native_interop::wide_str("Segoe UI");
        let font = CreateFontW(
            sc(-11),
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_TT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            CLEARTYPE_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            PCWSTR::from_raw(font_name.as_ptr()),
        );
        // Word labels ("CPU", "RAM", "SW") need a smaller face to fit inside.
        let small_font = CreateFontW(
            sc(-8),
            0,
            0,
            0,
            FW_MEDIUM.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_TT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            CLEARTYPE_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            PCWSTR::from_raw(font_name.as_ptr()),
        );
        let old_font = SelectObject(hdc, font);
        let _ = SetBkMode(hdc, TRANSPARENT);

        let d = sc(RING_D);
        let top = (height - d) / 2;
        for (item, left) in items.iter().zip(ring_slots(items)) {
            draw_ring(hdc, left, top, d, item, bg, is_dark);
            if !item.mask.is_empty() {
                let logo = sc(RING_LOGO_SIZE);
                draw_logo(
                    hdc,
                    left + (d - logo) / 2,
                    top + (d - logo) / 2,
                    logo,
                    item.mask,
                    &item.tint,
                    bg,
                );
            } else {
                let color = if item.system { *text_color } else { item.tint };
                let _ = SetTextColor(hdc, COLORREF(color.to_colorref()));
                SelectObject(
                    hdc,
                    if item.system && !item.label.ends_with(':') {
                        small_font
                    } else {
                        font
                    },
                );
                let mut wide: Vec<u16> = item.label.encode_utf16().collect();
                let mut rect = RECT {
                    left,
                    top,
                    right: left + d,
                    bottom: top + d,
                };
                let _ = DrawTextW(
                    hdc,
                    &mut wide,
                    &mut rect,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                );
            }
        }

        SelectObject(hdc, old_font);
        let _ = DeleteObject(font);
        let _ = DeleteObject(small_font);
    }
}

/// Anti-aliased ring drawn per pixel (GDI arcs are aliased), blended over `bg`
/// like `draw_logo`: track, coloured arc from 12 o'clock clockwise, optional
/// weekly tick and error dot.
fn draw_ring(hdc: HDC, x: i32, y: i32, d: i32, item: &RingItem, bg: &Color, is_dark: bool) {
    let scale = CURRENT_DPI.load(Ordering::Relaxed) as f64 / 96.0;
    let center = d as f64 / 2.0;
    let r_out = center - 1.0 * scale;
    let r_in = r_out - RING_THICKNESS * scale;
    let r_mid = (r_in + r_out) / 2.0;
    let track = ring_track_color(is_dark);
    let arc = if item.remaining {
        ring_remaining_color(item.percent, is_dark)
    } else {
        ring_level_color(item.percent, is_dark)
    };
    let arc_frac = if item.error || item.inactive {
        0.0
    } else {
        item.percent.clamp(0.0, 100.0) / 100.0
    };
    let tick_color = if is_dark {
        Color::from_hex("#F0F0F0")
    } else {
        Color::from_hex("#1F1F1F")
    };
    let tick = item
        .tick
        .filter(|_| !item.error && !item.inactive)
        .map(|pct| {
            let a = pct.clamp(0.0, 100.0) / 100.0 * std::f64::consts::TAU;
            (a.sin(), -a.cos())
        });
    let tick_half_w = (1.6 * scale).max(1.0) / 2.0;
    let dot_r = 3.5 * scale;
    let dot_c = (center + r_mid * 0.72, center + r_mid * 0.72);
    let dot_color = Color::from_hex(if is_dark { "#F85149" } else { "#CF222E" });
    let full = std::f64::consts::TAU * r_mid;

    for py in 0..d {
        for px in 0..d {
            let dx = px as f64 + 0.5 - center;
            let dy = py as f64 + 0.5 - center;
            let r = (dx * dx + dy * dy).sqrt();
            let mut color = *bg;
            let mut touched = false;

            let cov = ((r - r_in).min(r_out - r) + 0.5).clamp(0.0, 1.0);
            if cov > 0.0 {
                // Fraction of the way round, clockwise from 12 o'clock.
                let mut frac = dx.atan2(-dy) / std::f64::consts::TAU;
                if frac < 0.0 {
                    frac += 1.0;
                }
                let m = if arc_frac >= 1.0 {
                    1.0
                } else if arc_frac <= 0.0 {
                    0.0
                } else {
                    (0.5 + (arc_frac - frac) * full).clamp(0.0, 1.0)
                };
                color = lerp_color(*bg, lerp_color(track, arc, m), cov);
                touched = true;
            }
            if let Some((ux, uy)) = tick {
                let along = dx * ux + dy * uy;
                let perp = (dx * uy - dy * ux).abs();
                let t = (tick_half_w - perp + 0.5).clamp(0.0, 1.0)
                    * (along - (r_in - 1.0 * scale) + 0.5).clamp(0.0, 1.0)
                    * ((r_out + 1.0 * scale) - along + 0.5).clamp(0.0, 1.0);
                if t > 0.0 {
                    color = lerp_color(color, tick_color, t);
                    touched = true;
                }
            }
            if item.error {
                let dd = ((px as f64 + 0.5 - dot_c.0).powi(2) + (py as f64 + 0.5 - dot_c.1).powi(2))
                    .sqrt();
                // Thin background halo so the dot reads against the ring.
                let halo = (dot_r + 1.0 * scale - dd + 0.5).clamp(0.0, 1.0);
                let t = (dot_r - dd + 0.5).clamp(0.0, 1.0);
                if halo > 0.0 {
                    color = lerp_color(lerp_color(color, *bg, halo), dot_color, t);
                    touched = true;
                }
            }
            if touched {
                unsafe {
                    let _ = SetPixelV(
                        hdc,
                        x + px,
                        y + py,
                        COLORREF(native_interop::colorref(color.r, color.g, color.b)),
                    );
                }
            }
        }
    }
}

// --- Hover tooltip ---------------------------------------------------------
// An owner-drawn topmost popup (not a child of the taskbar) so it can float
// above the taskbar. Click-through and never activated.

struct TipState {
    hwnd: isize,
    hovered: Option<usize>,
    tracking: bool,
}

static TIP: Mutex<TipState> = Mutex::new(TipState {
    hwnd: 0,
    hovered: None,
    tracking: false,
});
static TIP_TEXT: Mutex<String> = Mutex::new(String::new());
static TIP_DARK: AtomicBool = AtomicBool::new(true);
const TIP_PAD: i32 = 8;

fn tip_font() -> HFONT {
    let font_name = native_interop::wide_str("Segoe UI");
    unsafe {
        CreateFontW(
            sc(-12),
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_TT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            CLEARTYPE_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            PCWSTR::from_raw(font_name.as_ptr()),
        )
    }
}

fn tip_colors() -> (Color, Color, Color) {
    // (background, border, text)
    if TIP_DARK.load(Ordering::Relaxed) {
        (
            Color::from_hex("#2B2B2B"),
            Color::from_hex("#555555"),
            Color::from_hex("#F0F0F0"),
        )
    } else {
        (
            Color::from_hex("#FBFBFB"),
            Color::from_hex("#C8C8C8"),
            Color::from_hex("#1F1F1F"),
        )
    }
}

unsafe extern "system" fn tip_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let (bg, border, fg) = tip_colors();
            let bg_brush = CreateSolidBrush(COLORREF(bg.to_colorref()));
            FillRect(hdc, &rc, bg_brush);
            let _ = DeleteObject(bg_brush);
            let border_brush = CreateSolidBrush(COLORREF(border.to_colorref()));
            FrameRect(hdc, &rc, border_brush);
            let _ = DeleteObject(border_brush);

            let font = tip_font();
            let old_font = SelectObject(hdc, font);
            let _ = SetBkMode(hdc, TRANSPARENT);
            let _ = SetTextColor(hdc, COLORREF(fg.to_colorref()));
            let text = TIP_TEXT.lock().unwrap_or_else(|p| p.into_inner()).clone();
            let mut wide: Vec<u16> = text.encode_utf16().collect();
            let mut text_rc = RECT {
                left: rc.left + sc(TIP_PAD),
                top: rc.top + sc(TIP_PAD) / 2 + sc(1),
                right: rc.right - sc(TIP_PAD),
                bottom: rc.bottom - sc(TIP_PAD) / 2,
            };
            let _ = DrawTextW(hdc, &mut wide, &mut text_rc, DT_LEFT | DT_NOPREFIX);
            SelectObject(hdc, old_font);
            let _ = DeleteObject(font);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn ensure_tip_window() -> Option<HWND> {
    let mut tip = TIP.lock().unwrap_or_else(|p| p.into_inner());
    if tip.hwnd != 0 {
        return Some(HWND(tip.hwnd as *mut _));
    }
    unsafe {
        let hinstance = GetModuleHandleW(PCWSTR::null()).ok()?;
        let class_name = native_interop::wide_str("ClaudeCodeUsageMonitorTip");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(tip_wnd_proc),
            hInstance: HINSTANCE(hinstance.0),
            hCursor: LoadCursorW(HINSTANCE::default(), IDC_ARROW).unwrap_or_default(),
            lpszClassName: PCWSTR::from_raw(class_name.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
            PCWSTR::from_raw(class_name.as_ptr()),
            PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            HWND::default(),
            HMENU::default(),
            hinstance,
            None,
        )
        .ok()?;
        tip.hwnd = hwnd.0 as isize;
        Some(hwnd)
    }
}

/// Show (or move/update) the tooltip for ring `index` of the widget `hwnd`.
fn show_ring_tip(widget: HWND, index: usize, items: &[RingItem]) {
    let (Some(item), Some(&left)) = (items.get(index), ring_slots(items).get(index)) else {
        hide_ring_tip();
        return;
    };
    let Some(tip_hwnd) = ensure_tip_window() else {
        return;
    };
    let is_dark = lock_state().as_ref().map(|s| s.is_dark).unwrap_or(true);
    TIP_DARK.store(is_dark, Ordering::Relaxed);
    *TIP_TEXT.lock().unwrap_or_else(|p| p.into_inner()) = item.tooltip.clone();

    unsafe {
        // Measure the text with the tooltip font.
        let hdc = GetDC(tip_hwnd);
        let font = tip_font();
        let old_font = SelectObject(hdc, font);
        let mut wide: Vec<u16> = item.tooltip.encode_utf16().collect();
        let mut rc = RECT::default();
        let _ = DrawTextW(hdc, &mut wide, &mut rc, DT_LEFT | DT_NOPREFIX | DT_CALCRECT);
        SelectObject(hdc, old_font);
        let _ = DeleteObject(font);
        ReleaseDC(tip_hwnd, hdc);
        let w = rc.right - rc.left + sc(TIP_PAD) * 2;
        let h = rc.bottom - rc.top + sc(TIP_PAD) + sc(2);

        let mut anchor = POINT {
            x: left + sc(RING_D) / 2,
            y: 0,
        };
        let _ = ClientToScreen(widget, &mut anchor);
        let mut widget_rect = RECT::default();
        let _ = GetWindowRect(widget, &mut widget_rect);
        let monitor = MonitorFromWindow(widget, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let mon = if GetMonitorInfoW(monitor, &mut mi).as_bool() {
            mi.rcMonitor
        } else {
            RECT {
                left: i32::MIN / 2,
                top: i32::MIN / 2,
                right: i32::MAX / 2,
                bottom: i32::MAX / 2,
            }
        };
        let mut y = widget_rect.top - h - sc(8);
        if y < mon.top {
            // Taskbar at the top of the screen: open downwards.
            y = widget_rect.bottom + sc(8);
        }
        let x = (anchor.x - w / 2).clamp(mon.left + sc(4), (mon.right - w - sc(4)).max(mon.left));
        let _ = SetWindowPos(
            tip_hwnd,
            HWND_TOPMOST,
            x,
            y,
            w,
            h,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        let _ = InvalidateRect(tip_hwnd, None, true);
    }
    TIP.lock().unwrap_or_else(|p| p.into_inner()).hovered = Some(index);
}

fn hide_ring_tip() {
    let hwnd = {
        let mut tip = TIP.lock().unwrap_or_else(|p| p.into_inner());
        tip.hovered = None;
        tip.hwnd
    };
    if hwnd != 0 {
        unsafe {
            let _ = ShowWindow(HWND(hwnd as *mut _), SW_HIDE);
        }
    }
}

fn handle_ring_hover(widget: HWND, x: i32, y: i32) {
    let (tracking, hovered) = {
        let tip = TIP.lock().unwrap_or_else(|p| p.into_inner());
        (tip.tracking, tip.hovered)
    };
    if !tracking {
        let mut tme = TRACKMOUSEEVENT {
            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: widget,
            dwHoverTime: 0,
        };
        if unsafe { TrackMouseEvent(&mut tme) }.is_ok() {
            TIP.lock().unwrap_or_else(|p| p.into_inner()).tracking = true;
        }
    }
    let items = current_ring_items();
    match ring_index_at(&items, x, y) {
        Some(index) if hovered != Some(index) => show_ring_tip(widget, index, &items),
        Some(_) => {}
        None if hovered.is_some() => hide_ring_tip(),
        None => {}
    }
}

/// Re-render an open tooltip's text (called after each widget repaint).
fn refresh_ring_tip(widget: HWND) {
    let hovered = TIP.lock().unwrap_or_else(|p| p.into_inner()).hovered;
    let Some(index) = hovered else {
        return;
    };
    if !ring_layout_enabled() {
        hide_ring_tip();
        return;
    }
    let items = current_ring_items();
    let changed = items
        .get(index)
        .map(|item| *TIP_TEXT.lock().unwrap_or_else(|p| p.into_inner()) != item.tooltip)
        .unwrap_or(true);
    if changed {
        show_ring_tip(widget, index, &items);
    }
}
