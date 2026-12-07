//! Bringing a window to the front, and knowing whether it got there.
//!
//! Split out of the step that starts Open Stage Control's server, because
//! "bring the launcher to the front" turned out to be the part of it that
//! failed. Windows only lets a program hand the foreground to another
//! program's window when it is in front itself or received the last input.
//! Anything else is refused, silently, with a flash of the taskbar button for
//! all the caller gets to see. Gig Center is rarely either by the time LAUNCH
//! reaches Open Stage Control: Gig Performer is loading in front, and any mouse
//! movement since LAUNCH was pressed went to some other window. On this rig the
//! refusal does not even wear off with time — the foreground-lock timeout reads
//! 2,147,483,647 ms there, so it never expires.
//!
//! So nothing here takes a call's word for it. Every step is followed by asking
//! Windows which window is actually in front, and the next step runs only while
//! the answer is still the wrong one.
//!
//! One step is deliberately missing: the well-known trick of tapping Alt
//! before `SetForegroundWindow`. Open Stage Control's windows hide their menu
//! bar until Alt is pressed, so the tap would open the launcher's menu, and the
//! F5 that follows would go to the menu rather than to the page.

use enigo::{Button, Direction, Enigo, Mouse, Settings as EnigoSettings};
use std::fmt;
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{BOOL, HWND, POINT, RECT};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, GetAncestor, GetCursorPos, GetForegroundWindow, GetSystemMetrics,
    GetTitleBarInfo, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    SetCursorPos, SetForegroundWindow, SetWindowPos, ShowWindow, WindowFromPoint, GA_ROOT,
    HWND_NOTOPMOST, HWND_TOPMOST, SM_CXFRAME, SM_CXPADDEDBORDER, SM_CYCAPTION, SM_CYFRAME,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_RESTORE, TITLEBARINFO,
};

/// How long to keep asking whether a window made it to the front. Activation
/// is not always finished by the time the call that asked for it returns.
const SETTLE: Duration = Duration::from_millis(500);

/// How often to ask, within [`SETTLE`].
const SETTLE_POLL: Duration = Duration::from_millis(50);

/// The title bar's own state bits in `TITLEBARINFO`, as oleacc.h numbers them.
/// Not worth turning on the `windows` crate's Accessibility feature for two
/// constants.
const STATE_SYSTEM_INVISIBLE: u32 = 0x0000_8000;
const STATE_SYSTEM_OFFSCREEN: u32 = 0x0001_0000;

/// Which step got the window to the front.
///
/// For the console line: on the rig, which one it took says a good deal about
/// what was in front instead. Needing the title-bar click, for one, means
/// something held the foreground against every call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Raised {
    /// It was in front already; nothing was done.
    AlreadyInFront,
    /// A plain `SetForegroundWindow` was allowed.
    SetForeground,
    /// Allowed once this thread's input was attached to the window in front.
    AttachedInput,
    /// Every call was refused, so its title bar was clicked.
    TitleBarClick,
}

impl fmt::Display for Raised {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Raised::AlreadyInFront => "it already was",
            Raised::SetForeground => "Windows allowed it",
            Raised::AttachedInput => "allowed on behalf of the window in front",
            Raised::TitleBarClick => "its title bar was clicked",
        })
    }
}

/// Bring a window to the front and make sure it got there.
///
/// Tries each way in turn, the least visible first, and stops at the first one
/// Windows confirms. `Err` says what is in front instead, for the console: an
/// app that kept the focus and a dialog nobody has answered look exactly alike
/// from here otherwise.
pub fn bring_to_front(hwnd: HWND) -> Result<Raised, String> {
    if is_in_front(hwnd) {
        return Ok(Raised::AlreadyInFront);
    }

    unsafe {
        // Only when minimized. SW_RESTORE on a maximized window un-maximizes
        // it, which is no part of bringing it forward.
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
    }
    if comes_to_front(hwnd) {
        return Ok(Raised::SetForeground);
    }

    with_input_attached_to_front(|| unsafe {
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
    });
    if comes_to_front(hwnd) {
        return Ok(Raised::AttachedInput);
    }

    if click_title_bar(hwnd) {
        return Ok(Raised::TitleBarClick);
    }

    Err(what_is_in_front())
}

