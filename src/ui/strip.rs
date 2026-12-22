//! The strip window: creation, message handling, timers, tooltip and context menu.

use super::app::{App, spawn_worker};
use super::placement::{Notice as PlacementNotice, NoticeKind};
use std::cell::RefCell;
use std::sync::atomic::{AtomicIsize, Ordering};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Controls::{
    ICC_WIN95_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx, NMTTDISPINFOW, TOOLTIPS_CLASSW,
    TTDT_AUTOPOP, TTF_IDISHWND, TTF_SUBCLASS, TTM_ADDTOOLW, TTM_SETDELAYTIME, TTM_SETMAXTIPWIDTH,
    TTN_GETDISPINFOW, TTS_ALWAYSTIP, TTS_NOPREFIX, TTTOOLINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CS_DBLCLKS, CW_USEDEFAULT, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DeregisterShellHookWindow, DestroyMenu, DestroyWindow, DispatchMessageW,
    EVENT_SYSTEM_FOREGROUND, GetCursorPos, GetMessageW, HSHELL_WINDOWCREATED,
    HSHELL_WINDOWDESTROYED, HWND_TOPMOST, IDC_ARROW, IDYES, KillTimer, LoadCursorW, MB_DEFBUTTON2,
    MB_ICONQUESTION, MB_SETFOREGROUND, MB_YESNO, MF_CHECKED, MF_SEPARATOR, MF_STRING, MSG,
    MessageBoxW, PBT_APMRESUMEAUTOMATIC, PostMessageW, PostQuitMessage, RegisterClassExW,
    RegisterShellHookWindow, RegisterWindowMessageW, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SendMessageW, SetForegroundWindow, SetMenuDefaultItem, SetTimer,
    SetWindowPos, ShowWindow, TPM_BOTTOMALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu,
    TranslateMessage, WINEVENT_OUTOFCONTEXT, WM_APP, WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED,
    WM_LBUTTONDBLCLK, WM_NOTIFY, WM_POWERBROADCAST, WM_RBUTTONUP, WM_SETTINGCHANGE, WM_TIMER,
    WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{PCWSTR, PWSTR, w};

pub const WM_APP_LIMITS: u32 = WM_APP + 1;
pub const WM_APP_REASSERT: u32 = WM_APP + 2;
/// Sent by a second launch of the exe: the running instance opens Settings.
pub const WM_APP_OPEN_SETTINGS: u32 = WM_APP + 3;

const TIMER_HW: usize = 1;
const TIMER_TOPMOST: usize = 2;
const TIMER_DISKS: usize = 3;
/// One-shot: refresh limits right after a known reset.
const TIMER_RESET: usize = 4;
/// One-shot: read the app buttons' edge once more after they may have moved (#10).
const TIMER_APPS_REREAD: usize = 5;
const TOPMOST_MS: u32 = 2000;
const STRIP_TIMERS: [usize; 5] = [
    TIMER_HW,
    TIMER_TOPMOST,
    TIMER_DISKS,
    TIMER_RESET,
    TIMER_APPS_REREAD,
];
/// Explorer adds and animates a button shortly after its window appears or activates.
const APPS_REREAD_MS: u32 = 1000;
const DISKS_MS: u32 = 30_000;

use super::menu::{
    CMD_AUTOSTART, CMD_COPY, CMD_EXIT, CMD_REFRESH, CMD_SETTINGS, DEFAULT_CMD, Entry,
};

mod notifications;

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static TIP_TEXT: RefCell<Vec<u16>> = const { RefCell::new(Vec::new()) };
}

static STRIP: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_CREATED: AtomicIsize = AtomicIsize::new(0);
/// The shell hook message (`RegisterShellHookWindow`): app windows created and destroyed,
/// including ones launched in the background, which never take the foreground.
static SHELL_HOOK: AtomicIsize = AtomicIsize::new(0);

/// Whether a shell hook event can add or remove a taskbar button.
fn shell_event_moves_apps(code: usize) -> bool {
    code == HSHELL_WINDOWCREATED as usize || code == HSHELL_WINDOWDESTROYED as usize
}

