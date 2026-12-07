//! Starting Open Stage Control's server, and knowing that it started.
//!
//! The server is started from Open Stage Control's launcher window, by the F5
//! its own page listens for — a shortcut inside that window, not one Windows
//! knows about. So F5 only starts anything while the launcher has the
//! keyboard, and the keystroke itself, sent with `SendInput`, goes to whichever
//! window has it at that moment.
//!
//! That is where it used to fail, now and then. The launcher was brought
//! forward with one `SetForegroundWindow` whose answer was thrown away, and
//! Windows refuses that call from a program that is neither in front nor the
//! last to receive input — which by then Gig Center rarely is (see
//! [`crate::foreground`]). F5 then went to whatever was in front, Gig Performer
//! mostly, three seconds after the attempt, and nothing checked whether a
//! server had come up. It had worked until the launcher stopped being clicked
//! and started being sent F5: Windows activates whatever is clicked, so the
//! click had been bringing the launcher forward all along.
//!
//! The Fn key plays no part, whatever its state. `SendInput` hands Windows the
//! virtual key F5 itself, above the keyboard drivers. Fn and Fn Lock change
//! what a *physical* key sends, inside the keyboard's firmware, and an
//! injected key never passes through there.
//!
//! What happens instead: the server is asked first, F5 is pressed only into a
//! launcher Windows confirms is in front, and the server is asked again until
//! it answers. Each step says what it found in the console, the only place a
//! performer setting up can see it.
//!
//! Two other ways of starting the server were weighed and left out:
//!
//! - Launching Open Stage Control with its options on the command line, which
//!   starts the server with no launcher and no keystroke at all. It also
//!   leaves the surface as the app's only window, and Open Stage Control quits
//!   when its last window closes — so closing the surface by accident mid-set
//!   would take the phone's server with it. The launcher's console, where this
//!   rig's sync module logs, would be gone too.
//! - Posting F5 straight to the launcher's window. Chromium takes the keyboard
//!   away from the page while its window is inactive, so the page never sees
//!   the key.

use crate::foreground::{self, Raised};
use crate::snap::{self, OPEN_STAGE_CONTROL_WINDOW_DEFAULT};
use enigo::{Direction, Enigo, Key, Keyboard, Settings as EnigoSettings};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HWND;

/// The port the server answers on: the one this rig's launcher is set to, and
/// the one the phone is sent. A single constant, so the check and the phone
/// cannot disagree about where the server is.
pub const PORT: u16 = 8080;

/// How many times to bring the launcher forward and press F5 before handing
/// over to the performer.
const ATTEMPTS: u32 = 3;

/// How long to wait for the launcher window to appear, on top of the wait
/// LAUNCH has already made by the time this runs.
const LAUNCHER_WAIT: Duration = Duration::from_secs(20);

/// How long to wait for the server after each F5. Open Stage Control answers
/// within a few seconds; the slack is there because pressing F5 again too soon
/// would start a second server — the launcher only stops taking F5 once its
/// first server has said it is up.
const SERVER_WAIT: Duration = Duration::from_secs(20);

/// How often to look again, for the launcher or for the server.
const POLL: Duration = Duration::from_millis(500);

/// Between the launcher coming forward and F5: long enough for the page to
/// take the keyboard its window was just given.
const SETTLE: Duration = Duration::from_millis(500);

/// Between a failed attempt and the next.
const RETRY_PAUSE: Duration = Duration::from_secs(2);

/// How long the check gives the connection. A port with nothing on it takes
/// about a second to be refused on Windows, so this is also roughly what each
/// check costs while the server is down.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);

/// How long the check gives the answer, once connected.
const READ_TIMEOUT: Duration = Duration::from_secs(2);

/// More than enough for Open Stage Control's client page, and a cap on what
/// anything else holding the port can make the check read.
const MAX_ANSWER: u64 = 16 * 1024;

/// The top-level layout element of Open Stage Control's client page, from its
/// `client/index.html`. Any server can answer `200`; this is what says the
/// answer is Open Stage Control's.
const PAGE_MARKER: &str = "<osc-workspace";

/// What the port said when asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerState {
    /// Open Stage Control answered with its own client page — the page the
    /// phone loads.
    Up,
    /// Nothing is listening.
    Down,
    /// Something answered, but not Open Stage Control. Carries the first line
    /// of what it said, for the console: a server that cannot start because
    /// its port is taken looks exactly like one that was never asked to,
    /// otherwise.
    Other(String),
}

