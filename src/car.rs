// SPDX-License-Identifier: GPL-3.0-or-later
//! Car display helpers: CLI/window names, 2-window lifecycle, quick replies,
//! read-aloud (TTS) and voice-reply command selection. No widgets, so it is
//! tested without a display. Never logs a number, a name or message text.

pub mod lock;
pub mod session;

use std::cmp::Ordering;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Window title Hyprland (and linux-auto) match to place this window on
/// the car display, leaving the phone's "Messages" window where it is.
pub const TITLE: &str = "Messages (Car)";
/// CSS class on the car `AdwApplicationWindow`.
pub const CSS_CLASS: &str = "car-window";
/// GApplication action that opens or focuses the car window.
pub const ACTION_OPEN: &str = "open-car-window";
/// GApplication action that hides the car window without quitting the phone.
pub const ACTION_CLOSE: &str = "close-car-window";

/// One-tap replies sized for a finger; sent as-is through the agent.
pub const QUICK_REPLIES: &[&str] = &[
    "On my way",
    "Driving — call you soon",
    "Running 10 min late",
    "Sounds good",
];

/// High-contrast, large-type rules for the car window only.
pub const CSS: &str = r#"
.car-window { font-size: 18px; }
.car-window .car-card { min-height: 72px; padding: 14px 16px; }
.car-window .car-name { font-size: 22px; font-weight: 700; }
.car-window .car-name.unread-name { font-weight: 800; }
.car-window .car-preview { font-size: 16px; }
.car-window .car-time { font-size: 14px; font-weight: 600; }
.car-window .car-action {
  min-height: 64px;
  font-size: 18px;
  font-weight: 700;
  padding: 8px 14px;
}
.car-window .car-quick {
  min-height: 64px;
  font-size: 16px;
  font-weight: 600;
  padding: 8px 12px;
}
.car-window .car-summary { padding: 16px 24px; }
.car-window .car-sender { font-size: 30px; font-weight: 800; }
.car-window .car-count { font-size: 20px; font-weight: 600; }
.car-window .car-hint { font-size: 18px; }
.car-window .car-draft { font-size: 24px; font-weight: 600; }
.car-window .unread-badge {
  min-width: 28px;
  min-height: 28px;
  font-size: 16px;
  font-weight: 800;
}
.car-window .car-status {
  font-size: 16px;
  font-weight: 600;
  padding: 6px 10px;
}
.car-window .car-actions { padding: 8px 12px 12px 12px; }
.car-window row.car-selected { background-color: alpha(var(--accent-bg-color), 0.22); }
.car-window .car-placeholder { font-size: 20px; }
"#;

/// Which of the two application windows are meant to be on screen.
/// Closing one must not quit the other; the process quits only when
/// both are closed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WindowSet {
    pub phone: bool,
    pub car: bool,
}

impl WindowSet {
    pub fn open_phone(self) -> Self {
        Self {
            phone: true,
            car: self.car,
        }
    }

    pub fn close_phone(self) -> Self {
        Self {
            phone: false,
            car: self.car,
        }
    }

    pub fn open_car(self) -> Self {
        Self {
            phone: self.phone,
            car: true,
        }
    }

    pub fn close_car(self) -> Self {
        Self {
            phone: self.phone,
            car: false,
        }
    }

    /// The process should exit only when neither window is still up.
    pub fn should_quit(self) -> bool {
        !self.phone && !self.car
    }

    /// Surfaces that share the live store and must refresh together.
    pub fn surfaces_to_sync(self) -> Vec<&'static str> {
        let mut v = Vec::new();
        if self.phone {
            v.push("phone");
        }
        if self.car {
            v.push("car");
        }
        v
    }
}

/// Unread threads first, then most recently active. Driving cares about
/// new messages more than pins.
pub fn cmp_car_list(unread_a: i64, last_a: i64, unread_b: i64, last_b: i64) -> Ordering {
    match (unread_a > 0, unread_b > 0) {
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        _ => last_b.cmp(&last_a),
    }
}

/// The number of new messages, which the car shows instead of their text.
pub fn unread_label(n: i64) -> String {
    match n {
        ..=0 => "No new messages".into(),
        1 => "1 new message".into(),
        n => format!("{n} new messages"),
    }
}

/// All the car shows of the messages while the phone is locked.
pub fn locked_title(any_unread: bool) -> &'static str {
    if any_unread {
        "New message"
    } else {
        "No new messages"
    }
}

