//! Win32 front end: one UI thread owning a hidden controller window, the hooks and the tab bars.

mod app;
mod autostart;
mod hooks;
mod settings_window;
mod tabbar;
mod tray;
mod updater;
mod win;

use std::cell::{Cell, RefCell};
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{fs, thread};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT,
    WAIT_ABANDONED, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::System::Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SetErrorMode};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MAPVK_VSC_TO_VK, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, MapVirtualKeyW, RegisterHotKey,
    UnregisterHotKey, VK_OEM_1, VK_OEM_3, VK_OEM_102,
};
use windows::Win32::UI::Shell::NIN_BALLOONUSERCLICK;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, w};

use app::App;
use settings_window::WM_APP_SETTINGS;
use tabbar::WM_APP_TAB;
use tray::{MenuInfo, Tray, TrayChoice};
use updater::{Outcome, WM_APP_UPDATE};

use crate::command::TabCommand;
use crate::handoff::Launch;
use crate::settings::{self, MaximizedBar, Settings};
use crate::update::{self, BuildInfo, Job, Updater};

const CONTROLLER_CLASS: PCWSTR = w!("GrouplyController");
const WM_APP_TRAY: u32 = WM_APP + 3;
const HOTKEY_NEXT: i32 = 1;
const HOTKEY_PREV: i32 = 2;
const TIMER_UPDATE: usize = 2;
const TIMER_SAVE: usize = 4;
const TIMER_TRAY: usize = 5;
/// The settings window saves this long after the last change, not on every step of a drag.
const SAVE_DELAY_MS: u32 = 600;
/// The first check waits a little, so the network is up when Grouply starts at sign-in.
const FIRST_CHECK_MS: u32 = 30_000;
const CHECK_INTERVAL_MS: u32 = 6 * 60 * 60 * 1000;
/// A failed check is tried again this soon, then half as often each time until it works.
const FIRST_RETRY_MS: u32 = 5 * 60 * 1000;
/// How often, and how many times, the tray icon is tried again when Explorer didn't take it.
const TRAY_RETRY_MS: u32 = 5_000;
const TRAY_RETRIES: u32 = 12;
/// A second Grouply sends this to the one already running, which shows its settings window.
const ACTIVATE_MESSAGE: PCWSTR = w!("Grouply.Activate");

/// Set by `--self-test`: failures are reported by exit code only, with no dialog to wait on.
static QUIET: AtomicBool = AtomicBool::new(false);
/// Set while a build that an update started is still starting up. A panic in that time puts the
/// previous build back, as a start-up error does.
static ROLL_BACK_ON_PANIC: AtomicBool = AtomicBool::new(false);
/// What the user is told after either kind of roll-back.
const ROLLED_BACK: &str =
    "The update didn't work, so the previous version was put back. Start Grouply again to use it.";

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
    static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
    static ACTIVATE: Cell<u32> = const { Cell::new(0) };
    /// Settings changed in the window and not yet written to the file.
    static SAVE_PENDING: Cell<bool> = const { Cell::new(false) };
    /// Whether the notification shown last offered an update, so a click on it installs one.
    static UPDATE_OFFERED: Cell<bool> = const { Cell::new(false) };
    static CHECK_RETRY_MS: Cell<u32> = const { Cell::new(FIRST_RETRY_MS) };
    static TRAY_RETRIES_LEFT: Cell<u32> = const { Cell::new(TRAY_RETRIES) };
    /// Startup warnings held back until there is a tray icon to show them from.
    static HELD_WARNINGS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static UPDATER: RefCell<Updater> =
        RefCell::new(Updater::new(BuildInfo::current(), updater::native_arch()));
}

/// Runs `f` against the app unless it is already in use further up the stack.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|cell| {
        let mut guard = cell.try_borrow_mut().ok()?;
        guard.as_mut().map(f)
    })
}

struct InstanceLock(HANDLE);

