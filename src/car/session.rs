// SPDX-License-Identifier: GPL-3.0-or-later
//! What the car window is doing: the open conversation, which messages
//! were heard, the voice reply under way and whether the lock hides it
//! all. No GTK here, so the rules that keep a reply from reaching the
//! wrong person are tested without a display.

use std::collections::HashSet;
use std::time::Duration;

use omatel_store::{Direction, Message, MessageStore};

use super::{bodies_for_read_aloud, SpokenLine};
use crate::format;

/// Messages loaded for Read Aloud, more when there are more unread ones.
const PAGE: usize = 24;
/// How long voxtype has to start listening.
const START_TIMEOUT: Duration = Duration::from_secs(4);
/// How long it has to turn the recording into text.
const TRANSCRIBE_TIMEOUT: Duration = Duration::from_secs(90);
/// Looks at an empty transcript, once voxtype is idle, before giving up.
const READ_TRIES: u32 = 5;

/// What voxtype's state file says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vox {
    Idle,
    Recording,
    Transcribing,
}

impl Vox {
    /// A missing or empty state file is idle.
    pub fn parse(text: &str) -> Self {
        match text.split_whitespace().next() {
            Some("recording" | "streaming") => Self::Recording,
            Some("transcribing" | "outputting") => Self::Transcribing,
            _ => Self::Idle,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// `record start` was accepted; voxtype isn't recording yet.
    Starting,
    Listening,
    /// Done was tapped, or voxtype stopped by itself.
    Transcribing,
}

/// Dictated words waiting for the driver's Send, for this conversation only.
#[derive(Clone, PartialEq, Eq)]
pub struct Draft {
    pub conv: i64,
    pub text: String,
}

#[derive(Clone, PartialEq, Eq)]
pub enum Voice {
    Idle,
    Recording {
        /// The conversation open when the recording began.
        conv: i64,
        phase: Phase,
        /// When the phase began, on the caller's clock.
        since: Duration,
        /// Done was tapped before voxtype began to listen.
        stop_early: bool,
        reads: u32,
    },
    Review(Draft),
}

/// What the window does after looking at voxtype's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Wait,
    /// The phase changed: update the buttons.
    Changed,
    /// Run `voxtype record stop`.
    Stop,
    /// The words are ready to check.
    Review,
    /// Nothing was heard.
    Empty,
    /// voxtype never listened, or never finished: cancel the recording.
    GaveUp,
}

/// Messages to read aloud.
pub struct Reading {
    pub conv: i64,
    /// The unread ones among them.
    pub unread: Vec<i64>,
    pub bodies: Vec<String>,
}

pub struct Session {
    selected: Option<i64>,
    /// Asked for while hidden; opened once the phone is unlocked.
    pending: Option<i64>,
    /// Unread messages of the open conversation already read aloud.
    heard: HashSet<i64>,
    voice: Voice,
    hidden: bool,
}

impl Default for Session {
    /// Hidden until the first answer about the lock.
    fn default() -> Self {
        Self {
            selected: None,
            pending: None,
            heard: HashSet::new(),
            voice: Voice::Idle,
            hidden: true,
        }
    }
}

impl Session {
    pub fn selected(&self) -> Option<i64> {
        self.selected
    }

    pub fn hidden(&self) -> bool {
        self.hidden
    }

    pub fn voice(&self) -> &Voice {
        &self.voice
    }

    /// The microphone is on, or about to be.
    pub fn listening(&self) -> bool {
        matches!(
            self.voice,
            Voice::Recording {
                phase: Phase::Starting | Phase::Listening,
                ..
            }
        )
    }

    /// Voice Reply needs a way to send; Done must always work.
    pub fn voice_button_enabled(&self, can_reply: bool) -> bool {
        match self.voice {
            Voice::Idle => can_reply,
            Voice::Recording { .. } => self.listening(),
            Voice::Review(_) => false,
        }
    }

