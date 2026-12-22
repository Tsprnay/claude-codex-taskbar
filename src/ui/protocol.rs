//! Taskbar Widgets protocol (<https://github.com/Tsprnay/taskbar-widgets-protocol>): next to
//! the tray on Windows 11, programs that support it share the free space in the order the
//! user set (`HKCU\Software\TaskbarWidgets\v1\Order`) instead of stepping around each other.
//! CCT takes part only while it looks at the right side.
//!
//! The registry is watched, and the taskbar measured while CCT leads, on a thread of its
//! own: a measure waits for Explorer through UI Automation. The thread posts
//! [`WM_APP_PROTOCOL`] to the strip when the strip's spot changes.

use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use taskbar_widgets::{Measure, Place, Taskbar, Widget};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

pub const WM_APP_PROTOCOL: u32 = WM_APP + 7;

const ID: &str = "chiarorosa.claude-codex-taskbar";
/// Longest wait without a registry change: the tray moves without telling anyone.
const TICK: Duration = Duration::from_secs(1);
/// How often the leader measures the free space (the protocol's SPEC.md, section 7).
const MEASURE: Duration = Duration::from_secs(5);

/// Where the protocol puts the strip on the main taskbar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Spot {
    /// No spot (yet): the strip places itself as without the protocol.
    #[default]
    Unknown,
    /// Hidden by the user or squeezed out by the other widgets.
    Hidden,
    /// Screen coordinates.
    At { left: i32, right: i32 },
}

impl Spot {
    /// The width the right side may use: the spot's, or `fallback` without one.
    pub fn available(self, fallback: impl FnOnce() -> i32) -> i32 {
        match self {
            Spot::Unknown => fallback(),
            Spot::Hidden => 0,
            Spot::At { left, right } => right - left,
        }
    }
}

/// The width CCT wants and the least it can do with, in logical pixels, from the full and
/// the narrowest strip in physical ones. `None` when there is nothing to show.
pub fn widths(full: i32, least: i32, dpi: u32) -> Option<(u32, u32)> {
    if full <= 0 {
        return None;
    }
    let want = logical(full, dpi);
    Some((want, logical(least.clamp(1, full), dpi)))
}

/// Physical to logical pixels, rounded up. Between whole scales both edges of a spot are
/// rounded, so its width can come out one pixel short: one more pixel is asked for there.
fn logical(px: i32, dpi: u32) -> u32 {
    let dpi = i64::from(dpi.max(1));
    let up = (i64::from(px) * 96 + dpi - 1) / dpi;
    (up + i64::from(dpi % 96 != 0)) as u32
}

#[derive(Default)]
struct State {
    want: Option<(u32, u32)>,
    spot: Spot,
    stop: bool,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct Protocol {
    state: Arc<Mutex<State>>,
    done: Option<Receiver<()>>,
}

impl Protocol {
    pub fn start(strip: HWND) -> Protocol {
        let state = Arc::new(Mutex::new(State::default()));
        let (tx, rx) = sync_channel(1);
        let shared = state.clone();
        // HWND is not Send; the thread only posts to it.
        let host = strip.0 as isize;
        let thread = std::thread::Builder::new()
            .name("taskbar-widgets".into())
            .spawn(move || run(&shared, host, tx));
        Protocol {
            state,
            done: thread.is_ok().then_some(rx),
        }
    }

    /// The widths on the main taskbar, or `None` to leave it.
    pub fn want(&self, widths: Option<(u32, u32)>) {
        lock(&self.state).want = widths;
    }

