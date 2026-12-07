use crate::assets::{self, DefenderSlot};
use crate::screen;
use crate::settings;
use enigo::{Button, Coordinate, Enigo, Mouse, Settings as EnigoSettings};
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::thread;
use std::time::Duration;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowTextW, IsWindowVisible, PostMessageW, WM_CLOSE,
};

/// Prevents the transient `cmd` console window from flashing on screen
/// (see the `CREATE_NO_WINDOW` process creation flag).
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// What Windows Security's title bar reads, in each display language it is
/// expected in.
///
/// The English one was read off the live window on this rig, whose display
/// language is English although its system locale is French. The French one is
/// for a Windows whose display language is French too. Any other language needs
/// its name added here. Until it is, the window is left open and the console
/// names the titles it looked for: a window left on screen rather than the
/// wrong one closed.
const WINDOWS_SECURITY_TITLES: [&str; 2] = ["Windows Security", "Sécurité Windows"];

/// The class of the frame Windows draws around every Store app, Windows
/// Security included.
///
/// Part of the match, not just the title, because two other kinds of window
/// carry Windows Security's exact title. One is the app's own inner window:
/// once Windows Security is minimized, it stands beside its frame as a second
/// visible top-level window of the same name. The other is the sign-in prompt
/// Windows raises for a network share and the like, which this must never
/// cancel.
///
/// The frame alone is enough to close: on this rig a `WM_CLOSE` posted to it
/// took down the frame, the inner window and the app's process inside a fifth
/// of a second — tried with Windows Security minimized, the very state in which
/// the inner window stands apart from its frame.
const STORE_APP_FRAME_CLASS: &str = "ApplicationFrameWindow";

fn open_windows_defender() {
    // `start windowsdefender:` is the CMD command that opens the Security Center,
    // mirroring what the Python prototype did, instead of UI keystrokes.
    // CREATE_NO_WINDOW keeps the cmd host hidden so nothing pops up on screen.
    match Command::new("cmd")
        .args(["/C", "start", "windowsdefender:"])
        .creation_flags(CREATE_NO_WINDOW)
        .status()
    {
        Ok(status) if status.success() => {
            console_log!("Windows Defender opened successfully.");
        }
        Ok(status) => {
            console_log!("Failed to open Windows Defender. Exit status: {status}");
        }
        Err(e) => {
            console_log!("Failed to open Windows Defender. Error: {e}");
        }
    }
}

/// Whether a window is Windows Security, from its title and window class.
///
/// Pulled out of the enumeration below so the rule can be tested without
/// Win32. The title has to be one of [`WINDOWS_SECURITY_TITLES`] whole, give
/// or take case and surrounding spaces. A substring would not do: every Store
/// app wears the same frame, and a frame's title carries whatever the app is
/// showing — a mail's subject, a document's name — so the words can turn up
/// inside another app's title. Case is folded the Unicode way, not just the
/// ASCII one, so the French name's accented capitals fold too.
fn is_windows_security(title: &str, class: &str) -> bool {
    if class != STORE_APP_FRAME_CLASS {
        return false;
    }
    let title = title.trim().to_lowercase();
    WINDOWS_SECURITY_TITLES
        .iter()
        .any(|name| title == name.to_lowercase())
}

/// Every visible top-level window that [`is_windows_security`] accepts, with
/// its title, in the order `EnumWindows` hands them over.
fn windows_security_windows() -> Vec<(String, HWND)> {
    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let found = &mut *(lparam.0 as *mut Vec<(String, HWND)>);

        if IsWindowVisible(hwnd).as_bool() {
            let mut title_buf = [0u16; 512];
            let title_len = GetWindowTextW(hwnd, &mut title_buf);
            let mut class_buf = [0u16; 256];
            let class_len = GetClassNameW(hwnd, &mut class_buf);
            if title_len > 0 && class_len > 0 {
                let title = String::from_utf16_lossy(&title_buf[..title_len as usize]);
                let class = String::from_utf16_lossy(&class_buf[..class_len as usize]);
                if is_windows_security(&title, &class) {
                    found.push((title, hwnd));
                }
            }
        }
        BOOL(1) // Continue enumeration
    }

    let mut found: Vec<(String, HWND)> = Vec::new();
    unsafe {
        let _ = EnumWindows(
            Some(callback),
            LPARAM(&mut found as *mut Vec<(String, HWND)> as isize),
        );
    }
    found
}