/// Ask the port whether Open Stage Control is serving on it.
///
/// An HTTP request for `/`, the page the phone loads, made from here rather
/// than through `curl` or `netstat`: a command would need a console window
/// kept hidden and its output read back, and `netstat` would only say that
/// *something* listens on the port. Asking for the page says whose it is.
///
/// HTTP/1.0, so the answer comes back whole rather than chunked, and ends when
/// the server closes the connection.
pub fn probe(port: u16) -> ServerState {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let Ok(mut stream) = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT) else {
        return ServerState::Down;
    };
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(READ_TIMEOUT));

    let request = format!("GET / HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return ServerState::Other("it dropped the connection".to_string());
    }

    // An error part-way still leaves whatever arrived before it in `answer`,
    // and what arrived is all `classify` needs.
    let mut answer = Vec::new();
    let _ = stream.take(MAX_ANSWER).read_to_end(&mut answer);
    classify(&answer)
}

/// Read an answer as one of the three states. Split out of [`probe`] so the
/// rule can be tested without a socket.
fn classify(answer: &[u8]) -> ServerState {
    let text = String::from_utf8_lossy(answer);
    let status = text.lines().next().unwrap_or("").trim();
    if status.is_empty() {
        return ServerState::Other("it accepted the connection and said nothing".to_string());
    }

    let mut parts = status.split_whitespace();
    let is_http = parts
        .next()
        .is_some_and(|version| version.starts_with("HTTP/"));
    let is_ok = parts.next() == Some("200");

    if is_http && is_ok && text.contains(PAGE_MARKER) {
        ServerState::Up
    } else {
        // Cut short: a program speaking something other than HTTP can send a
        // first "line" of any length, and the console wants a hint, not that.
        ServerState::Other(status.chars().take(80).collect())
    }
}

/// Start Open Stage Control's server from its launcher and make sure it is up,
/// saying what happened in the console.
///
/// `window_name` is the Advanced window-name setting, already resolved by
/// [`snap::window_name`]. The answer is also in the console by the time it is
/// returned, which is why LAUNCH carries on without looking at it.
pub fn start(window_name: &str) -> ServerState {
    let mut rig = Live {
        window_name,
        launcher: None,
        started: Instant::now(),
    };
    start_server(&mut rig, window_name)
}

/// What starting the server needs from the world. Behind a trait so the
/// policy in [`start_server`] can be tested without windows, sockets or a
/// clock — the same reason [`snap::preferred_window`] is split from the
/// enumeration it serves.
trait Rig {
    /// Ask the port whether Open Stage Control is serving on it.
    fn probe(&mut self) -> ServerState;
    /// Look for the launcher window once, remembering it if it is there.
    fn find_launcher(&mut self) -> bool;
    /// Bring the launcher found last to the front. `Err` says what is in front
    /// instead.
    fn bring_launcher_forward(&mut self) -> Result<Raised, String>;
    /// Whether the launcher is still the window in front.
    fn launcher_in_front(&mut self) -> bool;
    /// Press F5. `Err` says why it could not be sent.
    fn press_f5(&mut self) -> Result<(), String>;
    fn sleep(&mut self, duration: Duration);
    /// How long since the rig was set up.
    fn now(&self) -> Duration;
    /// Say something in the console.
    fn say(&mut self, line: String);
}

/// The rig as it really is: Win32 windows, a socket, the clock and the console.
struct Live<'a> {
    window_name: &'a str,
    launcher: Option<HWND>,
    started: Instant,
}