/// A line the car thread might read aloud. Body is borrowed; callers
/// must not log it.
#[derive(Debug, Clone, Copy)]
pub struct SpokenLine<'a> {
    pub incoming: bool,
    pub unread: bool,
    pub body: &'a str,
}

/// Unread incoming first; otherwise the latest incoming (up to 5).
pub fn bodies_for_read_aloud<'a>(lines: &[SpokenLine<'a>]) -> Vec<&'a str> {
    let unread: Vec<&str> = lines
        .iter()
        .filter(|l| l.incoming && l.unread)
        .map(|l| l.body)
        .collect();
    if !unread.is_empty() {
        return unread;
    }
    let mut latest: Vec<&str> = lines
        .iter()
        .rev()
        .filter(|l| l.incoming)
        .take(5)
        .map(|l| l.body)
        .collect();
    latest.reverse();
    latest
}

/// Spoken script for TTS. `name` is the conversation's display name.
pub fn read_aloud_text<S: AsRef<str>>(name: &str, bodies: &[S]) -> String {
    let bodies: Vec<&str> = bodies
        .iter()
        .map(|b| b.as_ref().trim())
        .filter(|b| !b.is_empty())
        .collect();
    if bodies.is_empty() {
        return format!("No messages to read in the conversation with {name}.");
    }
    let mut s = if bodies.len() == 1 {
        format!("Message from {name}. ")
    } else {
        format!("Messages from {name}. ")
    };
    for (i, body) in bodies.iter().enumerate() {
        if i > 0 {
            s.push(' ');
        }
        s.push_str(body);
        if !body.ends_with(['.', '!', '?']) {
            s.push('.');
        }
    }
    s
}

/// The dictated reply, read back before the driver taps Send.
pub fn read_back_text(name: &str, text: &str) -> String {
    format!("Your reply to {name}: {text}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TtsEngine {
    SpdSay,
    EspeakNg,
    Espeak,
    Piper,
}

impl TtsEngine {
    pub fn program(self) -> &'static str {
        match self {
            Self::SpdSay => "spd-say",
            Self::EspeakNg => "espeak-ng",
            Self::Espeak => "espeak",
            Self::Piper => "piper",
        }
    }
}

/// Pick a TTS engine from the names of binaries that exist. Piper only
/// counts when a voice model and a wav player are also available.
pub fn pick_tts(
    bins: &[&str],
    piper_model: Option<&str>,
    player: Option<&str>,
) -> Option<TtsEngine> {
    let has = |n: &str| bins.contains(&n);
    if has("spd-say") {
        return Some(TtsEngine::SpdSay);
    }
    if has("espeak-ng") {
        return Some(TtsEngine::EspeakNg);
    }
    if has("espeak") {
        return Some(TtsEngine::Espeak);
    }
    if has("piper") && piper_model.is_some() && player.is_some() {
        return Some(TtsEngine::Piper);
    }
    None
}

/// How to run the engine. The text goes to its stdin, never into the
/// arguments, which every process on the phone can read.
pub struct TtsSpawn {
    pub program: String,
    pub args: Vec<String>,
    pub stdin_text: String,
}

pub fn tts_spawn(
    engine: TtsEngine,
    text: &str,
    piper_model: Option<&str>,
    player: Option<&str>,
) -> TtsSpawn {
    let (args, stdin_text) = match engine {
        TtsEngine::SpdSay => (
            vec!["--pipe-mode".into(), "--wait".into()],
            spd_say_lines(text),
        ),
        TtsEngine::EspeakNg | TtsEngine::Espeak => (Vec::new(), text.into()),
        TtsEngine::Piper => {
            return TtsSpawn {
                program: "sh".into(),
                args: vec![
                    "-c".into(),
                    // exec, so that stopping this process stops the player.
                    "piper --model \"$1\" --output_file \"$2\" && exec \"$3\" \"$2\"".into(),
                    "omamessages-piper".into(),
                    piper_model.unwrap_or("").into(),
                    piper_wav_path().display().to_string(),
                    player.unwrap_or("aplay").into(),
                ],
                stdin_text: text.into(),
            };
        }
    };
    TtsSpawn {
        program: engine.program().into(),
        args,
        stdin_text,
    }
}