/// Whether `hwnd` is the window in front right now.
pub fn is_in_front(hwnd: HWND) -> bool {
    unsafe { GetForegroundWindow() == hwnd }
}

/// Wait up to [`SETTLE`] for `hwnd` to be the window in front.
fn comes_to_front(hwnd: HWND) -> bool {
    let start = Instant::now();
    loop {
        if is_in_front(hwnd) {
            return true;
        }
        if start.elapsed() >= SETTLE {
            return false;
        }
        thread::sleep(SETTLE_POLL);
    }
}

/// Run `act` with this thread's input attached to the thread of the window in
/// front, then detach it again whatever happened.
///
/// Attached, a `SetForegroundWindow` from here counts as though the window in
/// front had asked for it, and that is the one caller Windows never refuses.
/// Attached only for the length of the call: two threads sharing input state
/// for longer is how one hung window takes another program's keyboard down
/// with it.
fn with_input_attached_to_front(act: impl FnOnce()) {
    unsafe {
        let front = GetForegroundWindow();
        let me = GetCurrentThreadId();
        let front_thread = if front.0.is_null() {
            0
        } else {
            GetWindowThreadProcessId(front, None)
        };

        let attached = front_thread != 0
            && front_thread != me
            && AttachThreadInput(me, front_thread, BOOL::from(true)).as_bool();

        act();

        if attached {
            let _ = AttachThreadInput(me, front_thread, BOOL::from(false));
        }
    }
}

/// Click the window's title bar, the way a hand would, and wait for it to come
/// to the front.
///
/// The last resort, because it is the only step here that shows — the cursor
/// jumps to the launcher and back — but also the only one no foreground lock
/// refuses: Windows activates whatever is clicked. It is how the launcher used
/// to come forward, before F5 replaced the click on its Start button.
///
/// The window is raised first without being activated, since z-order is not
/// something the foreground lock guards, so that the click lands on it rather
/// than on whatever covered it. And the click only happens once Windows
/// confirms that the point belongs to the window: landing anywhere else, it
/// would do something nobody asked for.
fn click_title_bar(hwnd: HWND) -> bool {
    let Some((x, y)) = title_bar_target(hwnd) else {
        return false;
    };

    unsafe {
        let raise_only = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        let _ = SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, raise_only);
        let _ = SetWindowPos(hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, raise_only);

        if GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) != hwnd {
            return false;
        }

        let mut was = POINT::default();
        let had_cursor = GetCursorPos(&mut was).is_ok();
        if SetCursorPos(x, y).is_err() {
            return false;
        }

        let clicked = Enigo::new(&EnigoSettings::default())
            .map(|mut enigo| enigo.button(Button::Left, Direction::Click).is_ok())
            .unwrap_or(false);

        // The cursor goes back only once the click has been taken. The click
        // carries no position of its own, so it lands wherever the cursor is
        // when Windows gets round to it — and moving the cursor first would
        // send it back to wherever the performer left it.
        let raised = clicked && comes_to_front(hwnd);

        if had_cursor {
            let _ = SetCursorPos(was.x, was.y);
        }
        raised
    }
}