    /// Open a conversation. False when the lock hides messages: it opens
    /// after the unlock. Call `drop_voice` first when `leaves` says so.
    pub fn open(&mut self, conv: i64) -> bool {
        if self.hidden {
            self.pending = Some(conv);
            return false;
        }
        if self.selected != Some(conv) {
            self.voice = Voice::Idle;
            self.heard.clear();
            self.selected = Some(conv);
        }
        true
    }

    /// Whether opening `conv` leaves a voice reply to someone else.
    pub fn leaves_voice(&self, conv: i64) -> bool {
        !self.hidden && self.selected != Some(conv) && self.voice != Voice::Idle
    }

    pub fn deselect(&mut self) {
        self.selected = None;
        self.voice = Voice::Idle;
        self.heard.clear();
    }

    /// Hide or show everything. Returns the conversation to open now.
    /// Words already waiting for Send are kept, out of sight.
    pub fn set_hidden(&mut self, hidden: bool) -> Option<i64> {
        self.hidden = hidden;
        if hidden {
            None
        } else {
            self.pending.take()
        }
    }

    // ---- voice reply -------------------------------------------------------

    /// The conversation a new recording would answer, if one may start.
    pub fn can_record(&self) -> Option<i64> {
        self.selected
            .filter(|_| !self.hidden && !matches!(self.voice, Voice::Recording { .. }))
    }

    /// `record start` was accepted for the open conversation.
    pub fn recording_started(&mut self, now: Duration) {
        if let Some(conv) = self.can_record() {
            self.voice = Voice::Recording {
                conv,
                phase: Phase::Starting,
                since: now,
                stop_early: false,
                reads: 0,
            };
        }
    }

    /// Done was tapped. True: run `voxtype record stop` now.
    pub fn done(&mut self, now: Duration) -> bool {
        let Voice::Recording {
            phase,
            since,
            stop_early,
            ..
        } = &mut self.voice
        else {
            return false;
        };
        match phase {
            Phase::Starting => {
                *stop_early = true;
                false
            }
            Phase::Listening => {
                *phase = Phase::Transcribing;
                *since = now;
                true
            }
            Phase::Transcribing => false,
        }
    }

    /// Forget the voice reply. True: voxtype is still working on it, so
    /// run `voxtype record cancel`.
    pub fn drop_voice(&mut self) -> bool {
        matches!(
            std::mem::replace(&mut self.voice, Voice::Idle),
            Voice::Recording { .. }
        )
    }

    /// Follow voxtype's state file. The transcript is read only once
    /// voxtype is idle again: `record stop` returns long before the text
    /// is written.
    pub fn poll(&mut self, vox: Vox, now: Duration, transcript: impl FnOnce() -> String) -> Step {
        let Voice::Recording {
            conv,
            phase,
            since,
            stop_early,
            reads,
        } = &mut self.voice
        else {
            return Step::Wait;
        };
        let waited = now.saturating_sub(*since);
        match (*phase, vox) {
            (Phase::Starting, Vox::Recording) => {
                *since = now;
                if *stop_early {
                    *phase = Phase::Transcribing;
                    return Step::Stop;
                }
                *phase = Phase::Listening;
                return Step::Changed;
            }
            (Phase::Starting | Phase::Listening, Vox::Transcribing) => {
                *phase = Phase::Transcribing;
                *since = now;
                return Step::Changed;
            }
            (Phase::Listening, Vox::Recording) => return Step::Wait,
            (Phase::Transcribing, Vox::Recording | Vox::Transcribing) => {
                if waited >= TRANSCRIBE_TIMEOUT {
                    self.voice = Voice::Idle;
                    return Step::GaveUp;
                }
                return Step::Wait;
            }
            (_, Vox::Idle) => {}
        }
        let text = transcript().trim().to_string();
        if !text.is_empty() {
            self.voice = Voice::Review(Draft { conv: *conv, text });
            return Step::Review;
        }
        if *phase == Phase::Starting {
            if waited < START_TIMEOUT {
                return Step::Wait;
            }
            self.voice = Voice::Idle;
            return Step::GaveUp;
        }
        *reads += 1;
        if *reads < READ_TRIES {
            return Step::Wait;
        }
        self.voice = Voice::Idle;
        Step::Empty
    }