/// `spd-say --pipe-mode` speaks its input line by line, cuts lines at
/// 16 KiB, and runs a line that starts with `!-!` as a Speech Dispatcher
/// command. A message must not be able to do that.
fn spd_say_lines(text: &str) -> String {
    const MAX: usize = 8000;
    let mut out = String::new();
    let mut line = String::new();
    let mut flush = |line: &mut String| {
        if line.starts_with("!-!") {
            out.push(' ');
        }
        out.push_str(line);
        out.push('\n');
        line.clear();
    };
    for word in text.split(|c: char| c.is_whitespace() || c.is_control()) {
        if word.is_empty() {
            continue;
        }
        if !line.is_empty() {
            if line.len() + 1 + word.len() > MAX {
                flush(&mut line);
            } else {
                line.push(' ');
            }
        }
        for c in word.chars() {
            if line.len() + c.len_utf8() > MAX {
                flush(&mut line);
            }
            line.push(c);
        }
    }
    if !line.is_empty() {
        flush(&mut line);
    }
    out
}

/// What else has to run to silence the engine once its process is gone.
/// Speech Dispatcher's daemon speaks on after `spd-say` dies, and
/// `--cancel` also drops the lines it has queued.
pub fn tts_cancel(engine: TtsEngine) -> Option<(&'static str, &'static [&'static str])> {
    match engine {
        TtsEngine::SpdSay => Some(("spd-say", &["--cancel"])),
        TtsEngine::EspeakNg | TtsEngine::Espeak | TtsEngine::Piper => None,
    }
}

/// Piper's speech, removed once it was played or stopped.
pub fn piper_wav_path() -> PathBuf {
    runtime_dir().join("omamessages-car.wav")
}

fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

pub fn pick_voice(bins: &[&str]) -> Option<&'static str> {
    bins.contains(&"voxtype").then_some("voxtype")
}

/// The path has to be in the same argument: `--file` alone means
/// voxtype's own configured file.
pub fn voice_start_args(output: &Path) -> Vec<String> {
    vec![
        "record".into(),
        "start".into(),
        "--no-osd".into(),
        format!("--file={}", output.display()),
    ]
}

pub const VOICE_STOP_ARGS: &[&str] = &["record", "stop"];
/// Drops the recording, or the transcription under way, without output.
pub const VOICE_CANCEL_ARGS: &[&str] = &["record", "cancel"];

pub fn voice_output_path() -> PathBuf {
    runtime_dir().join("omamessages-car-voice.txt")
}

/// The file in which voxtype's daemon says what it is doing.
pub fn voice_state_path() -> PathBuf {
    runtime_dir().join("voxtype/state")
}

/// Names of the well-known binaries that are executable on PATH.
pub fn binaries_on_path() -> Vec<String> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    [
        "spd-say",
        "espeak-ng",
        "espeak",
        "piper",
        "voxtype",
        "aplay",
        "pw-play",
        "paplay",
    ]
    .into_iter()
    .filter(|n| bin_on_path(n, &path))
    .map(str::to_string)
    .collect()
}

pub fn bin_on_path(name: &str, path: &OsStr) -> bool {
    std::env::split_paths(path).any(|dir| executable(&dir.join(name)))
}

fn executable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

pub fn piper_model_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PIPER_MODEL") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    [
        "/usr/share/piper-voices/en/en_US/lessac/medium/en_US-lessac-medium.onnx",
        "/usr/share/piper/en_US-lessac-medium.onnx",
    ]
    .into_iter()
    .map(PathBuf::from)
    .find(|p| p.is_file())
}

pub fn audio_player() -> Option<&'static str> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    ["aplay", "pw-play", "paplay"]
        .into_iter()
        .find(|n| bin_on_path(n, &path))
}

pub fn detect_tts() -> Option<TtsEngine> {
    let bins = binaries_on_path();
    let names: Vec<&str> = bins.iter().map(String::as_str).collect();
    let model = piper_model_path();
    pick_tts(
        &names,
        model.as_deref().and_then(|p| p.to_str()),
        audio_player(),
    )
}