/// Close Windows Security, and nothing else.
///
/// This used to be Alt+F4, which closes whatever window is in front, and
/// nothing checked that it was Windows Security. A click anywhere during the
/// fifteen-odd seconds of Defender automation, a `start windowsdefender:` that
/// never brought it forward, or a screen match that failed, and the keystroke
/// closed something else instead — Gig Center's own window among the
/// candidates, which ends LAUNCH or CLEAR DECK halfway through. Closing by
/// handle needs nothing to be in front.
///
/// Posted rather than sent, unlike the closing in `gig_close`. `SendMessage`
/// waits for the window to answer, and every Store app's frame belongs to one
/// shared process, ApplicationFrameHost: a hang anywhere in it would stop
/// LAUNCH here before Gig Performer had even started, and CLEAR DECK before
/// anything was killed. A post returns at once.
fn close_windows_security() {
    let found = windows_security_windows();
    if found.is_empty() {
        // The titles searched for go in the message: a Windows Security that
        // never opened and one whose title bar is in another language look
        // exactly alike from here otherwise.
        let looked_for = WINDOWS_SECURITY_TITLES
            .map(|title| format!("\"{title}\""))
            .join(" or ");
        console_log!("No {looked_for} window is open, so nothing was closed.");
        return;
    }

    for (title, hwnd) in found {
        match unsafe { PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)) } {
            Ok(()) => console_log!("Closing the \"{title}\" window."),
            Err(e) => console_log!("Could not close the \"{title}\" window ({e})."),
        }
    }
}