    /// Send was tapped: the words and who they are for. The only way
    /// dictated words leave this module.
    pub fn take_draft(&mut self) -> Option<Draft> {
        if self.hidden {
            return None;
        }
        match std::mem::replace(&mut self.voice, Voice::Idle) {
            Voice::Review(d) => Some(d),
            other => {
                self.voice = other;
                None
            }
        }
    }

    /// Sending failed: put the words back, unless the driver moved on.
    pub fn restore_draft(&mut self, draft: Draft) {
        if self.voice == Voice::Idle && self.selected == Some(draft.conv) {
            self.voice = Voice::Review(draft);
        }
    }

    // ---- read aloud --------------------------------------------------------

    /// What Read Aloud reads: every unread message not heard yet, else the
    /// latest few. None without an open conversation, or while hidden.
    /// `name_for` names the sender of a group's message by number.
    pub fn reading(
        &self,
        store: &MessageStore,
        name_for: impl Fn(&str) -> String,
    ) -> Option<Reading> {
        let conv = self.selected.filter(|_| !self.hidden)?;
        let msgs = load_unread(store, conv);
        let fresh = |m: &Message| unread(m) && !self.heard.contains(&m.id);
        let spoken: Vec<String> = msgs.iter().map(|m| spoken(store, m, &name_for)).collect();
        let lines: Vec<SpokenLine<'_>> = msgs
            .iter()
            .zip(&spoken)
            .map(|(m, body)| SpokenLine {
                incoming: m.direction == Direction::In,
                unread: fresh(m),
                body,
            })
            .collect();
        Some(Reading {
            conv,
            unread: msgs.iter().filter(|m| fresh(m)).map(|m| m.id).collect(),
            bodies: bodies_for_read_aloud(&lines)
                .into_iter()
                .map(str::to_string)
                .collect(),
        })
    }