impl Drop for InstanceLock {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Holds the per-session instance mutex, or returns None if Grouply is already running.
/// After an update, waits for the previous instance to exit instead.
fn single_instance(after_update: bool) -> windows::core::Result<Option<InstanceLock>> {
    let handle = unsafe { CreateMutexW(None, true, w!("Local\\Grouply.Instance"))? };
    let lock = InstanceLock(handle);
    if unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
        return Ok(Some(lock));
    }
    if after_update {
        // The old instance never releases the mutex; it is abandoned when that process exits.
        let wait = unsafe { WaitForSingleObject(handle, 15_000) };
        if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
            return Ok(Some(lock));
        }
    }
    Ok(None)
}

/// Asks the Grouply that is already running to show itself, so a second launch does something
/// the user can see. The tray icon is easy to miss: Windows 11 starts it in the overflow menu.
fn activate_running_instance() {
    unsafe {
        let Ok(running) = FindWindowW(CONTROLLER_CLASS, w!("Grouply")) else {
            return;
        };
        // This process was just started by the user, so it may hand on the right to come forward.
        let mut pid = 0;
        GetWindowThreadProcessId(running, Some(&mut pid));
        let _ = AllowSetForegroundWindow(pid);
        let message = RegisterWindowMessageW(ACTIVATE_MESSAGE);
        let _ = PostMessageW(Some(running), message, WPARAM(0), LPARAM(0));
    }
}

pub fn run() -> windows::core::Result<()> {
    // Physical pixels everywhere, so positions match other apps' windows on every monitor.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    // No "drive not ready" or "DLL not found" dialogs from the system. Processes started from
    // here inherit this, so an update that can't load exits at once instead of waiting on a
    // dialog, and `updater::install` sees it fail.
    unsafe { SetErrorMode(SEM_FAILCRITICALERRORS) };
    let args = std::env::args_os()
        .skip(1)
        .filter_map(|a| a.into_string().ok());
    let launch = Launch::parse(args);
    QUIET.store(launch.self_test, Ordering::Relaxed);
    let Some(_lock) = single_instance(launch.updated)? else {
        if !launch.updated && !launch.self_test {
            activate_running_instance();
        }
        return Ok(());
    };
    ROLL_BACK_ON_PANIC.store(launch.updated, Ordering::Relaxed);
    let started = start(&launch);
    // When start-up fails part-way, what it had created goes away with it: the tray icon would
    // otherwise linger until the pointer next passes over it.
    drop(APP.take());
    drop(TRAY.take());
    // An update that can't start must not leave the user without a working Grouply.
    match started {
        Err(error) if launch.updated && updater::roll_back() => Err(windows::core::Error::new(
            error.code(),
            format!("{}\n\n{ROLLED_BACK}", error.message()),
        )),
        other => other,
    }
}

/// Everything after the single-instance check: sets up, runs the message loop, and tears down.
fn start(launch: &Launch) -> windows::core::Result<()> {
    let instance: HINSTANCE = unsafe { GetModuleHandleW(None)? }.into();
    let class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(controller_proc),
        hInstance: instance,
        lpszClassName: CONTROLLER_CLASS,
        ..Default::default()
    };
    if unsafe { RegisterClassExW(&class) } == 0 {
        return Err(windows::core::Error::from_thread());
    }
    tabbar::register_class(instance)?;
    settings_window::register_class(instance)?;

    // A real (hidden) top-level window rather than a message-only one: it owns popup menus and
    // receives broadcasts such as theme changes and TaskbarCreated.
    let controller = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            CONTROLLER_CLASS,
            w!("Grouply"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )?
    };
    TASKBAR_CREATED.set(unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) });
    ACTIVATE.set(unsafe { RegisterWindowMessageW(ACTIVATE_MESSAGE) });

    let mut loaded = load_settings();
    let settings = loaded.settings.clone();
    if !register_hotkeys(controller, settings.cycle_hotkeys) {
        loaded.warnings.push(HOTKEY_TAKEN.into());
    }
    configure_hover_timer(controller, settings.maximized != MaximizedBar::Always);
    APP.with_borrow_mut(|app| *app = Some(App::new(controller, instance, settings)));
    // Before the groups are adopted: lining their windows up causes events that must be seen.
    let hooks = hooks::Hooks::install(controller)?;
    with_app(|app| app.adopt(&launch.groups));
    follow_groups();
    let tooltip = UPDATER.with_borrow(Updater::tooltip);
    let tray = Tray::add(controller, instance, WM_APP_TRAY, &tooltip);
    let shown = tray.is_shown();
    TRAY.set(Some(tray));
    if shown {
        notify_warnings(&loaded.warnings);
    } else {
        HELD_WARNINGS.set(loaded.warnings);
        let _ = unsafe { SetTimer(Some(controller), TIMER_TRAY, TRAY_RETRY_MS, None) };
    }
    if UPDATER.with_borrow(Updater::can_check) {
        let _ = unsafe { SetTimer(Some(controller), TIMER_UPDATE, FIRST_CHECK_MS, None) };
    }
    // Startup got this far, so the build an update replaced is no longer needed to fall back on.
    ROLL_BACK_ON_PANIC.store(false, Ordering::Relaxed);
    updater::remove_leftovers();
    if launch.self_test {
        unsafe { PostQuitMessage(0) };
    }

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    drop(hooks);
    if let Some(mut app) = APP.with_borrow_mut(Option::take) {
        app.shutdown();
    }
    TRAY.with_borrow_mut(Option::take);
    Ok(())
}