/// Where on the screen to click the window's title bar, if it has one that can
/// be clicked.
fn title_bar_target(hwnd: HWND) -> Option<(i32, i32)> {
    unsafe {
        let mut info = TITLEBARINFO {
            cbSize: std::mem::size_of::<TITLEBARINFO>() as u32,
            ..Default::default()
        };
        if GetTitleBarInfo(hwnd, &mut info).is_ok()
            && info.rgstate[0] & (STATE_SYSTEM_INVISIBLE | STATE_SYSTEM_OFFSCREEN) == 0
        {
            if let Some(point) = title_bar_point(info.rcTitleBar) {
                return Some(point);
            }
        }

        // Worked out from the frame instead, which is where a resizable
        // window's title bar sits: inside the resize border, one caption high.
        let mut outer = RECT::default();
        GetWindowRect(hwnd, &mut outer).ok()?;
        let border_x = GetSystemMetrics(SM_CXFRAME) + GetSystemMetrics(SM_CXPADDEDBORDER);
        let border_y = GetSystemMetrics(SM_CYFRAME) + GetSystemMetrics(SM_CXPADDEDBORDER);
        title_bar_point(RECT {
            left: outer.left + border_x,
            top: outer.top + border_y,
            right: outer.right - border_x,
            bottom: outer.top + border_y + GetSystemMetrics(SM_CYCAPTION),
        })
    }
}

/// The point to click on a title bar: a third of the way across, half way
/// down. `None` for a bar with no area to click.
///
/// A third, because the right-hand end carries the minimize, maximize and
/// close buttons, and `TITLEBARINFO` counts those as part of the bar. At any
/// width a window is usable at, a third of the way along is plain title bar.
fn title_bar_point(bar: RECT) -> Option<(i32, i32)> {
    let width = bar.right - bar.left;
    let height = bar.bottom - bar.top;
    if width <= 0 || height <= 0 {
        return None;
    }
    Some((bar.left + width / 3, bar.top + height / 2))
}

/// What is in front instead, for the console: its title in quotes, or what
/// kind of nothing it is.
fn what_is_in_front() -> String {
    unsafe {
        let front = GetForegroundWindow();
        if front.0.is_null() {
            return "no window".to_string();
        }
        let mut title = [0u16; 512];
        let len = GetWindowTextW(front, &mut title);
        if len > 0 {
            format!("\"{}\"", String::from_utf16_lossy(&title[..len as usize]))
        } else {
            "an untitled window".to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Windows 11 draws its three caption buttons 46px wide each at 100%
    /// scaling, and 69px at 150%, which is common on 15-inch laptops. The wider
    /// of the two is what the click has to stay clear of.
    const CAPTION_BUTTONS_AT_150_PERCENT: i32 = 3 * 69;

    fn bar(left: i32, top: i32, width: i32, height: i32) -> RECT {
        RECT {
            left,
            top,
            right: left + width,
            bottom: top + height,
        }
    }

    /// Bars worth trying: Open Stage Control's own default launcher width,
    /// the launcher as this rig opens it (784px wide, its frame starting off
    /// the left edge of the screen), a full-width window, and one on a second
    /// screen to the right of the first.
    fn bars() -> [RECT; 4] {
        [
            bar(0, 0, 680, 31),
            bar(-8, 0, 784, 45),
            bar(0, 0, 1920, 31),
            bar(1920, 120, 800, 31),
        ]
    }

    #[test]
    fn the_point_is_on_the_bar() {
        for b in bars() {
            let (x, y) = title_bar_point(b).expect("a bar with area has a point");
            assert!(x > b.left && x < b.right, "{x} is off {b:?} sideways");
            assert!(y >= b.top && y < b.bottom, "{y} is off {b:?} vertically");
        }
    }

    /// A click on the caption buttons would minimize, maximize or close the
    /// launcher instead of bringing it forward.
    #[test]
    fn the_point_stays_clear_of_the_caption_buttons() {
        for b in bars() {
            let (x, _) = title_bar_point(b).expect("a bar with area has a point");
            assert!(
                x < b.right - CAPTION_BUTTONS_AT_150_PERCENT,
                "{x} lands on the caption buttons of {b:?}"
            );
        }
    }

    #[test]
    fn a_bar_with_no_area_has_no_point() {
        assert_eq!(title_bar_point(bar(0, 0, 0, 31)), None);
        assert_eq!(title_bar_point(bar(0, 0, 784, 0)), None);
        assert_eq!(
            title_bar_point(RECT {
                left: 10,
                top: 0,
                right: 5,
                bottom: 31
            }),
            None
        );
    }
}