impl Rig for Live<'_> {
    fn probe(&mut self) -> ServerState {
        probe(PORT)
    }

    fn find_launcher(&mut self) -> bool {
        self.launcher =
            snap::find_launcher_window(self.window_name, OPEN_STAGE_CONTROL_WINDOW_DEFAULT);
        self.launcher.is_some()
    }

    fn bring_launcher_forward(&mut self) -> Result<Raised, String> {
        match self.launcher {
            Some(hwnd) => foreground::bring_to_front(hwnd),
            None => Err("no launcher window".to_string()),
        }
    }

    fn launcher_in_front(&mut self) -> bool {
        self.launcher.is_some_and(foreground::is_in_front)
    }

    fn press_f5(&mut self) -> Result<(), String> {
        let mut enigo = Enigo::new(&EnigoSettings::default())
            .map_err(|e| format!("could not take control of the keyboard: {e}"))?;
        // Checked rather than thrown away like it used to be: SendInput can be
        // blocked, by a window running as administrator for one, and a press
        // that never happened must not be waited on as though it had.
        enigo
            .key(Key::F5, Direction::Click)
            .map_err(|e| e.to_string())
    }

    fn sleep(&mut self, duration: Duration) {
        thread::sleep(duration);
    }

    fn now(&self) -> Duration {
        self.started.elapsed()
    }

    fn say(&mut self, line: String) {
        console_log!("{line}");
    }
}

/// The whole policy: ask first, press F5 only into a launcher that is in
/// front, ask again until the server answers, and try a few times before
/// saying what to do by hand.
fn start_server(rig: &mut impl Rig, window_name: &str) -> ServerState {
    let mut pressed_at = None;

    for attempt in 1..=ATTEMPTS {
        let attempt = format!("attempt {attempt} of {ATTEMPTS}");

        // Asked before every attempt rather than once: a server that came up
        // just after the last wait gave up must not be started a second time.
        if let Some(settled) = check(rig, pressed_at) {
            return settled;
        }

        if !wait_for_launcher(rig) {
            rig.say(format!(
                "Could not find an Open Stage Control window matching \"{window_name}\" to press F5 in. Start the server by hand."
            ));
            return ServerState::Down;
        }

        match rig.bring_launcher_forward() {
            Ok(how) => rig.say(format!("Open Stage Control launcher is in front ({how}).")),
            Err(in_front) => {
                rig.say(format!(
                    "Could not bring the Open Stage Control launcher to the front: {in_front} is in front ({attempt})."
                ));
                rig.sleep(RETRY_PAUSE);
                continue;
            }
        }

        // The page takes the keyboard a moment after its window does, and Gig
        // Performer, still loading, can take the window back in that moment.
        // So the launcher is checked again right before the key — not three
        // seconds before it, which is the gap that used to let F5 go astray.
        rig.sleep(SETTLE);
        if !rig.launcher_in_front() {
            rig.say(format!(
                "The Open Stage Control launcher lost the focus before F5 could be pressed ({attempt})."
            ));
            rig.sleep(RETRY_PAUSE);
            continue;
        }

        if let Err(why) = rig.press_f5() {
            rig.say(format!("Could not press F5: {why} ({attempt})."));
            rig.sleep(RETRY_PAUSE);
            continue;
        }
        let pressed = rig.now();
        pressed_at = Some(pressed);
        rig.say(format!(
            "Pressed F5 in the Open Stage Control launcher ({attempt})."
        ));

        if let Some(settled) = wait_for_server(rig, pressed) {
            return settled;
        }
        rig.say(format!(
            "No answer from the Open Stage Control server {}s after F5 ({attempt}).",
            SERVER_WAIT.as_secs()
        ));
    }

    // One last look before giving up, so the console never says the server
    // failed to start while it is in fact answering.
    if let Some(settled) = check(rig, pressed_at) {
        return settled;
    }
    rig.say(format!(
        "Could not start the Open Stage Control server after {ATTEMPTS} attempts. Bring the launcher to the front and press F5 (or click Start)."
    ));
    ServerState::Down
}

/// Ask the port, and say so in the console when the answer settles the
/// matter. `None` while the server is down, which leaves the next move to the
/// caller.
fn check(rig: &mut impl Rig, pressed_at: Option<Duration>) -> Option<ServerState> {
    match rig.probe() {
        ServerState::Down => None,
        ServerState::Up => {
            let line = match pressed_at {
                Some(at) => format!(
                    "Open Stage Control server is up: http://127.0.0.1:{PORT} answered after {:.1}s.",
                    rig.now().saturating_sub(at).as_secs_f32()
                ),
                None => format!(
                    "Open Stage Control server is already running on port {PORT}; F5 skipped."
                ),
            };
            rig.say(line);
            Some(ServerState::Up)
        }
        ServerState::Other(answer) => {
            // F5 cannot help here, so it is not pressed: the launcher would
            // start a server that fails on the taken port.
            rig.say(format!(
                "Port {PORT} is answering, but not as Open Stage Control ({answer}). Close whatever holds that port, then start the server by hand."
            ));
            Some(ServerState::Other(answer))
        }
    }
}