pub fn report_fatal(error: &windows::core::Error) {
    if QUIET.load(Ordering::Relaxed) {
        return;
    }
    let text = HSTRING::from(format!("Grouply could not start.\n\n{error}"));
    unsafe { MessageBoxW(None, &text, w!("Grouply"), MB_ICONERROR | MB_OK) };
}

/// Makes a panic visible. A release build has no console, and a panic in a window procedure
/// ends the process, so without this Grouply would simply vanish. The report is also written to
/// `crash.log` beside the settings file.
pub fn report_panics() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default(info);
        // Nothing in here may panic, or use the thread-local app state: it may be borrowed at
        // the point of the panic.
        let mut text = format!(
            "Grouply {} stopped because of an internal error.\n\n{info}",
            BuildInfo::current().label()
        );
        if ROLL_BACK_ON_PANIC.swap(false, Ordering::Relaxed) && updater::roll_back() {
            text.push_str(&format!("\n\n{ROLLED_BACK}"));
        }
        let log = settings::config_path().map(|path| path.with_file_name("crash.log"));
        if let Some(log) = &log {
            if let Some(folder) = log.parent() {
                let _ = fs::create_dir_all(folder);
            }
            if fs::write(log, &text).is_ok() {
                text.push_str(&format!("\n\nThis report was saved to {}.", log.display()));
            }
        }
        if QUIET.load(Ordering::Relaxed) {
            return;
        }
        let text = HSTRING::from(text);
        // On its own thread: a message box on this one would run the window procedures again,
        // in the middle of the panic.
        let _ = thread::spawn(move || unsafe {
            MessageBoxW(
                None,
                &text,
                w!("Grouply"),
                MB_ICONERROR | MB_OK | MB_SETFOREGROUND,
            )
        })
        .join();
    }));
}

fn load_settings() -> settings::Loaded {
    match settings::config_path() {
        Some(path) => settings::load_or_create(&path),
        None => settings::Loaded::default(),
    }
}

fn notify(text: &str) {
    UPDATE_OFFERED.set(false);
    TRAY.with_borrow(|tray| {
        if let Some(tray) = tray {
            tray.notify("Grouply settings", text);
        }
    });
}

fn notify_warnings(warnings: &[String]) {
    if !warnings.is_empty() {
        notify(&warnings.join("\n"));
    }
}

const HOTKEY_TAKEN: &str = "Another app already uses Win+` (the key below Esc), so it won't switch tabs. Close that app and reload the settings, or turn the shortcut off in Settings.";

/// The key below Esc: ` on a US keyboard, and a different character on most others. Found by
/// position, because the virtual key that is ` in the US sits elsewhere on other layouts.
fn cycle_key() -> u32 {
    const BELOW_ESC_SCAN_CODE: u32 = 0x29;
    let key = unsafe { MapVirtualKeyW(BELOW_ESC_SCAN_CODE, MAPVK_VSC_TO_VK) };
    // Only a punctuation key will do. On a Japanese keyboard, for one, that position switches
    // the input method.
    if (u32::from(VK_OEM_1.0)..=u32::from(VK_OEM_102.0)).contains(&key) {
        key
    } else {
        u32::from(VK_OEM_3.0)
    }
}