    /// `reading` was read to the end. True: nothing unread is left
    /// unheard, so the conversation can be marked read. (Marking covers a
    /// whole conversation, and one message may have arrived meanwhile.)
    pub fn finished_reading(&mut self, store: &MessageStore, reading: &Reading) -> bool {
        if self.selected != Some(reading.conv) || reading.unread.is_empty() {
            return false;
        }
        self.heard.extend(&reading.unread);
        load_unread(store, reading.conv)
            .iter()
            .filter(|m| unread(m))
            .all(|m| self.heard.contains(&m.id))
    }
}

/// A message in words: an MMS without text says what it carries, and one
/// in a group who wrote it. Never empty, because a message that is skipped
/// would still be marked read.
fn spoken(store: &MessageStore, m: &Message, name_for: impl Fn(&str) -> String) -> String {
    let mut text = m.body.trim().to_string();
    if text.is_empty() {
        let parts = store.parts(m.id).unwrap_or_default();
        let mimes: Vec<&str> = parts.iter().map(|p| p.mime.as_str()).collect();
        text = match format::parts_stand_in(&mimes) {
            "" => "A message without text".into(),
            what => what.into(),
        };
    }
    if m.sender.is_empty() {
        text
    } else {
        format!("{}: {text}", name_for(&m.sender))
    }
}

fn unread(m: &Message) -> bool {
    m.direction == Direction::In && !m.read
}

/// The latest messages, far enough back to hold every unread one.
fn load_unread(store: &MessageStore, conv: i64) -> Vec<Message> {
    let expected = match store.conversation(conv) {
        Ok(Some(c)) => usize::try_from(c.unread).unwrap_or(0),
        _ => 0,
    };
    let mut limit = PAGE;
    loop {
        let msgs = store.messages(conv, limit, None).unwrap_or_default();
        if msgs.len() < limit || msgs.iter().filter(|m| unread(m)).count() >= expected {
            return msgs;
        }
        limit *= 4;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omatel_store::{MessageState, NewIncoming, NewMms, NewPart};

    const T0: Duration = Duration::from_secs(100);
    const SAM: i64 = 1;
    const ALEX: i64 = 2;

    fn later(ms: u64) -> Duration {
        T0 + Duration::from_millis(ms)
    }

    fn unread_transcript() -> String {
        panic!("the transcript was read before voxtype finished")
    }

    fn unlocked() -> Session {
        let mut s = Session::default();
        s.set_hidden(false);
        s
    }

    fn listening_to(conv: i64) -> Session {
        let mut s = unlocked();
        assert!(s.open(conv));
        s.recording_started(T0);
        assert_eq!(s.poll(Vox::Recording, T0, unread_transcript), Step::Changed);
        s
    }

    fn dictated(conv: i64, words: &str) -> Session {
        let mut s = listening_to(conv);
        assert!(s.done(T0));
        assert_eq!(s.poll(Vox::Idle, T0, || words.into()), Step::Review);
        s
    }

    fn receive(store: &MessageStore, number: &str, body: &str, at: i64) -> i64 {
        store
            .insert_incoming(&NewIncoming {
                address: number,
                raw_number: number,
                body,
                sent_at: Some(at),
                fallback_key: "",
                received_at: Some(at),
            })
            .unwrap()
            .unwrap()
            .0
    }

    // ---- who a voice reply goes to ----

    #[test]
    fn a_voice_reply_goes_to_the_conversation_it_was_recorded_in() {
        let mut s = dictated(SAM, " On my way \n");
        let d = s.take_draft().unwrap();
        assert_eq!((d.conv, d.text.as_str()), (SAM, "On my way"));
    }

    #[test]
    fn switching_conversation_cancels_the_recording() {
        let mut s = listening_to(SAM);
        assert!(s.leaves_voice(ALEX));
        assert!(s.drop_voice(), "voxtype has to be told");
        assert!(s.open(ALEX));
        assert_eq!(s.poll(Vox::Idle, T0, || "for Sam".into()), Step::Wait);
        assert!(s.take_draft().is_none());
    }

    #[test]
    fn a_draft_never_follows_to_another_conversation() {
        let mut s = dictated(SAM, "for Sam");
        assert!(s.leaves_voice(ALEX));
        assert!(s.open(ALEX), "even when the caller forgot to drop it");
        assert!(s.take_draft().is_none());

        // A send that fails after the switch must not come back here.
        s.restore_draft(Draft {
            conv: SAM,
            text: "for Sam".into(),
        });
        assert!(s.take_draft().is_none());
    }

    #[test]
    fn opening_the_same_conversation_again_keeps_the_recording() {
        let mut s = listening_to(SAM);
        assert!(!s.leaves_voice(SAM));
        assert!(s.open(SAM));
        assert!(s.listening());
    }

    // ---- nothing is sent unseen ----

    #[test]
    fn dictated_words_wait_for_send() {
        let mut s = dictated(SAM, "Running late");
        assert!(matches!(s.voice(), Voice::Review(d) if d.text == "Running late"));
        for _ in 0..20 {
            assert_eq!(
                s.poll(Vox::Idle, later(60_000), unread_transcript),
                Step::Wait
            );
        }
        assert!(s.take_draft().is_some());
        assert!(s.take_draft().is_none(), "a second tap sends nothing");
    }

    #[test]
    fn a_draft_can_be_canceled_or_recorded_again() {
        let mut s = dictated(SAM, "Wrong words");
        assert!(!s.drop_voice(), "voxtype has nothing left to cancel");
        assert!(s.take_draft().is_none());

        let mut s = dictated(SAM, "Wrong words");
        assert_eq!(s.can_record(), Some(SAM));
        s.recording_started(T0);
        assert!(s.take_draft().is_none());
        s.poll(Vox::Recording, T0, unread_transcript);
        s.done(T0);
        s.poll(Vox::Idle, T0, || "Right words".into());
        assert_eq!(s.take_draft().unwrap().text, "Right words");
    }

    #[test]
    fn a_failed_send_brings_the_words_back() {
        let mut s = dictated(SAM, "Running late");
        let d = s.take_draft().unwrap();
        s.restore_draft(d);
        assert_eq!(s.take_draft().unwrap().text, "Running late");
    }

    // ---- voxtype's states ----

    #[test]
    fn state_file_words() {
        assert_eq!(Vox::parse("idle\n"), Vox::Idle);
        assert_eq!(Vox::parse(""), Vox::Idle);
        assert_eq!(Vox::parse("recording"), Vox::Recording);
        assert_eq!(Vox::parse("streaming"), Vox::Recording);
        assert_eq!(Vox::parse("transcribing\n"), Vox::Transcribing);
        assert_eq!(Vox::parse("outputting"), Vox::Transcribing);
    }

    #[test]
    fn the_transcript_is_read_only_when_voxtype_is_idle_again() {
        let mut s = listening_to(SAM);
        assert!(s.done(later(1000)));
        // `record stop` has returned; the daemon has yet to notice.
        let t = later(1200);
        assert_eq!(s.poll(Vox::Recording, t, unread_transcript), Step::Wait);
        assert_eq!(s.poll(Vox::Transcribing, t, unread_transcript), Step::Wait);
        assert_eq!(s.poll(Vox::Idle, t, String::new), Step::Wait);
        assert_eq!(s.poll(Vox::Idle, t, || "Hello".into()), Step::Review);
    }

    #[test]
    fn silence_ends_as_nothing_heard() {
        let mut s = listening_to(SAM);
        s.done(T0);
        let steps: Vec<Step> = (0..READ_TRIES)
            .map(|_| s.poll(Vox::Idle, T0, || " \n".into()))
            .collect();
        assert_eq!(steps.last(), Some(&Step::Empty));
        assert!(steps[..steps.len() - 1].iter().all(|s| *s == Step::Wait));
        assert!(*s.voice() == Voice::Idle);
    }

    #[test]
    fn gives_up_when_voxtype_never_starts_or_never_finishes() {
        let mut s = unlocked();
        s.open(SAM);
        s.recording_started(T0);
        assert_eq!(s.poll(Vox::Idle, later(3900), String::new), Step::Wait);
        assert_eq!(s.poll(Vox::Idle, later(4000), String::new), Step::GaveUp);
        assert!(*s.voice() == Voice::Idle);

        let mut s = listening_to(SAM);
        s.done(T0);
        assert_eq!(
            s.poll(Vox::Transcribing, later(90_000), unread_transcript),
            Step::GaveUp
        );
    }

    #[test]
    fn done_before_voxtype_listens_stops_once_it_does() {
        let mut s = unlocked();
        s.open(SAM);
        s.recording_started(T0);
        assert!(!s.done(T0));
        assert_eq!(s.poll(Vox::Recording, T0, unread_transcript), Step::Stop);
        assert_eq!(s.poll(Vox::Idle, T0, || "Hi".into()), Step::Review);
    }

    #[test]
    fn voxtype_may_stop_by_itself() {
        let mut s = listening_to(SAM);
        assert_eq!(
            s.poll(Vox::Transcribing, T0, unread_transcript),
            Step::Changed
        );
        assert_eq!(s.poll(Vox::Idle, T0, || "Hi".into()), Step::Review);
    }

    #[test]
    fn done_stays_enabled_while_listening() {
        let mut s = unlocked();
        s.open(SAM);
        assert!(s.voice_button_enabled(true));
        assert!(!s.voice_button_enabled(false));
        s.recording_started(T0);
        assert!(s.voice_button_enabled(true));
        s.poll(Vox::Recording, T0, unread_transcript);
        assert!(s.voice_button_enabled(true));
        assert!(s.voice_button_enabled(false), "even if the service stops");
        s.done(T0);
        assert!(!s.voice_button_enabled(true), "one Done is enough");
    }

    // ---- the lock ----

    #[test]
    fn nothing_works_while_hidden() {
        let store = MessageStore::open_in_memory().unwrap();
        let conv = receive(&store, "+12025550101", "Private words", 1000);
        let mut s = Session::default();
        assert!(s.hidden(), "until the lock is known");
        assert!(!s.open(conv));
        assert_eq!(s.selected(), None);
        assert_eq!(s.set_hidden(false), Some(conv), "opens after the unlock");
        assert!(s.open(conv));

        s.set_hidden(true);
        assert!(s.reading(&store, str::to_string).is_none());
        assert!(s.can_record().is_none());
        s.recording_started(T0);
        assert!(!s.listening());
    }

    #[test]
    fn a_draft_waits_out_the_lock() {
        let mut s = dictated(SAM, "Running late");
        s.set_hidden(true);
        assert!(s.take_draft().is_none(), "no sending while locked");
        s.set_hidden(false);
        assert_eq!(s.take_draft().unwrap().conv, SAM);
    }

    // ---- read aloud ----

    #[test]
    fn read_aloud_after_opening_reads_every_unread_message() {
        let store = MessageStore::open_in_memory().unwrap();
        let number = "+12025550101";
        let conv = receive(&store, number, "old", 1000);
        store.mark_read(conv).unwrap();
        // More than one page, and more than the five a read thread gets.
        for i in 0..40 {
            receive(&store, number, &format!("new {i}"), 2000 + i);
        }
        let mut s = unlocked();
        assert!(s.open(conv));
        let r = s.reading(&store, str::to_string).unwrap();
        assert_eq!(r.bodies.len(), 40);
        assert_eq!(r.bodies[0], "new 0");
        assert_eq!(r.unread.len(), 40);

        assert!(s.finished_reading(&store, &r));
        store.mark_read(conv).unwrap();
        let again = s.reading(&store, str::to_string).unwrap();
        assert!(again.unread.is_empty());
        assert_eq!(again.bodies.len(), 5);
    }

    #[test]
    fn read_aloud_says_pictures_and_who_wrote_in_a_group() {
        let store = MessageStore::open_in_memory().unwrap();
        let members = ["+12025550101", "+12025550102"].map(|n| (n.to_string(), n.to_string()));
        let conv = store.conversation_for_members(&members).unwrap();
        let picture = [NewPart {
            mime: "image/png".into(),
            file: "parts/1/a.png".into(),
            size: 10,
        }];
        let mms = |sender: &str, body: &str, at: i64, parts: &[NewPart]| {
            store
                .insert_mms(
                    &NewMms {
                        conversation: conv,
                        direction: Direction::In,
                        sender,
                        body,
                        at,
                        sent_at: None,
                        state: MessageState::Received,
                        mms_path: &format!("/mms/{at}"),
                    },
                    parts,
                )
                .unwrap()
                .unwrap();
        };
        mms("+12025550101", "Look at this", 1000, &[]);
        mms("+12025550102", "", 2000, &picture);
        mms("+12025550102", " ", 3000, &[]);
        let mut s = unlocked();
        s.open(conv);
        let name = |n: &str| if n.ends_with('1') { "Sam" } else { "Jordan" }.to_string();
        let r = s.reading(&store, name).unwrap();
        assert_eq!(
            r.bodies,
            [
                "Sam: Look at this",
                "Jordan: Picture",
                "Jordan: A message without text"
            ]
        );
        assert!(s.finished_reading(&store, &r));
    }

    #[test]
    fn a_message_that_arrives_during_read_aloud_stays_unread() {
        let store = MessageStore::open_in_memory().unwrap();
        let number = "+12025550101";
        let conv = receive(&store, number, "first", 1000);
        let mut s = unlocked();
        s.open(conv);
        let r = s.reading(&store, str::to_string).unwrap();
        receive(&store, number, "second", 2000);
        assert!(!s.finished_reading(&store, &r));
        let r = s.reading(&store, str::to_string).unwrap();
        assert_eq!(r.bodies, ["second"], "the first was heard");
        assert!(s.finished_reading(&store, &r));
    }
}
