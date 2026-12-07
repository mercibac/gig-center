use std::os::windows::process::CommandExt;
use std::process::Command;
use std::thread;
use std::time::Duration;
use sysinfo::System;
use windows::Win32::Foundation::{
    GetLastError, SetLastError, BOOL, ERROR_SUCCESS, ERROR_TIMEOUT, HWND, LPARAM, WIN32_ERROR,
    WPARAM,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowTextW, IsHungAppWindow, IsWindowVisible, SendMessageTimeoutW,
    SMTO_ABORTIFHUNG, WM_CLOSE,
};

/// Prevents a console window flashing up behind the shutdown command.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Gap between the last teardown step and the machine going down.
const SHUTDOWN_DELAY: Duration = Duration::from_secs(2);

/// How long Phase 2 waits for one window to deal with being asked to close.
///
/// A window that is already hung costs none of this: `SMTO_ABORTIFHUNG` skips
/// it straight away (5 ms, measured on this rig). What the wait bounds is a
/// window that is still running but has not finished closing — in practice one
/// showing a "save changes?" prompt, whose thread keeps pumping messages and so
/// never counts as hung.
///
/// Thirty seconds because someone at the rig who has just pressed CLEAR DECK
/// answers a prompt in a few, and half a minute still covers turning back from
/// a cable that needed coiling. A prompt open longer than that has nobody in
/// front of it, and waiting on it only holds up the rest of the teardown.
///
/// Giving up takes nothing back, either. Measured with a window that keeps
/// pumping inside its close handler, the way a prompt does: it carried on after
/// the wait ran out, and closed once it was done. CLEAR DECK just stops waiting
/// for it.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(30);

/// Gig Performer, without its major version.
///
/// Version-agnostic on purpose. This read `GigPerformer4.exe` while LAUNCH
/// started `GigPerformer5.exe`, and because the match below is a `contains`,
/// the two never met: CLEAR DECK reported success having killed nothing, and
/// left Gig Performer holding the audio device. Pinning `5` instead would only
/// have moved that failure to the next major version, and the number buys
/// nothing a substring match needs.
const GIG_PERFORMER_PROCESS: &str = "GigPerformer";

/// Open Stage Control. Its executable carries no version.
const OPEN_STAGE_CONTROL_PROCESS: &str = "open-stage-control.exe";

/// Whether a running process is one of the ones to kill.
///
/// Pulled out of the loop below so the rule is testable without a live process
/// list, which is what lets the tests pin that Gig Performer still matches
/// across major versions. A case-insensitive substring, so a target may be a
/// whole executable name or just the part of it that does not change.
fn process_matches(process_name: &str, targets: &[&str]) -> bool {
    let process_name = process_name.to_lowercase();
    targets
        .iter()
        .any(|&t| process_name.contains(&t.to_lowercase()))
}

pub fn force_kill(target_processes: &[&str]) {
    console_log!("--- Phase 1: Force Killing Gig Apps ---");
    let mut sys = System::new_all();
    sys.refresh_processes();

    for process in sys.processes().values() {
        if process_matches(process.name(), target_processes) {
            console_log!("Force killing process: {}", process.name());
            process.kill();
        }
    }

    // Give Windows a second to free up the network ports and audio drivers
    thread::sleep(Duration::from_secs(1));
}

/// What came of asking one window to close.
///
/// More than a yes or no because the console line is the only place the
/// reasons can still be told apart, and they ask different things of whoever
/// reads it: a frozen program needs ending by hand, a prompt needs answering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseOutcome {
    /// Its thread dealt with WM_CLOSE. Whether the window actually went is its
    /// own call: Cancel on a save prompt keeps it, which is the politeness this
    /// phase is named for.
    Handled,
    /// Windows already counts it as not responding, so it was not waited on.
    NotResponding,
    /// Still busy when [`CLOSE_TIMEOUT`] ran out: most likely a save prompt
    /// nobody has answered yet.
    TimedOut,
    /// The message could not be sent at all. Carries the error Windows gave.
    Failed(WIN32_ERROR),
}

/// Sort what came back from asking a window to close into a [`CloseOutcome`].
///
/// Pulled out of [`ask_to_close`] so the rule can be tested without a window to
/// ask. Hung is looked at before the error code because a hung window comes
/// back with no error code at all: measured on this rig, the skip returns 0 and
/// leaves the last error at `ERROR_SUCCESS`. Going by the code alone, a frozen
/// program would be reported as a message that could not be sent.
fn close_outcome(handled: bool, hung: bool, last_error: WIN32_ERROR) -> CloseOutcome {
    if handled {
        CloseOutcome::Handled
    } else if hung {
        CloseOutcome::NotResponding
    } else if last_error == ERROR_TIMEOUT {
        CloseOutcome::TimedOut
    } else {
        CloseOutcome::Failed(last_error)
    }
}