/// Registers or releases the tab-cycling hotkeys, e.g. after a settings reload. Returns false
/// when they are wanted but another app owns one of them.
fn register_hotkeys(controller: HWND, enabled: bool) -> bool {
    unsafe {
        let _ = UnregisterHotKey(Some(controller), HOTKEY_NEXT);
        let _ = UnregisterHotKey(Some(controller), HOTKEY_PREV);
        if !enabled {
            return true;
        }
        let key = cycle_key();
        let next = RegisterHotKey(Some(controller), HOTKEY_NEXT, MOD_WIN | MOD_NOREPEAT, key);
        let previous = RegisterHotKey(
            Some(controller),
            HOTKEY_PREV,
            MOD_WIN | MOD_SHIFT | MOD_NOREPEAT,
            key,
        );
        next.is_ok() && previous.is_ok()
    }
}

/// Starts or stops the top-edge poll. Started, it stops itself while there is no group.
fn configure_hover_timer(controller: HWND, on: bool) {
    unsafe {
        if on {
            let _ = SetTimer(Some(controller), app::TIMER_HOVER, app::HOVER_POLL_MS, None);
        } else {
            let _ = KillTimer(Some(controller), app::TIMER_HOVER);
        }
    }
}

/// Keeps the hook for moved windows on exactly while there is a group to hold together.
fn follow_groups() {
    if let Some(grouped) = with_app(|app| app.has_groups()) {
        hooks::watch_members(grouped);
    }
}

/// Tries the tray icon again after Explorer didn't take it, until it shows or the tries run out.
fn retry_tray(controller: HWND) {
    let shown = TRAY.with_borrow_mut(|tray| tray.as_mut().is_some_and(Tray::show));
    let left = TRAY_RETRIES_LEFT.get().saturating_sub(1);
    TRAY_RETRIES_LEFT.set(left);
    if shown || left == 0 {
        let _ = unsafe { KillTimer(Some(controller), TIMER_TRAY) };
    }
    if shown {
        notify_warnings(&HELD_WARNINGS.take());
    }
}

fn open_settings() {
    let Some(path) = settings::config_path() else {
        return;
    };
    if !path.exists() {
        let _ = Settings::default().save(&path);
    }
    if let Err(error) = std::process::Command::new("notepad.exe").arg(&path).spawn() {
        notify(&format!("couldn't open {}: {error}", path.display()));
    }
}

fn reload_settings(controller: HWND) {
    // Unlike startup, a missing or unreadable file is reported and the running settings stay.
    // Falling back to the defaults here would have the next change in the settings window write
    // them over a file that was only locked for a moment, or saved in a way Grouply can't read.
    let Some(path) = settings::config_path() else {
        return;
    };
    let loaded = match settings::load(&path) {
        Ok(loaded) => loaded,
        Err(error) => {
            notify(&format!(
                "couldn't read {}: {error}. Nothing was changed.",
                path.display()
            ));
            return;
        }
    };
    // Hand edits win over unsaved changes from the window.
    SAVE_PENDING.set(false);
    settings_window::reload(&loaded.settings);
    apply_settings(controller, loaded.settings, true);
    notify_warnings(&loaded.warnings);
}

/// Applies settings to the running app: its bars, the hotkeys and the top-edge poll.
/// `retry_hotkeys` registers the hotkeys again even when that setting is unchanged, because the
/// app that held the key at the last attempt may have gone since.
fn apply_settings(controller: HWND, settings: Settings, retry_hotkeys: bool) {
    let previous = with_app(|app| app.settings().cycle_hotkeys);
    if (retry_hotkeys || previous != Some(settings.cycle_hotkeys))
        && !register_hotkeys(controller, settings.cycle_hotkeys)
    {
        notify(HOTKEY_TAKEN);
    }
    configure_hover_timer(controller, settings.maximized != MaximizedBar::Always);
    with_app(|app| app.apply_settings(settings));
}

fn open_settings_window(controller: HWND) {
    let Some(settings) = with_app(|app| app.settings().clone()) else {
        return;
    };
    let Ok(module) = (unsafe { GetModuleHandleW(None) }) else {
        return;
    };
    settings_window::open(module.into(), controller, settings);
}