/// Find the launcher, waiting up to [`LAUNCHER_WAIT`] for it to appear. It
/// normally has by the time this runs; a cold start from a slow disk is when it
/// has not.
fn wait_for_launcher(rig: &mut impl Rig) -> bool {
    if rig.find_launcher() {
        return true;
    }
    rig.say("Waiting for the Open Stage Control launcher window...".to_string());

    let deadline = rig.now() + LAUNCHER_WAIT;
    while rig.now() < deadline {
        rig.sleep(POLL);
        if rig.find_launcher() {
            return true;
        }
    }
    false
}

/// After F5: ask until the server settles the matter or [`SERVER_WAIT`] runs
/// out. `None` means it never answered.
fn wait_for_server(rig: &mut impl Rig, pressed_at: Duration) -> Option<ServerState> {
    let deadline = pressed_at + SERVER_WAIT;
    while rig.now() < deadline {
        rig.sleep(POLL);
        if let Some(settled) = check(rig, Some(pressed_at)) {
            return Some(settled);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// Open Stage Control's answer for `/`, cut down to what the check reads:
    /// the status line, and the page as far as its layout element.
    const OSC_ANSWER: &str = "HTTP/1.1 200 OK\r\n\
        Cache-Control: no-store\r\n\
        Connection: close\r\n\
        \r\n\
        <!DOCTYPE html>\n<html>\n<head>\n    <meta charset=\"utf-8\"/>\n</head>\n\n\
        <body class=\"editor-disabled\" spellcheck=\"false\">\n\
        <osc-workspace class=\"vertical\">\n";

    #[test]
    fn open_stage_controls_own_page_means_up() {
        assert_eq!(classify(OSC_ANSWER.as_bytes()), ServerState::Up);
    }

    /// The probe asks in HTTP/1.0. Whichever version the server answers in,
    /// the page is what counts.
    #[test]
    fn an_http_1_0_answer_reads_the_same() {
        let answer = OSC_ANSWER.replacen("HTTP/1.1", "HTTP/1.0", 1);
        assert_eq!(classify(answer.as_bytes()), ServerState::Up);
    }

    /// Asked in HTTP/1.0 the page should never come back chunked, but a server
    /// that sends it so anyway still carries the element whole inside a chunk.
    #[test]
    fn a_chunked_page_is_still_recognised() {
        let body = "<html><body><osc-workspace class=\"vertical\"></osc-workspace></body></html>";
        let answer = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
            body.len()
        );
        assert_eq!(classify(answer.as_bytes()), ServerState::Up);
    }

    #[test]
    fn a_page_not_found_is_someone_else() {
        assert_eq!(
            classify(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"),
            ServerState::Other("HTTP/1.1 404 Not Found".into())
        );
    }

    /// The case the page marker exists for: another program on the port,
    /// answering `200` for a page of its own. Read as the server being up, it
    /// would have the phone sent somewhere that is not a control surface.
    #[test]
    fn another_programs_page_is_someone_else() {
        let answer = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n<html><body>It works!</body></html>";
        assert_eq!(
            classify(answer),
            ServerState::Other("HTTP/1.1 200 OK".into())
        );
    }

    #[test]
    fn a_connection_that_says_nothing_is_someone_else() {
        assert!(matches!(classify(b""), ServerState::Other(_)));
    }

    /// Not HTTP at all. The console gets a readable piece of it, not a
    /// screenful.
    #[test]
    fn a_long_answer_that_is_not_http_is_cut_short() {
        let answer = "x".repeat(500);
        match classify(answer.as_bytes()) {
            ServerState::Other(line) => assert!(line.chars().count() <= 80, "{line}"),
            other => panic!("read as {other:?}"),
        }
    }

    /// Serve one connection on a port of its own: read the request, send
    /// `answer`, close.
    fn serve_once(answer: &'static str) -> u16 {
        let listener =
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("could not bind a test port");
        let port = listener.local_addr().expect("no local address").port();
        thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                // The whole request is read before answering: on Windows,
                // closing a socket with unread data in it resets the
                // connection, and the reset can beat the answer to the probe.
                let mut request = Vec::new();
                let mut buf = [0u8; 512];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = stream.write_all(answer.as_bytes());
            }
        });
        port
    }

    #[test]
    fn the_probe_finds_open_stage_control_on_a_real_socket() {
        assert_eq!(probe(serve_once(OSC_ANSWER)), ServerState::Up);
    }

    #[test]
    fn the_probe_names_another_program_on_the_port() {
        let port = serve_once("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
        assert_eq!(
            probe(port),
            ServerState::Other("HTTP/1.1 404 Not Found".into())
        );
    }

    #[test]
    fn the_probe_finds_nothing_on_a_closed_port() {
        let port = {
            let listener =
                TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("could not bind a test port");
            listener.local_addr().expect("no local address").port()
        }; // Dropped here, so nothing listens on it any more.
        assert_eq!(probe(port), ServerState::Down);
    }

    /// How the fake rig's server behaves.
    #[derive(Clone, Copy)]
    enum Server {
        /// Up before anything is pressed.
        AlreadyUp,
        /// The port belongs to another program.
        Taken,
        /// Comes up this long after the first F5.
        StartsAfterF5(Duration),
        /// Comes up just after the wait for it has run out once — slower than
        /// the wait, but not by much.
        StartsJustAfterTheWait,
        /// Never comes up.
        Never,
    }

    /// The rig for the policy tests: a server, a launcher and a focus that
    /// behave as told, a clock that only moves when the policy waits or asks,
    /// and a console that is kept rather than shown.
    struct Fake {
        server: Server,
        /// When the launcher window appears; `None` for never.
        launcher_at: Option<Duration>,
        /// Whether Windows lets the launcher come forward.
        focus: bool,
        /// Whether it is still in front once it has settled.
        stays: bool,
        clock: Duration,
        first_f5: Option<Duration>,
        presses: u32,
        said: Vec<String>,
    }

    impl Fake {
        fn new(server: Server) -> Self {
            Self {
                server,
                launcher_at: Some(Duration::ZERO),
                focus: true,
                stays: true,
                clock: Duration::ZERO,
                first_f5: None,
                presses: 0,
                said: Vec::new(),
            }
        }

        fn run(&mut self) -> ServerState {
            start_server(self, OPEN_STAGE_CONTROL_WINDOW_DEFAULT)
        }

        fn last_said(&self) -> &str {
            self.said.last().map(String::as_str).unwrap_or("")
        }

        fn ever_said(&self, part: &str) -> bool {
            self.said.iter().any(|line| line.contains(part))
        }
    }

    impl Rig for Fake {
        fn probe(&mut self) -> ServerState {
            // A check takes time, as the real one does while the server is
            // down: Windows takes about a second to refuse the connection.
            self.clock += Duration::from_secs(1);
            match self.server {
                Server::AlreadyUp => ServerState::Up,
                Server::Taken => ServerState::Other("HTTP/1.1 404 Not Found".into()),
                Server::StartsAfterF5(delay) => match self.first_f5 {
                    Some(at) if self.clock >= at + delay => ServerState::Up,
                    _ => ServerState::Down,
                },
                Server::StartsJustAfterTheWait if self.ever_said("No answer") => ServerState::Up,
                Server::StartsJustAfterTheWait | Server::Never => ServerState::Down,
            }
        }

        fn find_launcher(&mut self) -> bool {
            self.launcher_at.is_some_and(|at| self.clock >= at)
        }

        fn bring_launcher_forward(&mut self) -> Result<Raised, String> {
            if self.focus {
                Ok(Raised::SetForeground)
            } else {
                Err("\"Gig Performer 5\"".into())
            }
        }

        fn launcher_in_front(&mut self) -> bool {
            self.focus && self.stays
        }

        fn press_f5(&mut self) -> Result<(), String> {
            self.presses += 1;
            self.first_f5.get_or_insert(self.clock);
            Ok(())
        }

        fn sleep(&mut self, duration: Duration) {
            self.clock += duration;
        }

        fn now(&self) -> Duration {
            self.clock
        }

        fn say(&mut self, line: String) {
            self.said.push(line);
        }
    }

    /// A second LAUNCH over a running server. F5 is not pressed into it, and
    /// the console says why.
    #[test]
    fn a_server_already_up_is_left_alone() {
        let mut rig = Fake::new(Server::AlreadyUp);
        assert_eq!(rig.run(), ServerState::Up);
        assert_eq!(rig.presses, 0);
        assert!(
            rig.last_said().contains("already running"),
            "{:?}",
            rig.said
        );
    }

    #[test]
    fn one_f5_starts_the_server_and_the_console_says_so() {
        let mut rig = Fake::new(Server::StartsAfterF5(Duration::from_secs(2)));
        assert_eq!(rig.run(), ServerState::Up);
        assert_eq!(rig.presses, 1);
        assert!(
            rig.last_said()
                .contains("server is up: http://127.0.0.1:8080"),
            "{:?}",
            rig.said
        );
    }

    /// F5 cannot help a server whose port is taken, so it is not pressed at
    /// all; the console names what is on the port instead.
    #[test]
    fn a_taken_port_is_reported_and_not_pressed_into() {
        let mut rig = Fake::new(Server::Taken);
        assert_eq!(
            rig.run(),
            ServerState::Other("HTTP/1.1 404 Not Found".into())
        );
        assert_eq!(rig.presses, 0);
        assert!(
            rig.last_said().contains("not as Open Stage Control"),
            "{:?}",
            rig.said
        );
    }

    #[test]
    fn a_server_that_never_answers_gets_three_tries_then_a_way_out() {
        let mut rig = Fake::new(Server::Never);
        assert_eq!(rig.run(), ServerState::Down);
        assert_eq!(rig.presses, ATTEMPTS);
        assert!(rig.last_said().contains("press F5"), "{:?}", rig.said);
    }

    /// The bug itself: F5 sent while another window had the keyboard. A
    /// launcher that cannot be brought forward is never pressed into, and the
    /// console names the window that kept the focus.
    #[test]
    fn f5_is_never_pressed_without_the_launcher_in_front() {
        let mut rig = Fake {
            focus: false,
            ..Fake::new(Server::Never)
        };
        assert_eq!(rig.run(), ServerState::Down);
        assert_eq!(rig.presses, 0);
        assert!(
            rig.ever_said("\"Gig Performer 5\" is in front"),
            "{:?}",
            rig.said
        );
    }

    /// The other half of the bug: the launcher came forward, then Gig
    /// Performer took the focus back before the key was sent.
    #[test]
    fn a_launcher_that_loses_the_focus_is_not_pressed_into() {
        let mut rig = Fake {
            stays: false,
            ..Fake::new(Server::Never)
        };
        assert_eq!(rig.run(), ServerState::Down);
        assert_eq!(rig.presses, 0);
        assert!(rig.ever_said("lost the focus"), "{:?}", rig.said);
    }

    /// A server slower than the wait is not started a second time. The
    /// launcher only stops taking F5 once its first server says it is up, so a
    /// second press would start a second server on a port the first one holds.
    #[test]
    fn a_server_that_comes_up_late_is_not_pressed_twice() {
        let mut rig = Fake::new(Server::StartsJustAfterTheWait);
        assert_eq!(rig.run(), ServerState::Up);
        assert_eq!(rig.presses, 1);
        assert!(rig.ever_said("No answer"), "{:?}", rig.said);
        assert!(rig.last_said().contains("server is up"), "{:?}", rig.said);
    }

    #[test]
    fn a_launcher_that_appears_late_is_waited_for() {
        let mut rig = Fake {
            launcher_at: Some(Duration::from_secs(8)),
            ..Fake::new(Server::StartsAfterF5(Duration::from_secs(2)))
        };
        assert_eq!(rig.run(), ServerState::Up);
        assert_eq!(rig.presses, 1);
        assert!(rig.ever_said("Waiting for the Open Stage Control launcher"));
    }

    /// No launcher at all: nothing is pressed blind, which is what the F5 step
    /// used to do when its search came back empty.
    #[test]
    fn no_launcher_means_no_f5() {
        let mut rig = Fake {
            launcher_at: None,
            ..Fake::new(Server::Never)
        };
        assert_eq!(rig.run(), ServerState::Down);
        assert_eq!(rig.presses, 0);
        assert!(rig.last_said().contains("Could not find"), "{:?}", rig.said);
    }
}