/// The console line an outcome adds, naming the window the way the "Politely
/// closing window" line before it does. Nothing for a window that dealt with
/// the close: that line has already said all there is to say.
fn close_line(outcome: CloseOutcome, title: &str) -> Option<String> {
    match outcome {
        CloseOutcome::Handled => None,
        CloseOutcome::NotResponding => Some(format!("Not responding, so left open: {title}")),
        CloseOutcome::TimedOut => Some(format!(
            "No answer within {}s, so moving on; any prompt it opened is still up: {title}",
            CLOSE_TIMEOUT.as_secs()
        )),
        CloseOutcome::Failed(error) => Some(format!(
            "Could not ask window to close (Windows error {}), so left open: {title}",
            error.0
        )),
    }
}

/// Ask one window to close, waiting at most [`CLOSE_TIMEOUT`] for it to deal
/// with that.
///
/// `SendMessageTimeoutW` where this used to be `SendMessageW`, which waits for
/// the window's thread with no limit at all. One hung program held CLEAR DECK
/// there for good: the buttons stayed disabled and the shutdown after it never
/// ran.
///
/// Still sent rather than posted. A post returns at once, so every window's
/// save prompt would come up together and the shutdown would follow straight
/// after; sending brings them up one at a time and gives each its chance to be
/// answered.
///
/// `SMTO_ABORTIFHUNG` so a window Windows already counts as hung is skipped at
/// once rather than costing the whole wait. Its close is dropped, not queued:
/// measured, a window that came back to life afterwards was never asked again
/// and stayed open.
fn ask_to_close(hwnd: HWND) -> CloseOutcome {
    unsafe {
        // Cleared first: the call does not always set the last error when it
        // fails, and for a hung window it does not set it at all.
        SetLastError(ERROR_SUCCESS);
        let answer = SendMessageTimeoutW(
            hwnd,
            WM_CLOSE,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            CLOSE_TIMEOUT.as_millis() as u32,
            None,
        );
        // Read before any other call has the chance to overwrite it.
        let last_error = GetLastError();
        let handled = answer.0 != 0;
        let hung = !handled && IsHungAppWindow(hwnd).as_bool();
        close_outcome(handled, hung, last_error)
    }
}

pub fn clear_the_deck(protected_titles: &[&str]) {
    console_log!("\n--- Phase 2: Politely Closing Other Windows ---");

    struct SearchData {
        protected: Vec<String>,
    }

    let mut data = SearchData {
        protected: protected_titles.iter().map(|s| s.to_lowercase()).collect(),
    };

    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let data = &*(lparam.0 as *const SearchData);

        if IsWindowVisible(hwnd).as_bool() {
            let mut title_buf = [0u16; 512];
            let len = GetWindowTextW(hwnd, &mut title_buf);
            if len > 0 {
                let title = String::from_utf16_lossy(&title_buf[..len as usize]).to_lowercase();

                let is_program_manager = title.contains("program manager");
                let is_protected = data.protected.iter().any(|p| title.contains(p));

                if !is_program_manager && !is_protected {
                    console_log!("Politely closing window: {}", title);
                    if let Some(line) = close_line(ask_to_close(hwnd), &title) {
                        console_log!("{line}");
                    }
                    thread::sleep(Duration::from_millis(200));
                }
            }
        }
        BOOL(1) // Continue enumeration
    }

    unsafe {
        let _ = EnumWindows(
            Some(callback),
            LPARAM(&mut data as *mut SearchData as isize),
        );
    }
}

/// Power the machine off, after a short pause.
///
/// The pause sits between the last teardown step and the shutdown so the
/// windows closing above have a moment to finish rather than being cut off.
pub fn shutdown_pc(delay: Duration) {
    console_log!("Shutting down the PC in {} seconds...", delay.as_secs());
    thread::sleep(delay);

    if let Err(e) = Command::new("shutdown")
        .args(["/s", "/t", "0"])
        .creation_flags(CREATE_NO_WINDOW)
        .status()
    {
        console_log!("Could not shut down the PC: {}", e);
    }
}