fn on_settings_window(controller: HWND, request: usize) {
    match request {
        settings_window::CHANGED => {
            if let Some(settings) = settings_window::settings() {
                apply_settings(controller, settings, false);
                SAVE_PENDING.set(true);
                let _ = unsafe { SetTimer(Some(controller), TIMER_SAVE, SAVE_DELAY_MS, None) };
            }
        }
        settings_window::OPEN_FILE => {
            save_settings(controller);
            open_settings();
        }
        _ => save_settings(controller),
    }
}

/// Writes the app's settings if the window changed them since the last save.
fn save_settings(controller: HWND) {
    let _ = unsafe { KillTimer(Some(controller), TIMER_SAVE) };
    if !SAVE_PENDING.replace(false) {
        return;
    }
    let (Some(path), Some(settings)) = (
        settings::config_path(),
        with_app(|app| app.settings().clone()),
    ) else {
        return;
    };
    if let Err(error) = settings.save(&path) {
        notify(&format!("couldn't save {}: {error}", path.display()));
    }
}

fn toggle_autostart() {
    let enable = !autostart::is_enabled();
    if let Err(error) = autostart::set_enabled(enable) {
        notify(&error);
    }
    settings_window::refresh_autostart();
}

/// Starts the job `begin` hands out, if any, and shows the new state in the tray.
fn start_update(controller: HWND, begin: fn(&mut Updater) -> Option<Job>) {
    if let Some(job) = UPDATER.with_borrow_mut(begin) {
        updater::start(controller, job);
    }
    refresh_tray();
}

fn refresh_tray() {
    let tooltip = UPDATER.with_borrow(Updater::tooltip);
    TRAY.with_borrow_mut(|tray| {
        if let Some(tray) = tray.as_mut() {
            tray.set_tooltip(&tooltip);
        }
    });
}

fn menu_info() -> MenuInfo {
    UPDATER.with_borrow(|u| MenuInfo {
        version: format!("Grouply {}", u.build().label()),
        status: u.status().describe(),
        can_update: u.can_install(),
        can_check: u.can_check(),
        autostart: autostart::is_enabled(),
        settings_path: settings::config_path(),
    })
}

fn on_update_outcome(controller: HWND, outcome: Outcome) {
    match outcome {
        Outcome::Checked(result) => {
            // The network is often not up yet right after sign-in or waking. A failed check is
            // tried again soon instead of at the next six-hourly one; the timer then goes back to
            // that pace by itself.
            if result.is_err() {
                let delay = CHECK_RETRY_MS.get();
                CHECK_RETRY_MS.set(delay.saturating_mul(2).min(CHECK_INTERVAL_MS));
                let _ = unsafe { SetTimer(Some(controller), TIMER_UPDATE, delay, None) };
            } else {
                CHECK_RETRY_MS.set(FIRST_RETRY_MS);
            }
            let announce = UPDATER.with_borrow_mut(|u| u.checked(result));
            refresh_tray();
            if let Some(commits) = announce {
                let text = format!(
                    "{}. Click here to update and restart.",
                    update::behind_text(commits)
                );
                TRAY.with_borrow(|tray| {
                    if let Some(tray) = tray {
                        tray.notify("Grouply update available", &text);
                    }
                });
                UPDATE_OFFERED.set(true);
            }
        }
        Outcome::Downloaded(result) => {
            UPDATER.with_borrow_mut(Updater::download_finished);
            refresh_tray();
            let installed = result.and_then(|staged| {
                let groups = with_app(|app| app.saved_groups()).unwrap_or_default();
                updater::install(&staged, &groups)
            });
            match installed {
                // The new instance is waiting for this one to exit.
                Ok(()) => {
                    let _ = unsafe { DestroyWindow(controller) };
                }
                Err(error) => {
                    // The build may have been replaced by a newer one and its download removed.
                    // Checking again now means the next try uses the current release.
                    start_update(controller, Updater::begin_check);
                    let text = HSTRING::from(format!("Grouply couldn't update.\n\n{error}"));
                    unsafe { MessageBoxW(None, &text, w!("Grouply"), MB_ICONWARNING | MB_OK) };
                }
            }
        }
    }
}