/// Runs `f` on the app unless it is already borrowed (re-entrant message during a modal loop).
pub fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|cell| cell.try_borrow_mut().ok()?.as_mut().map(f))
}

pub fn show(hwnd: HWND, app: &mut App) {
    if !app.shown {
        // SAFETY: hwnd is our live window.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        app.shown = true;
    }
    reassert_topmost(hwnd);
}

pub fn hide(hwnd: HWND, app: &mut App) {
    if app.shown {
        // SAFETY: hwnd is our live window.
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        app.shown = false;
    }
    app.invalidate_frame();
}

thread_local! {
    static MENU_OPEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Marks the right-click menu as open. Renders keep running during its modal loop, and raising
/// the strip then would put it on top of its own menu.
struct MenuOpen;

impl MenuOpen {
    fn begin() -> Self {
        MENU_OPEN.with(|m| m.set(true));
        Self
    }
}

impl Drop for MenuOpen {
    fn drop(&mut self) {
        MENU_OPEN.with(|m| m.set(false));
    }
}

/// Whether the strip may move itself to the top of the topmost band right now.
fn may_raise() -> bool {
    !MENU_OPEN.with(|m| m.get())
}

fn reassert_topmost(hwnd: HWND) {
    if !may_raise() {
        return;
    }
    // SAFETY: hwnd is our live window.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

fn render(hwnd: HWND) {
    let Some((need_icons, need_apps, with_edges)) =
        with_app(|app| (app.needs_icons(), app.needs_apps_edge(), app.needs_edges()))
    else {
        return;
    };
    render_once(hwnd, need_icons, need_apps, with_edges);
    // The left side just ran out of room: the first pass left the decision to this one,
    // which reads the right side (`placement::needs_second_pass`).
    if !with_edges && with_app(|app| app.needs_edges()) == Some(true) {
        let need_apps = with_app(|app| app.needs_apps_edge()).unwrap_or(false);
        render_once(hwnd, false, need_apps, true);
    }
}

fn render_once(hwnd: HWND, need_icons: bool, need_apps: bool, with_edges: bool) {
    let info = super::taskbar::query(need_icons, need_apps, with_edges);
    // The app edge is looked up only together with the other edges.
    let looked_up_apps = need_apps && with_edges;
    with_app(|app| app.render(hwnd, info, need_icons, looked_up_apps, with_edges));
}

/// What to do with the pending placement notice right now.
#[derive(Debug, PartialEq, Eq)]
enum NoticeStep {
    /// Nothing pending, or it cannot be delivered yet: it stays pending.
    Wait,
    Balloon(NoticeKind),
    /// Hidden at startup: the balloon and Settings, where fewer items can be chosen.
    BalloonAndSettings(NoticeKind),
}

/// `pending` is the watch's pending notice; `can_deliver` says the menu is closed, CCT is
/// not closing, the shell accepts notifications and no fullscreen app covers the taskbar's
/// monitor.
fn notice_step(pending: Option<PlacementNotice>, can_deliver: bool) -> NoticeStep {
    match pending {
        Some(_) if !can_deliver => NoticeStep::Wait,
        Some(n) if n.open_settings => NoticeStep::BalloonAndSettings(n.kind),
        Some(n) => NoticeStep::Balloon(n.kind),
        None => NoticeStep::Wait,
    }
}

/// Tells the user once per settled state that the strip moved to the other side or could
/// not fit (#10), only while that state is still settled. Settings opens by itself only when
/// the notice asks for it; clicking the balloon opens it too.
fn deliver_placement_notice(hwnd: HWND) {
    let pending = with_app(|app| app.pending_placement_notice()).flatten();
    let can_deliver =
        pending.is_some() && may_raise() && notifications::placement_deliverable(hwnd);
    let (kind, open_settings) = match notice_step(pending, can_deliver) {
        NoticeStep::Wait => return,
        NoticeStep::Balloon(kind) => (kind, false),
        NoticeStep::BalloonAndSettings(kind) => (kind, true),
    };
    with_app(|app| app.placement_notice_sent());
    notifications::send_placement(hwnd, kind);
    if open_settings {
        super::settings::open(hwnd);
    }
}

/// Asks for fresh taskbar lookups: the icons, the app buttons (without back-off) and their
/// UI Automation container, which can be stale after Explorer or the display changed.
fn invalidate_lookups(app: &mut App) {
    app.invalidate_icons();
    app.reset_apps_edge();
    super::taskbar::invalidate_edges();
}

/// Reads the app buttons' edge once more in a second: Explorer adds and animates a button
/// after its window appears or activates. Re-arming replaces the pending timer.
fn schedule_apps_reread(hwnd: HWND) {
    // SAFETY: the timer belongs to this window.
    unsafe { SetTimer(Some(hwnd), TIMER_APPS_REREAD, APPS_REREAD_MS, None) };
}

fn set_hw_timer(hwnd: HWND, secs: u32) {
    // SAFETY: hwnd is our live window; re-setting an id replaces the timer.
    unsafe { SetTimer(Some(hwnd), TIMER_HW, secs * 1000, None) };
}

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn show_menu(hwnd: HWND) {
    let Some((lang, autostart, claude_on)) = with_app(|app| {
        (
            app.lang,
            crate::autostart::is_enabled(),
            app.cfg.claude_enabled,
        )
    }) else {
        return;
    };
    let accounts = claude_on
        .then(|| super::switcher_ui::current_menu(lang))
        .flatten();
    // SAFETY: menu is created, tracked and destroyed here; the app is not borrowed meanwhile.
    let cmd = unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        for entry in super::menu::entries(lang, autostart, accounts.is_some()) {
            match entry {
                Entry::Command { id, text, checked } => {
                    let text = wide_z(&text);
                    let flags = if checked {
                        MF_STRING | MF_CHECKED
                    } else {
                        MF_STRING
                    };
                    let _ = AppendMenuW(menu, flags, id, PCWSTR(text.as_ptr()));
                }
                Entry::Accounts => {
                    if let Some(model) = &accounts {
                        super::switcher_ui::append_submenu(menu, model, lang);
                    }
                }
                Entry::Separator => {
                    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                }
            }
        }
        // Bold, like the double-click on the strip (#48).
        let _ = SetMenuDefaultItem(menu, DEFAULT_CMD as u32, 0);
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // Required so the menu closes when clicking elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let menu_open = MenuOpen::begin();
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            None,
            hwnd,
            None,
        );
        drop(menu_open);
        let _ = DestroyMenu(menu);
        cmd.0 as usize
    };
    match cmd {
        CMD_SETTINGS => super::settings::open(hwnd),
        CMD_REFRESH => {
            with_app(|app| app.control.wake());
        }
        CMD_COPY => {
            if let Some(text) = with_app(|app| app.tooltip()) {
                let _ = super::clipboard::set_text(hwnd, &text);
            }
        }
        CMD_AUTOSTART => {
            let _ = if autostart {
                crate::autostart::disable()
            } else {
                crate::autostart::enable()
            };
        }
        CMD_EXIT => {
            // SAFETY: hwnd is our live window.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
        0 => {}
        other => {
            let seen = with_app(|app| super::switcher_ui::snapshot(&app.claude)).flatten();
            super::switcher_ui::handle_command(hwnd, other, lang, seen);
            // Saving or removing an account can change the live account's label.
            with_app(|app| app.refresh_claude_label());
            render(hwnd);
        }
    }
}

/// (Re)arms the one-shot refresh after the next known reset, or cancels it when none is due
/// before the regular refresh. Re-arming replaces the pending timer, so each reset costs at
/// most one extra request.
fn arm_reset_timer(hwnd: HWND) {
    let delay = with_app(|app| app.reset_refresh_delay()).flatten();
    // SAFETY: the timer belongs to this window.
    unsafe {
        match delay {
            Some(secs) => {
                SetTimer(Some(hwnd), TIMER_RESET, secs * 1000, None);
            }
            None => {
                let _ = KillTimer(Some(hwnd), TIMER_RESET);
            }
        }
    }
}

/// Called by the settings window after the user applies changes.
pub fn config_applied(hwnd: HWND, cfg: crate::config::Config) {
    let secs = cfg.hw_interval_secs;
    with_app(|app| app.apply_config(cfg));
    notifications::cancel(hwnd);
    set_hw_timer(hwnd, secs.clamp(1, 5));
    render(hwnd);
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if let Some(result) = notifications::handle(hwnd, msg, wparam, lparam) {
        return result;
    }
    let taskbar_created = TASKBAR_CREATED.load(Ordering::Relaxed) as u32;
    let shell_hook = SHELL_HOOK.load(Ordering::Relaxed) as u32;
    match msg {
        WM_TIMER => {
            match wparam.0 {
                TIMER_HW => {
                    with_app(|app| app.sample_hw());
                    // Picks up results whose notification arrived while the app was busy.
                    notifications::drain(hwnd);
                }
                TIMER_TOPMOST => {
                    with_app(|app| app.tick_icons());
                }
                TIMER_DISKS => {
                    with_app(|app| app.refresh_instances());
                }
                TIMER_RESET => {
                    // SAFETY: the timer belongs to this window.
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER_RESET);
                    }
                    with_app(|app| app.control.wake());
                }
                TIMER_APPS_REREAD => {
                    // SAFETY: the timer belongs to this window.
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER_APPS_REREAD);
                    }
                    with_app(|app| app.invalidate_apps_edge());
                }
                _ => {}
            }
            render(hwnd);
            if wparam.0 == TIMER_HW {
                deliver_placement_notice(hwnd);
            }
            LRESULT(0)
        }
        WM_APP_LIMITS => {
            notifications::drain(hwnd);
            arm_reset_timer(hwnd);
            render(hwnd);
            deliver_placement_notice(hwnd);
            LRESULT(0)
        }
        WM_APP_REASSERT => {
            // Foreground changes coincide with apps opening/closing, which shifts the icons.
            // Only the cheap dirty mark: the UI Automation container stays cached.
            with_app(|app| app.invalidate_icons());
            schedule_apps_reread(hwnd);
            render(hwnd);
            LRESULT(0)
        }
        WM_APP_OPEN_SETTINGS => {
            super::settings::open(hwnd);
            LRESULT(0)
        }
        super::protocol::WM_APP_PROTOCOL => {
            render(hwnd);
            LRESULT(0)
        }
        super::switcher_ui::WM_APP_SWITCHED => {
            let lang = with_app(|app| app.lang).unwrap_or(crate::i18n::Lang::En);
            if super::switcher_ui::on_switched(lparam, lang) {
                // Show the new account's limits and label right away (#48, #74).
                with_app(|app| {
                    app.refresh_claude_label();
                    app.control.account_changed(crate::model::Kind::Claude);
                });
                render(hwnd);
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            with_app(|app| {
                invalidate_lookups(app);
                app.invalidate_frame();
            });
            schedule_apps_reread(hwnd);
            render(hwnd);
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            with_app(|app| {
                app.theme_changed();
                invalidate_lookups(app);
            });
            schedule_apps_reread(hwnd);
            render(hwnd);
            LRESULT(0)
        }
        WM_POWERBROADCAST if wparam.0 == PBT_APMRESUMEAUTOMATIC as usize => {
            // After sleep the cached limits are old: fetch right away.
            with_app(|app| app.control.wake());
            render(hwnd);
            LRESULT(1)
        }
        WM_RBUTTONUP => {
            show_menu(hwnd);
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            // Same as Refresh now; a single left click still does nothing.
            with_app(|app| app.control.wake());
            LRESULT(0)
        }
        WM_NOTIFY => {
            // SAFETY: WM_NOTIFY's lparam points to an NMHDR-prefixed struct.
            let hdr = unsafe { &*(lparam.0 as *const windows::Win32::UI::Controls::NMHDR) };
            if hdr.code == TTN_GETDISPINFOW {
                let text = with_app(|app| app.tooltip()).unwrap_or_default();
                TIP_TEXT.with(|tip| {
                    let mut tip = tip.borrow_mut();
                    *tip = wide_z(&text);
                    // SAFETY: lparam is an NMTTDISPINFOW for TTN_GETDISPINFOW; the buffer lives
                    // in a thread-local until the next notification.
                    unsafe {
                        let info = &mut *(lparam.0 as *mut NMTTDISPINFOW);
                        info.lpszText = PWSTR(tip.as_mut_ptr());
                    }
                });
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            with_app(|app| app.control.stop());
            // SAFETY: timers and the shell hook registration belong to this window.
            unsafe {
                for id in STRIP_TIMERS {
                    let _ = KillTimer(Some(hwnd), id);
                }
                let _ = DeregisterShellHookWindow(hwnd);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ if taskbar_created != 0 && msg == taskbar_created => {
            notifications::cancel(hwnd);
            with_app(|app| {
                invalidate_lookups(app);
                app.invalidate_frame();
                app.restart_placement();
            });
            schedule_apps_reread(hwnd);
            render(hwnd);
            LRESULT(0)
        }
        _ if shell_hook != 0 && msg == shell_hook => {
            // Background launches never take the foreground: re-read the app edge only.
            if shell_event_moves_apps(wparam.0) {
                with_app(|app| app.invalidate_apps_edge());
                schedule_apps_reread(hwnd);
                render(hwnd);
            }
            LRESULT(0)
        }
        // SAFETY: default handling for everything else.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

extern "system" fn on_foreground(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    let strip = STRIP.load(Ordering::Relaxed);
    if strip != 0 {
        // SAFETY: posting to our own window; failure is harmless.
        unsafe {
            let _ = PostMessageW(
                Some(HWND(strip as _)),
                WM_APP_REASSERT,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

fn create_tooltip(hwnd: HWND) {
    // SAFETY: standard tooltip setup on our window.
    unsafe {
        let Ok(tip) = CreateWindowExW(
            WS_EX_TOPMOST,
            TOOLTIPS_CLASSW,
            PCWSTR::null(),
            WS_POPUP
                | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(
                    TTS_NOPREFIX | TTS_ALWAYSTIP,
                ),
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            Some(hwnd),
            None,
            None,
            None,
        ) else {
            return;
        };
        let ti = TTTOOLINFOW {
            cbSize: size_of::<TTTOOLINFOW>() as u32,
            uFlags: TTF_IDISHWND | TTF_SUBCLASS,
            hwnd,
            uId: hwnd.0 as usize,
            // LPSTR_TEXTCALLBACKW: ask for text via TTN_GETDISPINFOW.
            lpszText: PWSTR(-1isize as *mut u16),
            ..Default::default()
        };
        SendMessageW(
            tip,
            TTM_ADDTOOLW,
            None,
            Some(LPARAM(&ti as *const _ as isize)),
        );
        SendMessageW(tip, TTM_SETMAXTIPWIDTH, None, Some(LPARAM(420)));
        SendMessageW(
            tip,
            TTM_SETDELAYTIME,
            Some(WPARAM(TTDT_AUTOPOP as usize)),
            Some(LPARAM(30_000)),
        );
    }
}

/// Creates the window, starts timers and the worker, and runs the message loop.
pub fn run(app: App) -> i32 {
    // SAFETY: standard Win32 window bootstrap on the UI thread.
    unsafe {
        let icc = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_WIN95_CLASSES,
        };
        let _ = InitCommonControlsEx(&icc);
        let Ok(instance) = GetModuleHandleW(None) else {
            return 1;
        };
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            // Windows sends WM_LBUTTONDBLCLK only to classes with CS_DBLCLKS.
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("WidgetUsageStrip"),
            ..Default::default()
        };
        if RegisterClassExW(&class) == 0 {
            return 1;
        }
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_NOACTIVATE,
            w!("WidgetUsageStrip"),
            w!("CCT"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(instance.into()),
            None,
        ) else {
            return 1;
        };
        STRIP.store(hwnd.0 as isize, Ordering::Relaxed);
        TASKBAR_CREATED.store(
            RegisterWindowMessageW(w!("TaskbarCreated")) as isize,
            Ordering::Relaxed,
        );
        if RegisterShellHookWindow(hwnd).as_bool() {
            SHELL_HOOK.store(
                RegisterWindowMessageW(w!("SHELLHOOK")) as isize,
                Ordering::Relaxed,
            );
        }
        let hw_secs = app.cfg.hw_interval_secs;
        let control = app.control.clone();
        APP.with(|cell| *cell.borrow_mut() = Some(app));
        create_tooltip(hwnd);
        with_app(|app| app.sample_hw());
        set_hw_timer(hwnd, hw_secs);
        SetTimer(Some(hwnd), TIMER_TOPMOST, TOPMOST_MS, None);
        SetTimer(Some(hwnd), TIMER_DISKS, DISKS_MS, None);
        let hook = SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(on_foreground),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        );
        let inbox = spawn_worker(hwnd, control);
        with_app(|app| app.set_inbox(inbox));
        render(hwnd);
        // A side without room falls back to the other one; if neither has room, Settings
        // opens with the placement notice once that settles (after the grace period, from
        // the hardware timer).
        deliver_placement_notice(hwnd);
        // One-time opt-in invitation; the app is not borrowed while the modal box runs.
        if let Some((body, kinds)) = with_app(|app| app.keepalive_prompt()).flatten() {
            let body = wide_z(&body);
            let answer = MessageBoxW(
                None,
                PCWSTR(body.as_ptr()),
                w!("CCT"),
                MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_SETFOREGROUND,
            );
            with_app(|app| app.answer_keepalive_prompt(&kinds, answer == IDYES));
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if !super::settings::is_dialog_message(&msg) {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let _ = UnhookWinEvent(hook);
        APP.with(|cell| cell.borrow_mut().take());
        msg.wParam.0 as i32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_messages_never_share_an_id() {
        // The balloon callback and the switcher's result once both used WM_APP + 4, so the
        // notification handler swallowed "switch finished" and the switcher stayed busy.
        let ids = [
            WM_APP_LIMITS,
            WM_APP_REASSERT,
            WM_APP_OPEN_SETTINGS,
            notifications::CALLBACK,
            super::super::switcher_ui::WM_APP_SWITCHED,
            super::super::settings::WM_APP_UPDATE_CHECKED,
            super::super::protocol::WM_APP_PROTOCOL,
        ];
        let unique: std::collections::BTreeSet<_> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len(), "{ids:?}");
    }

    #[test]
    fn strip_timers_never_share_an_id() {
        let unique: std::collections::BTreeSet<_> = STRIP_TIMERS.iter().collect();
        assert_eq!(unique.len(), STRIP_TIMERS.len(), "{STRIP_TIMERS:?}");
        // Balloon cleanup timers use their own range.
        for id in STRIP_TIMERS {
            assert_eq!(
                crate::ui::notifications::shell::timer_icon(id),
                None,
                "{id}"
            );
        }
    }

    #[test]
    fn only_window_creation_and_destruction_move_the_apps() {
        assert!(shell_event_moves_apps(HSHELL_WINDOWCREATED as usize));
        assert!(shell_event_moves_apps(HSHELL_WINDOWDESTROYED as usize));
        // HSHELL_WINDOWACTIVATED, HSHELL_REDRAW, HSHELL_RUDEAPPACTIVATED: the foreground hook
        // already covers activation.
        for code in [4, 6, 0x8004] {
            assert!(!shell_event_moves_apps(code), "{code}");
        }
    }

    #[test]
    fn placement_notice_waits_until_it_can_be_delivered() {
        let notice = |kind, open_settings| {
            Some(PlacementNotice {
                kind,
                open_settings,
            })
        };
        assert_eq!(notice_step(None, true), NoticeStep::Wait);
        assert_eq!(notice_step(None, false), NoticeStep::Wait);
        for kind in [
            NoticeKind::MovedRight,
            NoticeKind::MovedLeft,
            NoticeKind::Hidden,
        ] {
            assert_eq!(notice_step(notice(kind, true), false), NoticeStep::Wait);
            assert_eq!(notice_step(notice(kind, false), false), NoticeStep::Wait);
            assert_eq!(
                notice_step(notice(kind, true), true),
                NoticeStep::BalloonAndSettings(kind)
            );
            assert_eq!(
                notice_step(notice(kind, false), true),
                NoticeStep::Balloon(kind)
            );
        }
    }

    #[test]
    fn strip_stays_below_its_open_menu() {
        // A render during the menu's modal loop used to raise the strip above the menu.
        assert!(may_raise());
        {
            let _menu = MenuOpen::begin();
            assert!(!may_raise());
        }
        assert!(may_raise());
    }
}