pub fn main(shutdown_after: bool, manage_defender: bool) {
    crate::switch_sleep::switch_sleep("on");
    if manage_defender {
        crate::switch_defender::switch_defender("on");
    } else {
        console_log!("Skipping Windows Defender — the Defender button is off.");
    }
    crate::utils::set_volume(50);

    let apps_to_nuke = [GIG_PERFORMER_PROCESS, OPEN_STAGE_CONTROL_PROCESS];
    let apps_to_protect = ["firefox", "gig control center", "wezterm"];

    force_kill(&apps_to_nuke);
    clear_the_deck(&apps_to_protect);

    console_log!("\nDone! Gig apps are completely terminated, background windows are closed, and Firefox is safe.");

    // Last thing, once every step above has finished.
    if shutdown_after {
        shutdown_pc(SHUTDOWN_DELAY);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_INVALID_WINDOW_HANDLE};

    /// The real targets, not a copy of them, so these fail if the list drifts.
    const TARGETS: [&str; 2] = [GIG_PERFORMER_PROCESS, OPEN_STAGE_CONTROL_PROCESS];

    /// The bug this guards: the target read `GigPerformer4.exe` while LAUNCH
    /// started `GigPerformer5.exe`, so Phase 1 matched nothing and CLEAR DECK
    /// said it was done with Gig Performer still running.
    #[test]
    fn gig_performer_is_killed_whatever_its_major_version() {
        for name in [
            "GigPerformer4.exe",
            "GigPerformer5.exe",
            "GigPerformer6.exe",
        ] {
            assert!(
                process_matches(name, &TARGETS),
                "{name} would have been left running"
            );
        }
    }

    #[test]
    fn open_stage_control_is_killed() {
        assert!(process_matches("open-stage-control.exe", &TARGETS));
    }

    /// Phase 1 kills without asking, so the match must not reach anything that
    /// merely sits nearby — Gig Center itself above all, since killing it would
    /// take Phase 2 down with it.
    #[test]
    fn unrelated_processes_are_left_alone() {
        for name in [
            "firefox.exe",
            "explorer.exe",
            "gigcontrolcenter.exe",
            "gig-center.exe",
            "wezterm-gui.exe",
        ] {
            assert!(!process_matches(name, &TARGETS), "{name} would be killed");
        }
    }

    #[test]
    fn the_match_ignores_case() {
        assert!(process_matches("GIGPERFORMER5.EXE", &TARGETS));
        assert!(process_matches("OPEN-STAGE-CONTROL.EXE", &TARGETS));
    }

    /// A window title as Phase 2 has it by the time it logs: lowercased.
    const TITLE: &str = "untitled - notepad";

    #[test]
    fn a_window_that_answered_was_handled() {
        assert_eq!(
            close_outcome(true, false, ERROR_SUCCESS),
            CloseOutcome::Handled
        );
    }

    /// What a window with a save prompt up looks like when the wait runs out,
    /// as measured: not hung, because the prompt keeps its thread pumping, and
    /// timed out.
    #[test]
    fn a_window_still_busy_when_the_wait_ends_has_timed_out() {
        assert_eq!(
            close_outcome(false, false, ERROR_TIMEOUT),
            CloseOutcome::TimedOut
        );
    }

    /// The trap the order of the checks is there for. Windows skips a hung
    /// window without setting any error (measured), so going by the code alone
    /// would report a frozen program as a message that could not be sent.
    #[test]
    fn a_hung_window_is_not_responding_though_windows_gave_no_error() {
        assert_eq!(
            close_outcome(false, true, ERROR_SUCCESS),
            CloseOutcome::NotResponding
        );
    }

    /// A close handler that froze while being waited on runs out the clock and
    /// is hung by the end of it. Not responding is the one the person reading
    /// the console can act on: there is no prompt to answer, only a program to
    /// end.
    #[test]
    fn hung_wins_over_running_out_the_clock() {
        assert_eq!(
            close_outcome(false, true, ERROR_TIMEOUT),
            CloseOutcome::NotResponding
        );
    }

    #[test]
    fn any_other_error_is_a_failure_that_keeps_the_code() {
        for error in [ERROR_ACCESS_DENIED, ERROR_INVALID_WINDOW_HANDLE] {
            assert_eq!(
                close_outcome(false, false, error),
                CloseOutcome::Failed(error)
            );
        }
    }

    /// The "Politely closing window" line before it has already said all there
    /// is to say about a window that dealt with the close.
    #[test]
    fn a_handled_close_adds_no_line() {
        assert_eq!(close_line(CloseOutcome::Handled, TITLE), None);
    }

    /// Every window left open gets a line, ending on its title the way the
    /// "Politely closing window" line does, so the two read as a pair.
    #[test]
    fn every_window_left_open_is_named() {
        for outcome in [
            CloseOutcome::NotResponding,
            CloseOutcome::TimedOut,
            CloseOutcome::Failed(ERROR_ACCESS_DENIED),
        ] {
            let line = close_line(outcome, TITLE)
                .unwrap_or_else(|| panic!("{outcome:?} left a window open without a word"));
            assert!(
                line.ends_with(&format!(": {TITLE}")),
                "{outcome:?} gave {line:?}"
            );
        }
    }

    /// A frozen program and an unanswered prompt want different things from
    /// whoever reads the console, so their lines must not read alike.
    #[test]
    fn not_responding_and_timed_out_say_different_things() {
        let hung = close_line(CloseOutcome::NotResponding, TITLE).unwrap();
        let busy = close_line(CloseOutcome::TimedOut, TITLE).unwrap();
        assert!(hung.contains("Not responding"), "{hung:?}");
        assert!(busy.contains("prompt"), "{busy:?}");
    }

    /// Read from the constant rather than written into the line, so the
    /// console cannot drift from the wait it describes.
    #[test]
    fn a_timed_out_line_says_how_long_was_waited() {
        let line = close_line(CloseOutcome::TimedOut, TITLE).unwrap();
        let waited = format!("{}s", CLOSE_TIMEOUT.as_secs());
        assert!(line.contains(&waited), "{line:?} does not say {waited}");
    }

    /// The code is the only clue to why the message did not get through.
    #[test]
    fn a_failure_line_carries_the_windows_error() {
        let line = close_line(CloseOutcome::Failed(ERROR_ACCESS_DENIED), TITLE).unwrap();
        assert!(line.contains("Windows error 5"), "{line:?}");
    }
}