pub fn switch_defender(option: &str) {
    console_log!("Toggling Windows Defender via UI automation...");

    let mut enigo = match Enigo::new(&EnigoSettings::default()) {
        Ok(enigo) => enigo,
        Err(e) => {
            console_log!("Error: could not take control of the keyboard/mouse ({e}).");
            console_log!("Skipping the Defender toggle — set it by hand if you need it.");
            return;
        }
    };

    open_windows_defender();

    thread::sleep(Duration::from_secs(7));

    // Read fresh here rather than taken as an argument, the way every other
    // action in this app re-reads settings.json: it keeps both call sites
    // unchanged — gig_close::main only receives two bools — and means a
    // replacement image chosen in the Advanced settings takes effect on the
    // next toggle without a restart.
    let images = settings::load_settings().defender_images;

    if option == "on" {
        // One click and done. The "Turn on" button on the protection card
        // switches real-time protection on by itself, so the two steps the way
        // off takes below — Manage settings, then the toggle under the
        // Real-time protection label — must not follow it: by then the page is
        // in its protection-on layout and that click would switch it straight
        // back off.
        let turn_on = assets::defender_template(DefenderSlot::TurnOn, &images);
        screen::click_on_img(&turn_on, &mut enigo);

        // Long enough for Defender to apply the change and redraw the card, so
        // the window closed below has finished with it.
        thread::sleep(Duration::from_secs(5));
    } else {
        let card = assets::defender_template(DefenderSlot::ActivationState, &images);
        screen::click_on_img(&card, &mut enigo);

        let manage_settings = assets::defender_template(DefenderSlot::ManageSettings, &images);
        screen::click_on_img(&manage_settings, &mut enigo);

        // The click below is an offset from wherever this image matched, not on
        // the image itself, so a replacement has to be cropped like the original
        // one for the offset to still land on the toggle.
        let realtime_label = assets::defender_template(DefenderSlot::RealtimeLabel, &images);
        if let Some((img_x, img_y)) = screen::find_on_screen(&realtime_label, 0.8) {
            let target_x = img_x - 20;
            let target_y = img_y + 130;

            let _ = enigo.move_mouse(target_x, target_y, Coordinate::Abs);
            thread::sleep(Duration::from_millis(500));
            let _ = enigo.button(Button::Left, enigo::Direction::Click);
            console_log!(
                "Success! Clicked the toggle below the label at: ({}, {})",
                target_x,
                target_y
            );
        } else {
            console_log!("Error: Image could not be found on the screen.");
        }

        thread::sleep(Duration::from_secs(3));
    }

    close_windows_security();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Windows Security's frame exactly as it reads on this rig.
    #[test]
    fn windows_security_is_found_by_its_english_title() {
        assert!(is_windows_security(
            "Windows Security",
            STORE_APP_FRAME_CLASS
        ));
    }

    /// The same frame on a Windows whose display language is French.
    #[test]
    fn windows_security_is_found_by_its_french_title() {
        assert!(is_windows_security(
            "Sécurité Windows",
            STORE_APP_FRAME_CLASS
        ));
    }

    /// Case and padding are loose here as everywhere else this app matches a
    /// title. The French capitals are the reason the fold is Unicode: an
    /// ASCII-only one leaves `É` and `é` different letters.
    #[test]
    fn the_title_matches_whatever_its_case_or_padding() {
        assert!(is_windows_security(
            "  windows security  ",
            STORE_APP_FRAME_CLASS
        ));
        assert!(is_windows_security(
            "SÉCURITÉ WINDOWS",
            STORE_APP_FRAME_CLASS
        ));
    }

    /// The window the old Alt+F4 could close by mistake, and the worst one to
    /// lose, since it ends LAUNCH or CLEAR DECK halfway through. Tried under
    /// its own class and under a Store app's frame both, so it is the title
    /// that keeps it out, not only the class.
    #[test]
    fn gig_center_is_never_windows_security() {
        assert!(!is_windows_security("Gig Control Center", "Window Class"));
        assert!(!is_windows_security(
            "Gig Control Center",
            STORE_APP_FRAME_CLASS
        ));
    }

    /// Why the title has to match whole. Each of these contains one of the
    /// names and would have been closed by a substring match. The class is
    /// held at the Store frame's so the title rule is tried on its own: the
    /// class keeps a browser out anyway, but not a Store app.
    #[test]
    fn a_title_that_only_contains_the_name_is_not_windows_security() {
        for title in [
            "Windows Security — Mozilla Firefox",
            "Re: Windows Security alert - Mail",
            "Notes sur Sécurité Windows.txt - Bloc-notes",
        ] {
            assert!(
                !is_windows_security(title, STORE_APP_FRAME_CLASS),
                "{title} would be closed"
            );
        }
    }

    /// Exact matching is also what keeps an untitled frame out. The substring
    /// search in `snap.rs` needs a guard against exactly that, because every
    /// title contains the empty string.
    #[test]
    fn an_untitled_frame_is_not_windows_security() {
        assert!(!is_windows_security("", STORE_APP_FRAME_CLASS));
    }

    /// Every Store app wears the same frame, so the title is all that tells
    /// Windows Security apart from the rest.
    #[test]
    fn another_store_app_is_not_windows_security() {
        assert!(!is_windows_security("Settings", STORE_APP_FRAME_CLASS));
    }

    /// The app's own inner window, which stands beside its frame as a second
    /// visible top-level window of the same name once Windows Security is
    /// minimized — read off this rig. Closing the frame takes it down too, so
    /// it is left out rather than closed twice.
    #[test]
    fn the_apps_inner_window_is_left_to_its_frame() {
        assert!(!is_windows_security(
            "Windows Security",
            "Windows.UI.Core.CoreWindow"
        ));
    }

    /// Windows' sign-in prompt carries the same title, in both languages.
    /// Closing it would cancel whatever was asking for a password.
    #[test]
    fn a_sign_in_prompt_is_not_windows_security() {
        for title in WINDOWS_SECURITY_TITLES {
            assert!(
                !is_windows_security(title, "Credential Dialog Xaml Host"),
                "a \"{title}\" sign-in prompt would be closed"
            );
        }
    }
}