pub fn detect_voice() -> Option<&'static str> {
    let bins = binaries_on_path();
    let names: Vec<&str> = bins.iter().map(String::as_str).collect();
    pick_voice(&names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn window_title_and_actions_are_stable() {
        assert_eq!(TITLE, "Messages (Car)");
        assert_eq!(CSS_CLASS, "car-window");
        assert_eq!(ACTION_OPEN, "open-car-window");
        assert_eq!(ACTION_CLOSE, "close-car-window");
        assert!(CSS.contains(".car-window"));
        assert!(CSS.contains("min-height: 64px"));
    }

    #[test]
    fn two_windows_quit_only_when_both_close() {
        let mut w = WindowSet::default();
        assert!(w.should_quit());
        assert!(w.surfaces_to_sync().is_empty());

        w = w.open_car();
        assert!(!w.should_quit());
        assert_eq!(w.surfaces_to_sync(), ["car"]);
        w = w.close_car();
        assert!(w.should_quit());

        w = w.open_phone();
        w = w.open_car();
        assert_eq!(w.surfaces_to_sync(), ["phone", "car"]);
        w = w.close_car();
        assert!(!w.should_quit());
        assert_eq!(w.surfaces_to_sync(), ["phone"]);
        w = w.close_phone();
        assert!(w.should_quit());

        w = WindowSet {
            phone: true,
            car: true,
        };
        w = w.close_phone();
        assert!(!w.should_quit());
        assert_eq!(w.surfaces_to_sync(), ["car"]);
        w = w.close_car();
        assert!(w.should_quit());
    }

    #[test]
    fn opening_car_does_not_close_phone() {
        let w = WindowSet::default().open_phone().open_car();
        assert!(w.phone && w.car);
        assert!(w.close_car().phone);
        assert!(w.close_phone().car);
    }

    #[test]
    fn unread_threads_sort_ahead_of_recent_read() {
        assert_eq!(cmp_car_list(2, 10, 0, 99), Ordering::Less);
        assert_eq!(cmp_car_list(0, 99, 1, 1), Ordering::Greater);
        assert_eq!(cmp_car_list(1, 50, 3, 80), Ordering::Greater);
        assert_eq!(cmp_car_list(0, 20, 0, 10), Ordering::Less);
    }

    #[test]
    fn quick_replies_are_the_driving_set() {
        assert_eq!(
            QUICK_REPLIES,
            [
                "On my way",
                "Driving — call you soon",
                "Running 10 min late",
                "Sounds good",
            ]
        );
        for r in QUICK_REPLIES {
            assert!(!r.is_empty());
            assert!(r.chars().count() < 40, "a glanceable tap target");
        }
    }

    #[test]
    fn read_aloud_prefers_unread_incoming() {
        let lines = [
            SpokenLine {
                incoming: true,
                unread: false,
                body: "old",
            },
            SpokenLine {
                incoming: false,
                unread: false,
                body: "you: later",
            },
            SpokenLine {
                incoming: true,
                unread: true,
                body: "are you close?",
            },
            SpokenLine {
                incoming: true,
                unread: true,
                body: "need milk",
            },
        ];
        assert_eq!(
            bodies_for_read_aloud(&lines),
            ["are you close?", "need milk"]
        );
    }

    #[test]
    fn read_aloud_falls_back_to_latest_incoming() {
        let lines = [
            SpokenLine {
                incoming: true,
                unread: false,
                body: "one",
            },
            SpokenLine {
                incoming: false,
                unread: false,
                body: "mine",
            },
            SpokenLine {
                incoming: true,
                unread: false,
                body: "two",
            },
        ];
        assert_eq!(bodies_for_read_aloud(&lines), ["one", "two"]);
        assert!(bodies_for_read_aloud(&[]).is_empty());
        let only_out = [SpokenLine {
            incoming: false,
            unread: false,
            body: "hi",
        }];
        assert!(bodies_for_read_aloud(&only_out).is_empty());
    }

    #[test]
    fn read_aloud_text_skips_empty_and_punctuates() {
        assert_eq!(
            read_aloud_text::<&str>("Sam Rivera", &[]),
            "No messages to read in the conversation with Sam Rivera."
        );
        assert_eq!(
            read_aloud_text("Sam Rivera", &["On the porch"]),
            "Message from Sam Rivera. On the porch."
        );
        assert_eq!(
            read_aloud_text("Sam Rivera", &["Hi!", "All good."]),
            "Messages from Sam Rivera. Hi! All good."
        );
        assert_eq!(
            read_aloud_text("Sam Rivera", &["", "Hi!", " "]),
            "Message from Sam Rivera. Hi!"
        );
    }

    #[test]
    fn tts_prefers_spd_say_then_espeak_then_piper() {
        assert_eq!(
            pick_tts(&["piper", "spd-say", "espeak-ng"], Some("m"), Some("aplay")),
            Some(TtsEngine::SpdSay)
        );
        assert_eq!(
            pick_tts(&["espeak-ng", "espeak"], None, None),
            Some(TtsEngine::EspeakNg)
        );
        assert_eq!(pick_tts(&["espeak"], None, None), Some(TtsEngine::Espeak));
        assert_eq!(
            pick_tts(&["piper"], Some("/v.onnx"), Some("aplay")),
            Some(TtsEngine::Piper)
        );
        assert_eq!(pick_tts(&["piper"], None, Some("aplay")), None);
        assert_eq!(pick_tts(&["cat", "bash"], None, None), None);
    }

    #[test]
    fn no_engine_gets_the_text_as_an_argument() {
        for engine in [
            TtsEngine::SpdSay,
            TtsEngine::EspeakNg,
            TtsEngine::Espeak,
            TtsEngine::Piper,
        ] {
            let s = tts_spawn(engine, "hello there", Some("/voice.onnx"), Some("aplay"));
            assert_eq!(s.stdin_text.trim_end(), "hello there", "{engine:?}");
            assert!(!s.args.iter().any(|a| a.contains("hello")), "{engine:?}");
        }
        let s = tts_spawn(TtsEngine::SpdSay, "hello", None, None);
        assert_eq!(s.program, "spd-say");
        assert_eq!(s.args, ["--pipe-mode", "--wait"]);
        let s = tts_spawn(
            TtsEngine::Piper,
            "hello",
            Some("/voice.onnx"),
            Some("aplay"),
        );
        assert_eq!(s.program, "sh");
        assert!(s.args.contains(&"/voice.onnx".into()));
    }

    #[test]
    fn a_message_cannot_run_speech_dispatcher_commands() {
        assert_eq!(
            spd_say_lines("Message from Sam.\n!-!SET self RATE 100\r\nbye\0"),
            "Message from Sam. !-!SET self RATE 100 bye\n"
        );
        assert_eq!(spd_say_lines("!-!STOP all"), " !-!STOP all\n");
        assert_eq!(spd_say_lines(" \n "), "");

        let long = format!("{} !-!STOP {}", "a".repeat(7999), "é".repeat(9000));
        let lines = spd_say_lines(&long);
        assert!(lines.lines().count() > 2);
        for l in lines.lines() {
            assert!(l.len() < 16_384);
            assert!(!l.starts_with("!-!"));
        }
        let letters = |s: &str| s.chars().filter(|c| !c.is_whitespace()).count();
        assert_eq!(letters(&lines), letters(&long));
    }

    #[test]
    fn stopping_speech_dispatcher_cancels_its_queue() {
        assert_eq!(
            tts_cancel(TtsEngine::SpdSay),
            Some(("spd-say", &["--cancel"][..]))
        );
        assert_eq!(tts_cancel(TtsEngine::EspeakNg), None);
    }

    #[test]
    fn voice_reply_uses_voxtypes_file_output() {
        assert_eq!(pick_voice(&["voxtype", "espeak-ng"]), Some("voxtype"));
        assert_eq!(pick_voice(&["espeak-ng"]), None);
        assert_eq!(
            voice_start_args(Path::new("/run/user/1000/voice.txt")),
            [
                "record",
                "start",
                "--no-osd",
                "--file=/run/user/1000/voice.txt"
            ]
        );
        assert_eq!(VOICE_STOP_ARGS, ["record", "stop"]);
        assert_eq!(VOICE_CANCEL_ARGS, ["record", "cancel"]);
        assert!(voice_state_path().ends_with("voxtype/state"));
    }

    #[test]
    fn labels_count_messages_without_quoting_them() {
        assert_eq!(unread_label(0), "No new messages");
        assert_eq!(unread_label(1), "1 new message");
        assert_eq!(unread_label(3), "3 new messages");
        assert_eq!(locked_title(true), "New message");
        assert_eq!(locked_title(false), "No new messages");
    }

    #[test]
    fn bin_on_path_finds_an_executable() {
        let dir = std::env::temp_dir().join("omamessages-car-bin-test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("spd-say");
        fs::write(&fake, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(bin_on_path("spd-say", dir.as_os_str()));
        assert!(!bin_on_path("voxtype", dir.as_os_str()));
        let _ = fs::remove_dir_all(&dir);
    }
}