unsafe extern "system" fn controller_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        hooks::WM_APP_EVENTS => {
            let handled = with_app(|app| {
                for event in hooks::take() {
                    app.on_event(event);
                }
            });
            if handled.is_none() {
                hooks::repost();
            }
            follow_groups();
        }
        WM_APP_TAB => {
            if let Some(cmd) = TabCommand::decode(lparam.0 as u64) {
                with_app(|app| app.on_tab_command(wparam.0 as u32, cmd));
            }
            follow_groups();
        }
        WM_TIMER if wparam.0 == app::TIMER_DRAG => {
            with_app(App::on_drag_tick);
        }
        WM_TIMER if wparam.0 == app::TIMER_HOVER => {
            with_app(App::on_hover_tick);
        }
        WM_TIMER if wparam.0 == TIMER_SAVE => save_settings(hwnd),
        WM_TIMER if wparam.0 == TIMER_TRAY => retry_tray(hwnd),
        WM_APP_SETTINGS => on_settings_window(hwnd, wparam.0),
        WM_TIMER if wparam.0 == TIMER_UPDATE => {
            unsafe { SetTimer(Some(hwnd), TIMER_UPDATE, CHECK_INTERVAL_MS, None) };
            start_update(hwnd, Updater::begin_check);
        }
        WM_APP_UPDATE => {
            for outcome in updater::take() {
                on_update_outcome(hwnd, outcome);
            }
        }
        WM_HOTKEY => {
            let forward = wparam.0 as i32 == HOTKEY_NEXT;
            with_app(|app| app.cycle(forward));
        }
        WM_APP_TRAY => {
            let event = (lparam.0 & 0xFFFF) as u32;
            if event == NIN_BALLOONUSERCLICK {
                // Warnings come from the same icon; only a click on the offer installs.
                if UPDATE_OFFERED.replace(false) {
                    start_update(hwnd, Updater::begin_install);
                }
            } else if event == WM_RBUTTONUP || event == WM_LBUTTONUP {
                // The menu runs a modal loop; the app must not be borrowed across it.
                match tray::show_menu(hwnd, &menu_info()) {
                    Some(TrayChoice::Update) => start_update(hwnd, Updater::begin_install),
                    Some(TrayChoice::CheckForUpdates) => start_update(hwnd, Updater::begin_check),
                    Some(TrayChoice::UngroupAll) => {
                        with_app(App::ungroup_all);
                        follow_groups();
                    }
                    Some(TrayChoice::OpenSettings) => open_settings_window(hwnd),
                    Some(TrayChoice::ReloadSettings) => reload_settings(hwnd),
                    Some(TrayChoice::ToggleAutostart) => toggle_autostart(),
                    Some(TrayChoice::Exit) => {
                        let _ = unsafe { DestroyWindow(hwnd) };
                    }
                    None => {}
                }
            }
        }
        WM_SETTINGCHANGE => {
            with_app(App::refresh_theme);
        }
        // Signing out or shutting down ends the process without destroying its windows.
        WM_ENDSESSION if wparam.0 != 0 => save_settings(hwnd),
        WM_DESTROY => {
            save_settings(hwnd);
            unsafe { PostQuitMessage(0) }
        }
        _ if msg != 0 && msg == TASKBAR_CREATED.get() => {
            match TRAY.with_borrow_mut(|tray| tray.as_mut().map(Tray::show)) {
                Some(true) => {
                    let _ = unsafe { KillTimer(Some(hwnd), TIMER_TRAY) };
                    notify_warnings(&HELD_WARNINGS.take());
                }
                // Explorer announced its taskbar but didn't take the icon: keep trying.
                Some(false) => {
                    TRAY_RETRIES_LEFT.set(TRAY_RETRIES);
                    let _ = unsafe { SetTimer(Some(hwnd), TIMER_TRAY, TRAY_RETRY_MS, None) };
                }
                None => {}
            }
        }
        _ if msg != 0 && msg == ACTIVATE.get() => open_settings_window(hwnd),
        _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
    LRESULT(0)
}
