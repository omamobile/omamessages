// SPDX-License-Identifier: GPL-3.0-or-later
//! The car window itself, with real widgets, a fake agent on a private
//! bus, and stand-ins for `voxtype`, `spd-say` and Hyprland's socket.
//! Needs a headless compositor, so `cargo test` skips it:
//! `scripts/car-ui-test.sh` runs it.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use omatel_store::{Direction, MessageState, NewIncoming, NewMms, NewPart};

use super::*;

const SAM: &str = "+12025550101";
const ALEX: &str = "+12025550100";

const VOXTYPE: &str = r#"#!/bin/sh
state="$XDG_RUNTIME_DIR/voxtype/state"
echo "$*" >>"$FAKE_DIR/voxtype.log"
case "$2" in
  start)
    for a; do case "$a" in --file=*) echo "${a#--file=}" >"$FAKE_DIR/out" ;; esac; done
    (sleep 0.3; echo recording >"$state") & ;;
  stop)
    (sleep 0.3; echo transcribing >"$state"; sleep 0.5
     cat "$FAKE_DIR/words" >"$(cat "$FAKE_DIR/out")"; echo idle >"$state") & ;;
  cancel) echo idle >"$state" ;;
esac
"#;

const SPD_SAY: &str = r#"#!/bin/sh
echo "$*" >>"$FAKE_DIR/spd-say.log"
[ "$1" = --cancel ] && exit 0
cat >>"$FAKE_DIR/spoken"
exec sleep "$(cat "$FAKE_DIR/speech-seconds")"
"#;

#[derive(Default)]
struct Calls {
    sent: Vec<(i64, String)>,
    read: Vec<i64>,
}

struct Agent(Arc<Mutex<Calls>>);

/// Sending "MMS down" fails the way it does without mmsd-tng.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.omamobile.Messages1.Error")]
enum AgentError {
    #[zbus(error)]
    ZBus(zbus::Error),
    MmsUnavailable(String),
}

#[zbus::interface(name = "org.omamobile.Messages1")]
impl Agent {
    fn send_to_conversation(&self, conversation: i64, text: String) -> Result<i64, AgentError> {
        let down = text == "MMS down";
        self.0.lock().unwrap().sent.push((conversation, text));
        if down {
            return Err(AgentError::MmsUnavailable("not running".into()));
        }
        Ok(1)
    }
    #[zbus(property)]
    fn mms_available(&self) -> bool {
        true
    }
    fn mark_read(&self, conversation: i64) {
        self.0.lock().unwrap().read.push(conversation);
    }
}

