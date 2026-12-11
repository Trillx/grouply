//! System-wide window events via out-of-context WinEvent hooks.
//!
//! Out-of-context hooks need no DLL in the target process, so one native ARM64 Grouply sees
//! events from every application regardless of its architecture. The callback runs on our UI
//! thread; it only queues the event and wakes the controller, which handles it outside the hook.
//!
//! Every event the system delivers wakes this thread, wanted or not. Location changes are the
//! bulk of them (each pointer move is one), and they only matter to keep a group together, so
//! that hook is installed only while a group exists. See [`watch_members`].

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::*;

use super::win::Win;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WinEvent {
    Foreground(Win),
    MoveSizeStart(Win),
    MoveSizeEnd(Win),
    MinimizeStart(Win),
    MinimizeEnd(Win),
    Destroyed(Win),
    Hidden(Win),
    Moved(Win),
    Renamed(Win),
    /// Hidden or shown by the shell, e.g. when switching virtual desktops.
    CloakChanged(Win),
}

/// Posted to the controller window when events are waiting in the queue.
pub const WM_APP_EVENTS: u32 = WM_APP + 1;

thread_local! {
    static QUEUE: RefCell<VecDeque<WinEvent>> = const { RefCell::new(VecDeque::new()) };
    static SINK: Cell<isize> = const { Cell::new(0) };
    static POSTED: Cell<bool> = const { Cell::new(false) };
    /// The location and name hook, while a group exists.
    static MEMBERS: Cell<Option<HWINEVENTHOOK>> = const { Cell::new(None) };
}

fn hook(min: u32, max: u32) -> Option<HWINEVENTHOOK> {
    let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
    let hook = unsafe { SetWinEventHook(min, max, None, Some(callback), 0, 0, flags) };
    (!hook.is_invalid()).then_some(hook)
}

pub struct Hooks(Vec<HWINEVENTHOOK>);

impl Hooks {
    pub fn install(sink: HWND) -> windows::core::Result<Self> {
        SINK.set(sink.0 as isize);
        let ranges = [
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
            (EVENT_SYSTEM_MOVESIZESTART, EVENT_SYSTEM_MINIMIZEEND),
            // Not one range: EVENT_OBJECT_SHOW lies between these two and isn't used.
            (EVENT_OBJECT_DESTROY, EVENT_OBJECT_DESTROY),
            (EVENT_OBJECT_HIDE, EVENT_OBJECT_HIDE),
            (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
        ];
        let mut hooks = Self(Vec::with_capacity(ranges.len()));
        for (min, max) in ranges {
            // On failure the hooks made so far are removed as `hooks` drops.
            hooks
                .0
                .push(hook(min, max).ok_or_else(windows::core::Error::from_thread)?);
        }
        Ok(hooks)
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        watch_members(false);
        for &hook in &self.0 {
            let _ = unsafe { UnhookWinEvent(hook) };
        }
    }
}

/// Turns the hook for moved and renamed windows on or off. Only group members are followed, so
/// the controller keeps it on exactly while a group exists. Safe to call repeatedly.
pub fn watch_members(on: bool) {
    match (on, MEMBERS.get()) {
        (true, None) => MEMBERS.set(hook(EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_NAMECHANGE)),
        (false, Some(hook)) => {
            let _ = unsafe { UnhookWinEvent(hook) };
            MEMBERS.set(None);
        }
        _ => {}
    }
}

/// Takes every queued event. Call when `WM_APP_EVENTS` arrives.
pub fn take() -> Vec<WinEvent> {
    POSTED.set(false);
    QUEUE.with_borrow_mut(|q| q.drain(..).collect())
}

/// Re-announces queued events that could not be handled yet.
pub fn repost() {
    POSTED.set(false);
    if QUEUE.with_borrow(|q| !q.is_empty()) {
        announce();
    }
}

fn announce() {
    if POSTED.replace(true) {
        return;
    }
    let sink = HWND(SINK.get() as *mut _);
    if unsafe { PostMessageW(Some(sink), WM_APP_EVENTS, WPARAM(0), LPARAM(0)) }.is_err() {
        POSTED.set(false);
    }
}

unsafe extern "system" fn callback(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    // Only whole windows matter, not carets, cursors, scroll bars or other accessible objects.
    if hwnd.is_invalid() || id_object != OBJID_WINDOW.0 || id_child != CHILDID_SELF as i32 {
        return;
    }
    let w = Win::from(hwnd);
    let event = match event {
        EVENT_SYSTEM_FOREGROUND => WinEvent::Foreground(w),
        EVENT_SYSTEM_MOVESIZESTART => WinEvent::MoveSizeStart(w),
        EVENT_SYSTEM_MOVESIZEEND => WinEvent::MoveSizeEnd(w),
        EVENT_SYSTEM_MINIMIZESTART => WinEvent::MinimizeStart(w),
        EVENT_SYSTEM_MINIMIZEEND => WinEvent::MinimizeEnd(w),
        EVENT_OBJECT_DESTROY => WinEvent::Destroyed(w),
        EVENT_OBJECT_HIDE => WinEvent::Hidden(w),
        EVENT_OBJECT_LOCATIONCHANGE => WinEvent::Moved(w),
        EVENT_OBJECT_NAMECHANGE => WinEvent::Renamed(w),
        EVENT_OBJECT_CLOAKED | EVENT_OBJECT_UNCLOAKED => WinEvent::CloakChanged(w),
        _ => return,
    };
    let queued = QUEUE.with_borrow_mut(|q| {
        // Geometry is read when the event is handled, so one pending move per window suffices.
        if matches!(event, WinEvent::Moved(_)) && q.contains(&event) {
            return false;
        }
        q.push_back(event);
        true
    });
    if queued {
        announce();
    }
}