    pub fn spot(&self) -> Spot {
        lock(&self.state).spot
    }
}

impl Drop for Protocol {
    fn drop(&mut self) {
        lock(&self.state).stop = true;
        // The thread may be waiting for Explorer. If it does not finish in time, the other
        // widgets find out by themselves that CCT is gone.
        if let Some(done) = &self.done {
            let _ = done.recv_timeout(Duration::from_secs(2));
        }
    }
}

fn run(state: &Mutex<State>, host: isize, done: SyncSender<()>) {
    // Unregistered, the strip keeps placing itself as before.
    let Ok(widget) = Widget::register(ID) else {
        return;
    };
    let mut given: Option<String> = None;
    let mut measured: Option<(isize, Instant, Measure)> = None;
    loop {
        let want = {
            let s = lock(state);
            if s.stop {
                break;
            }
            s.want
        };
        // The main taskbar moves when the main display changes.
        let bar = Taskbar::main().filter(|_| want.is_some());
        let monitor = bar.as_ref().map(|b| b.monitor().to_string());
        if let Some(old) = given.as_ref().filter(|old| monitor.as_ref() != Some(*old)) {
            let _ = widget.remove_monitor(old);
        }
        // Both write only what changed, so other widgets are not woken for nothing.
        if let (Some(m), Some((w, min))) = (&monitor, want) {
            let _ = widget.set_width(m, w, min);
        }
        given = monitor;

        let snapshot = widget.snapshot();
        let spot = match &bar {
            None => Spot::Unknown,
            Some(bar) => {
                let layout = snapshot.layout(bar.monitor());
                let mut tray = bar.tray_left();
                if layout.is_leader(ID) {
                    let key = bar.hwnd() as isize;
                    let due = measured
                        .as_ref()
                        .is_none_or(|(k, at, _)| *k != key || at.elapsed() >= MEASURE);
                    if due && let Some(m) = bar.measure(&snapshot) {
                        measured = Some((key, Instant::now(), m));
                    }
                    if let Some((_, _, m)) = measured.as_ref().filter(|(k, ..)| *k == key) {
                        let _ = widget.set_space(bar.monitor(), m.space, m.reserved);
                        tray = tray.or(Some(m.tray_left));
                    }
                }
                match (layout.place(ID), tray) {
                    (Place::Hidden, _) => Spot::Hidden,
                    (Place::At(slot), Some(tray)) => {
                        let r = bar.rect(tray, &slot);
                        Spot::At {
                            left: r.left,
                            right: r.right,
                        }
                    }
                    _ => Spot::Unknown,
                }
            }
        };
        let changed = {
            let mut s = lock(state);
            let changed = s.spot != spot;
            s.spot = spot;
            changed
        };
        if changed {
            // SAFETY: posting to a window that may be gone only fails.
            unsafe {
                let _ = PostMessageW(Some(HWND(host as _)), WM_APP_PROTOCOL, WPARAM(0), LPARAM(0));
            }
        }
        widget.wait(&snapshot, TICK);
    }
    drop(widget);
    let _ = done.send(());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widths_are_logical_and_rounded_up() {
        assert_eq!(widths(200, 80, 96), Some((200, 80)));
        assert_eq!(widths(250, 100, 192), Some((125, 50)));
        // 125 %: 251 px is 200.8 logical, 201 rounded up, plus the spare pixel.
        assert_eq!(widths(251, 100, 120), Some((202, 81)));
    }

    #[test]
    fn a_spot_is_never_narrower_than_asked() {
        // Each edge of a spot is rounded on its own (the protocol's SPEC.md, section 6).
        let px = |d: i64, dpi: i64| (d * dpi + 48) / 96;
        for dpi in [96u32, 120, 144, 168, 192] {
            for full in 1..400 {
                let (want, _) = widths(full, 1, dpi).unwrap();
                for offset in 0..50 {
                    let (o, w, d) = (i64::from(offset), i64::from(want), i64::from(dpi));
                    let width = px(o + w, d) - px(o, d);
                    assert!(
                        width >= i64::from(full),
                        "dpi {dpi}, {full} px, offset {offset}"
                    );
                }
            }
        }
    }

    #[test]
    fn least_stays_within_full() {
        assert_eq!(widths(100, 300, 96), Some((100, 100)));
        assert_eq!(widths(100, 0, 96), Some((100, 1)));
    }

    #[test]
    fn nothing_to_show_wants_nothing() {
        assert_eq!(widths(0, 0, 96), None);
    }

    #[test]
    fn available_width_follows_the_spot() {
        assert_eq!(Spot::Unknown.available(|| 300), 300);
        assert_eq!(Spot::Hidden.available(|| 300), 0);
        assert_eq!(
            Spot::At {
                left: 1000,
                right: 1180
            }
            .available(|| 300),
            180
        );
    }
}