fn pump(what: &str, mut until: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    let context = glib::MainContext::default();
    while !until() {
        assert!(Instant::now() < end, "timed out: {what}");
        if !context.iteration(false) {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

fn pump_for(ms: u64) {
    let end = Instant::now() + Duration::from_millis(ms);
    pump("waiting", || Instant::now() >= end);
}

fn tap(button: &gtk::Button) {
    assert!(
        button.is_visible() && button.is_sensitive(),
        "a dead button"
    );
    button.emit_clicked();
}

/// Every label under `w`, shown or not.
fn texts(w: &gtk::Widget, out: &mut String) {
    if let Some(l) = w.downcast_ref::<gtk::Label>() {
        out.push_str(&l.label());
        out.push('\n');
    }
    let mut child = w.first_child();
    while let Some(c) = child {
        texts(&c, out);
        child = c.next_sibling();
    }
}

fn window_text(car: &CarWindow) -> String {
    let mut s = String::new();
    texts(car.window.upcast_ref(), &mut s);
    s
}

struct World {
    ui: Rc<Ui>,
    car: Rc<CarWindow>,
    dir: PathBuf,
    calls: Arc<Mutex<Calls>>,
    locked: Arc<AtomicBool>,
    at: Cell<i64>,
}

impl World {
    fn log(&self, name: &str) -> String {
        fs::read_to_string(self.dir.join(name)).unwrap_or_default()
    }

    fn clear_logs(&self) {
        for name in ["voxtype.log", "spd-say.log", "spoken"] {
            let _ = fs::remove_file(self.dir.join(name));
        }
        *self.calls.lock().unwrap() = Calls::default();
    }

    fn receive(&self, number: &str, body: &str) -> i64 {
        self.at.set(self.at.get() + 1000);
        let conv = self
            .ui
            .store
            .insert_incoming(&NewIncoming {
                address: number,
                raw_number: number,
                body,
                sent_at: Some(self.at.get()),
                fallback_key: "",
                received_at: Some(self.at.get()),
            })
            .unwrap()
            .unwrap()
            .0;
        self.ui.refresh_all();
        conv
    }

    fn unread(&self, conv: i64) -> i64 {
        self.ui.store.conversation(conv).unwrap().unwrap().unread
    }

    fn sent(&self) -> Vec<(i64, String)> {
        self.calls.lock().unwrap().sent.clone()
    }

    fn lock(&self, locked: bool, hidden: bool) {
        self.locked.store(locked, Ordering::SeqCst);
        if locked == hidden {
            pump("the lock is noticed", || {
                self.car.session.borrow().hidden() == hidden
            });
        } else {
            pump_for(1200);
            assert_eq!(self.car.session.borrow().hidden(), hidden);
        }
    }

    fn listen(&self) {
        tap(&self.car.voice);
        pump("voxtype listens", || {
            matches!(
                self.car.session.borrow().voice(),
                Voice::Recording {
                    phase: Phase::Listening,
                    ..
                }
            )
        });
    }

    fn dictate(&self, words: &str) {
        fs::write(self.dir.join("words"), words).unwrap();
        self.listen();
        tap(&self.car.voice);
        pump("the words arrive", || {
            matches!(self.car.session.borrow().voice(), Voice::Review(_))
        });
    }

    /// Screenshots, when the script asks for them.
    fn shot(&self, name: &str) {
        let Some(dir) = std::env::var_os("OMAMESSAGES_SHOTS") else {
            return;
        };
        pump_for(500);
        let size = std::env::var("OMAMESSAGES_SHOT_SIZE").unwrap_or_default();
        let path = Path::new(&dir).join(format!("{name}-{size}.png"));
        self.ui.render_png(&path).unwrap();
    }
}

fn world() -> World {
    assert!(
        std::env::var_os("OMAMESSAGES_UI_TEST").is_some(),
        "run scripts/car-ui-test.sh: this test opens a window"
    );
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
    let dir = runtime.join("fake");
    let bin = dir.join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(runtime.join("voxtype")).unwrap();
    for (name, text) in [("voxtype", VOXTYPE), ("spd-say", SPD_SAY)] {
        fs::write(bin.join(name), text).unwrap();
        fs::set_permissions(bin.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(dir.join("speech-seconds"), "0").unwrap();
    let path = std::env::var("PATH").unwrap();
    std::env::set_var("PATH", format!("{}:{path}", bin.display()));
    std::env::set_var("FAKE_DIR", &dir);

    let locked = Arc::new(AtomicBool::new(false));
    let hypr = runtime.join("hypr/test");
    fs::create_dir_all(&hypr).unwrap();
    let listener = UnixListener::bind(hypr.join(".socket.sock")).unwrap();
    let answer = locked.clone();
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let mut s = s.unwrap();
            let _ = s.read(&mut [0; 64]);
            let _ = write!(s, "{{\"locked\": {}}}", answer.load(Ordering::SeqCst));
        }
    });

    let calls = Arc::new(Mutex::new(Calls::default()));
    let agent = zbus::blocking::connection::Builder::session()
        .unwrap()
        .serve_at(omatel_api::MESSAGES_PATH, Agent(calls.clone()))
        .unwrap()
        .name(omatel_api::MESSAGES_NAME)
        .unwrap()
        .build()
        .unwrap();
    std::mem::forget(agent);

    let app = adw::Application::builder()
        .application_id("org.omamobile.Messages.CarTest")
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let ui = Ui::build(&app);
    // As if the phone window were open, so closing the car doesn't quit.
    ui.surfaces.set(ui.surfaces.get().open_phone());
    ui.script_car.set(true);
    ui.open_car_window();
    let car = ui.car.borrow().clone().unwrap();
    World {
        ui,
        car,
        dir,
        calls,
        locked,
        at: Cell::new(omatel_store::now_ms() - 600_000),
    }
}

#[test]
#[ignore = "opens a window: run scripts/car-ui-test.sh"]
fn the_car_window() {
    let w = world();
    let (ui, car) = (&w.ui, &w.car);
    let sam = w.receive(SAM, "Secret plan alpha");
    w.receive(SAM, "Secret plan bravo");
    let alex = w.receive(ALEX, "Secret plan charlie");

    // Nothing shows before the lock is known.
    assert_eq!(car.root.visible_child_name().as_deref(), Some("locked"));
    assert!(!window_text(car).contains("555"));
    pump("unlocked", || !car.session.borrow().hidden());
    pump("the agent is up", || ui.service.get());

    // Senders and counts, never message text.
    ui.car_open_thread(sam);
    let text = window_text(car);
    assert!(text.contains("555-0101") && text.contains("2 new messages"));
    assert!(!text.contains("Secret"));

    // Open, then Read Aloud: both unread messages, over stdin.
    assert_eq!(w.unread(sam), 2, "opening is not reading");
    ui.car_read_aloud();
    pump("both were read aloud", || w.unread(sam) == 0);
    let spoken = w.log("spoken");
    assert!(spoken.contains("Secret plan alpha") && spoken.contains("Secret plan bravo"));
    assert!(!w.log("spd-say.log").contains("Secret"));
    pump("the agent is told", || {
        w.calls.lock().unwrap().read == [sam]
    });

    // Stop silences the daemon too, and what wasn't heard stays unread.
    w.clear_logs();
    fs::write(w.dir.join("speech-seconds"), "30").unwrap();
    ui.car_open_thread(alex);
    ui.car_read_aloud();
    pump("speaking", || w.log("spoken").contains("charlie"));
    w.shot("14-car-reading");
    tap(&car.read_aloud);
    assert!(car.speech.borrow().is_none());
    pump("speech is canceled", || {
        w.log("spd-say.log").contains("--cancel")
    });
    assert_eq!(w.unread(alex), 1);
    fs::write(w.dir.join("speech-seconds"), "0").unwrap();

    // Done survives a message that arrives; nothing goes out unconfirmed.
    w.clear_logs();
    ui.car_open_thread(sam);
    w.listen();
    w.receive(ALEX, "Secret plan delta");
    w.receive(SAM, "Secret plan echo");
    assert!(car.voice.is_visible() && car.voice.is_sensitive());
    w.shot("15-car-listening");
    fs::write(w.dir.join("words"), "Two minutes away\n").unwrap();
    tap(&car.voice);
    pump("the words arrive", || car.send.is_visible());
    assert!(w.log("voxtype.log").contains(&format!(
        "record start --no-osd --file={}",
        car::voice_output_path().display()
    )));
    assert_eq!(car.draft.label(), "Two minutes away");
    assert_eq!(car.draft_to.label(), "Your reply to (202) 555-0101");
    pump("the reply is read back", || {
        w.log("spoken").contains("Two minutes away")
    });
    w.shot("16-car-review");
    pump_for(1000);
    assert!(w.sent().is_empty(), "sent without a tap");
    tap(&car.send);
    pump("sent", || !w.sent().is_empty());
    assert_eq!(w.sent(), [(sam, "Two minutes away".to_string())]);
    assert!(!car.send.is_visible());

    // Cancel and Try Again.
    w.dictate("Wrong words");
    tap(&car.retry);
    pump("listening again", || car.session.borrow().listening());
    pump_for(500);
    tap(&car.cancel);
    pump("canceled", || {
        w.log("voxtype.log").contains("record cancel")
    });
    assert!(*car.session.borrow().voice() == Voice::Idle);
    pump_for(300);

    // Another conversation cancels the recording: no words reach it.
    w.clear_logs();
    w.listen();
    ui.car_open_thread(alex);
    pump("canceled", || {
        w.log("voxtype.log").contains("record cancel")
    });
    pump_for(1200);
    assert!(*car.session.borrow().voice() == Voice::Idle);
    w.dictate("For Alex");
    ui.car_open_thread(sam);
    assert!(!car.send.is_visible());
    ui.car_send_draft();
    pump_for(500);
    assert!(w.sent().is_empty());

    // Locked: only that there is a new message, and nothing is sent.
    w.dictate("For Sam");
    w.lock(true, true);
    let text = window_text(car);
    assert!(text.contains("New message"));
    for private in ["555", "Secret", "For Sam"] {
        assert!(!text.contains(private), "{private} shows on a locked phone");
    }
    w.shot("17-car-locked");
    w.clear_logs();
    ui.car_send_draft();
    ui.car_quick_reply("On my way");
    ui.car_read_aloud();
    pump_for(500);
    assert!(w.sent().is_empty());
    assert!(w.log("spoken").is_empty());
    w.lock(false, false);
    assert_eq!(car.draft.label(), "For Sam", "kept for the unlock");
    // A lock the window hasn't noticed yet still stops the send.
    w.locked.store(true, Ordering::SeqCst);
    ui.car_send_draft();
    pump("the send is refused", || car.session.borrow().hidden());
    assert!(w.sent().is_empty());
    w.lock(false, false);
    assert_eq!(car.draft.label(), "For Sam");
    tap(&car.cancel);

    // The owner allows sender and text on the lock screen.
    let config = omatel_api::settings::path();
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, "lockscreen_details = true\n").unwrap();
    w.lock(true, false);
    tap(&car.quick[0]);
    pump("sent", || w.sent() == [(sam, "On my way".to_string())]);
    fs::remove_file(&config).unwrap();
    w.lock(false, false);
    pump_for(1200);

    // A group: a picture is announced with who sent it, and replies need
    // MMS.
    w.clear_logs();
    let members = [ALEX, SAM].map(|n| (n.to_string(), n.to_string()));
    let group = ui.store.conversation_for_members(&members).unwrap();
    ui.store
        .insert_mms(
            &NewMms {
                conversation: group,
                direction: Direction::In,
                sender: ALEX,
                body: "",
                at: omatel_store::now_ms(),
                sent_at: None,
                state: MessageState::Received,
                mms_path: "/mms/1",
            },
            &[NewPart {
                mime: "image/png".into(),
                file: "parts/1/a.png".into(),
                size: 10,
            }],
        )
        .unwrap();
    pump("MMS is known", || ui.mms.get());
    ui.car_open_thread(group);
    assert_eq!(car.title.subtitle(), "2 people");
    tap(&car.read_aloud);
    pump("the picture was announced", || w.unread(group) == 0);
    assert!(w.log("spoken").contains("(202) 555-0100: Picture"));
    w.dictate("MMS down");
    tap(&car.send);
    pump("the agent has it", || !w.sent().is_empty());
    pump_for(500);
    assert_eq!(w.sent().len(), 1);
    assert!(
        !car.send.is_visible(),
        "kept as Not sent, not offered twice"
    );
    ui.set_mms(false);
    assert!(!car.voice.is_sensitive() && !car.quick[0].is_sensitive());
    assert!(car.status.label().contains("need MMS"));
    w.shot("18-car-group-no-mms");
    ui.car_open_thread(sam);
    assert!(car.voice.is_sensitive(), "one-to-one still goes as SMS");
    ui.set_mms(true);

    // close-car-window turns the microphone off.
    w.clear_logs();
    w.listen();
    ui.app.activate_action(car::ACTION_CLOSE, None);
    pump("canceled", || {
        w.log("voxtype.log").contains("record cancel")
    });
    assert!(!car.window.is_visible());
    assert!(!window_text(car).contains("555"));

    // So does the window's own close button, and it opens again.
    ui.open_car_window();
    pump("open again", || !car.session.borrow().hidden());
    w.clear_logs();
    w.listen();
    car.window.close();
    pump("canceled", || {
        w.log("voxtype.log").contains("record cancel")
    });
    assert!(w.sent().is_empty());
}
