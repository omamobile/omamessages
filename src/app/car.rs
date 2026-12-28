// SPDX-License-Identifier: GPL-3.0-or-later
//! The car viewport: a second `AdwApplicationWindow` in this process,
//! titled "Messages (Car)", sharing the store and the agent's proxy
//! with the phone window.
//!
//! It shows who wrote, never what: messages are read aloud. A dictated
//! reply is shown and read back, and goes out only on a tap on Send. The
//! rules are in `crate::car::session`; this file draws them.

use std::cell::{Cell, RefCell};
use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk::{gio, glib, pango};
use gtk4 as gtk;
use libadwaita as adw;
use libadwaita::prelude::*;
use omatel_contacts::number;
use omatel_store::Conversation;

use super::{error_is, Ui};
use crate::car::lock::LockProbe;
use crate::car::session::{Draft, Phase, Reading, Session, Step, Voice, Vox};
use crate::car::{self, TtsEngine};
use crate::format;

/// How often the lock is looked at while the car window is open.
const LOCK_POLL: Duration = Duration::from_millis(500);
/// How often voxtype's state is looked at during a voice reply.
const VOICE_POLL: Duration = Duration::from_millis(200);
/// Stacked navigation below this width (800x480); split above (1280x720).
const SPLIT_BREAKPOINT: &str = "max-width: 1000px";

/// Speech under way.
struct Speech {
    child: Child,
    engine: TtsEngine,
    /// The messages being read; None when a dictated reply is read back.
    reading: Option<Reading>,
}

pub struct CarWindow {
    pub window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    /// "car", or "locked" while the lock hides messages.
    root: gtk::Stack,
    locked: adw::StatusPage,
    split: adw::NavigationSplitView,
    list: gtk::ListBox,
    ids: RefCell<Vec<i64>>,
    list_stack: gtk::Stack,
    content_stack: gtk::Stack,
    title: adw::WindowTitle,
    /// "summary", or "draft" while a dictated reply waits for Send.
    body: gtk::Stack,
    sender: gtk::Label,
    count: gtk::Label,
    hint: gtk::Label,
    /// Who the dictated reply goes to, and its words.
    draft_to: gtk::Label,
    draft: gtk::Label,
    status: gtk::Label,
    /// Shown in `status` when nothing is going on.
    notice: RefCell<String>,
    read_aloud: gtk::Button,
    cancel: gtk::Button,
    retry: gtk::Button,
    voice: gtk::Button,
    send: gtk::Button,
    quick_grid: gtk::Grid,
    quick: Vec<gtk::Button>,
    session: RefCell<Session>,
    speech: RefCell<Option<Speech>>,
    lock: Rc<LockProbe>,
    watching_lock: Cell<bool>,
    watching_voice: Cell<bool>,
    clock: Instant,
}

impl CarWindow {
    pub(super) fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::new(text));
    }

    fn set_notice(&self, text: &str) {
        *self.notice.borrow_mut() = text.to_string();
    }

    fn selected(&self) -> Option<i64> {
        self.session.borrow().selected()
    }

    /// Silence the speech, the daemon's queue included.
    fn stop_speech(&self) {
        let Some(mut speech) = self.speech.borrow_mut().take() else {
            return;
        };
        // The process first, so it can't queue another line.
        let _ = speech.child.kill();
        let _ = speech.child.wait();
        if let Some((program, args)) = car::tts_cancel(speech.engine) {
            run_detached(program, args);
        }
        remove_speech_file(speech.engine);
    }

    /// Drop the voice reply, telling voxtype when it is still at it.
    fn drop_voice(&self) {
        if self.session.borrow_mut().drop_voice() {
            run_detached("voxtype", car::VOICE_CANCEL_ARGS);
            let _ = std::fs::remove_file(car::voice_output_path());
        }
    }

    /// Buttons and status for what the session is doing. `cannot_reply`
    /// says why nothing can be sent, if so.
    fn update_actions(&self, cannot_reply: Option<&str>) {
        let can_reply = cannot_reply.is_none();
        let session = self.session.borrow();
        let speaking = self.speech.borrow().is_some();
        let idle = *session.voice() == Voice::Idle;
        let review = matches!(session.voice(), Voice::Review(_));

        self.read_aloud.set_visible(idle);
        set_action_label(
            &self.read_aloud,
            if speaking { "Stop" } else { "Read Aloud" },
        );
        self.hint.set_visible(idle && !speaking);
        self.quick_grid.set_visible(idle);
        for b in &self.quick {
            b.set_sensitive(can_reply);
        }
        self.cancel.set_visible(!idle);
        self.retry.set_visible(review);
        self.retry.set_sensitive(can_reply);
        self.send.set_visible(review);
        self.send.set_sensitive(can_reply);
        self.voice.set_visible(!review);
        self.voice
            .set_sensitive(session.voice_button_enabled(can_reply));
        self.voice
            .set_tooltip_text(Some(cannot_reply.unwrap_or("Voice Reply")));
        set_action_label(&self.voice, if idle { "Voice Reply" } else { "Done" });
        if session.listening() {
            self.voice.add_css_class("suggested-action");
        } else {
            self.voice.remove_css_class("suggested-action");
        }

        let draft = match session.voice() {
            Voice::Review(d) => d.text.as_str(),
            _ => "",
        };
        self.draft.set_label(draft);
        self.body
            .set_visible_child_name(if review { "draft" } else { "summary" });

        let notice = self.notice.borrow();
        let status = match session.voice() {
            Voice::Recording { phase, .. } => match phase {
                Phase::Starting => "Starting the microphone…",
                Phase::Listening => "Listening… tap Done when you have finished",
                Phase::Transcribing => "Turning your words into text…",
            },
            Voice::Review(_) => "Not sent yet. Tap Send if the words are right.",
            Voice::Idle if speaking => "Reading aloud…",
            Voice::Idle if notice.is_empty() => cannot_reply.unwrap_or(""),
            Voice::Idle => notice.as_str(),
        };
        self.status.set_label(status);
        self.status.set_visible(!status.is_empty());
    }
}

impl Ui {
    pub(super) fn install_app_actions(self: &Rc<Self>) {
        let add = |name: &str, f: fn(&Rc<Ui>)| {
            let a = gio::SimpleAction::new(name, None);
            let weak = Rc::downgrade(self);
            a.connect_activate(move |_, _| {
                if let Some(ui) = weak.upgrade() {
                    f(&ui);
                }
            });
            self.app.add_action(&a);
        };
        add(car::ACTION_OPEN, Ui::open_car_window);
        add(car::ACTION_CLOSE, Ui::close_car_window);
        let weak = Rc::downgrade(self);
        self.app.connect_shutdown(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.car_end();
            }
        });
    }

    pub(super) fn present_phone(self: &Rc<Self>) {
        self.surfaces.set(self.surfaces.get().open_phone());
        // Attached only when shown, so `--car` does not map a phone window
        // the compositor would place on the handset.
        self.window.set_application(Some(&self.app));
        self.window.present();
    }

    pub(super) fn open_car_window(self: &Rc<Self>) {
        if self.car.borrow().is_none() {
            self.build_car_window();
        }
        if let Some(c) = self.car.borrow().as_ref() {
            self.surfaces.set(self.surfaces.get().open_car());
            c.window.present();
        }
        self.refresh_car();
        self.car_watch_lock();
    }

    pub(super) fn close_car_window(self: &Rc<Self>) {
        self.car_end();
        if let Some(c) = self.car.borrow().as_ref() {
            c.window.set_visible(false);
        }
        self.surfaces.set(self.surfaces.get().close_car());
        self.consider_quit();
    }

    /// The car window is going away: no speech, no microphone and no
    /// unsent words are left behind.
    fn car_end(self: &Rc<Self>) {
        let Some(car) = self.car.borrow().clone() else {
            return;
        };
        car.stop_speech();
        car.drop_voice();
        car.set_notice("");
        // Until the lock is known again when the window comes back.
        car.session.borrow_mut().set_hidden(true);
        self.refresh_car();
    }

    /// Follow the lock while the car window is open.
    fn car_watch_lock(self: &Rc<Self>) {
        let Some(car) = self.car.borrow().clone() else {
            return;
        };
        if car.watching_lock.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            loop {
                let hidden = car.lock.hides_messages().await;
                let Some(ui) = weak.upgrade() else { break };
                if !ui.surfaces.get().car {
                    break;
                }
                ui.car_set_hidden(&car, hidden);
                drop(ui);
                glib::timeout_future(LOCK_POLL).await;
            }
            car.watching_lock.set(false);
        });
    }

    fn car_set_hidden(self: &Rc<Self>, car: &CarWindow, hidden: bool) {
        if car.session.borrow().hidden() == hidden {
            return;
        }
        if hidden {
            car.stop_speech();
            // Words that wait for Send are kept, unseen, for the unlock.
            let review = matches!(car.session.borrow().voice(), Voice::Review(_));
            if !review {
                car.drop_voice();
            }
        }
        let pending = car.session.borrow_mut().set_hidden(hidden);
        self.refresh_car();
        if let Some(id) = pending {
            self.car_open_thread(id);
        }
    }

    pub(super) fn consider_quit(&self) {
        let set = self.surfaces.get();
        if set.should_quit() {
            debug_assert!(set.surfaces_to_sync().is_empty());
            self.app.quit();
        }
    }

    fn build_car_window(self: &Rc<Self>) {
        let window = adw::ApplicationWindow::builder()
            .application(&self.app)
            .title(car::TITLE)
            .default_width(1280)
            .default_height(720)
            .width_request(800)
            .height_request(480)
            .build();
        window.add_css_class(car::CSS_CLASS);
        window.set_widget_name(car::CSS_CLASS);
        window.set_hide_on_close(true);
        window.connect_title_notify(|w| {
            if w.title().as_deref() != Some(car::TITLE) {
                w.set_title(Some(car::TITLE));
            }
        });

        let toasts = adw::ToastOverlay::new();
        let split = adw::NavigationSplitView::builder()
            .min_sidebar_width(320.0)
            .max_sidebar_width(440.0)
            .sidebar_width_fraction(0.34)
            .show_content(false)
            .build();

        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::None);
        list.set_show_separators(true);
        list.add_css_class("car-list");
        let list_scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&list)
            .build();
        let empty = adw::StatusPage::builder()
            .icon_name("mail-unread-symbolic")
            .title("No conversations yet")
            .description("New messages show up here when they arrive.")
            .build();
        empty.add_css_class("car-placeholder");
        let list_stack = gtk::Stack::new();
        list_stack.add_named(&list_scroll, Some("list"));
        list_stack.add_named(&empty, Some("empty"));

        let list_header = adw::HeaderBar::new();
        let list_tv = adw::ToolbarView::new();
        list_tv.add_top_bar(&list_header);
        list_tv.add_top_bar(&self.banner());
        list_tv.set_content(Some(&list_stack));
        let sidebar_page = adw::NavigationPage::builder()
            .title("Messages")
            .child(&list_tv)
            .build();

        let title = adw::WindowTitle::new("Conversation", "");
        let thread_header = adw::HeaderBar::new();
        thread_header.set_title_widget(Some(&title));

        let sender = gtk::Label::builder()
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .justify(gtk::Justification::Center)
            .css_classes(["car-sender"])
            .build();
        let count = gtk::Label::builder().css_classes(["car-count"]).build();
        let hint = gtk::Label::builder()
            .label("Tap Read Aloud to hear the messages")
            .wrap(true)
            .css_classes(["car-hint", "dim-label"])
            .build();
        let summary = gtk::Box::new(gtk::Orientation::Vertical, 8);
        summary.add_css_class("car-summary");
        summary.set_valign(gtk::Align::Center);
        summary.append(&sender);
        summary.append(&count);
        summary.append(&hint);

        let draft = gtk::Label::builder()
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .xalign(0.0)
            .css_classes(["car-draft"])
            .build();
        let draft_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
        draft_box.add_css_class("car-summary");
        draft_box.set_valign(gtk::Align::Center);
        let draft_to = gtk::Label::builder()
            .wrap(true)
            .xalign(0.0)
            .css_classes(["car-hint"])
            .build();
        draft_box.append(&draft_to);
        draft_box.append(&draft);

        let body = gtk::Stack::new();
        body.set_vexpand(true);
        for (name, child) in [("summary", &summary), ("draft", &draft_box)] {
            let scroller = gtk::ScrolledWindow::builder()
                .hscrollbar_policy(gtk::PolicyType::Never)
                .child(child)
                .build();
            body.add_named(&scroller, Some(name));
        }

        let status = gtk::Label::builder()
            .wrap(true)
            .xalign(0.0)
            .css_classes(["car-status"])
            .visible(false)
            .build();

        let read_aloud = action_button("audio-headphones-symbolic", "Read Aloud", "car-action");
        let cancel = action_button("window-close-symbolic", "Cancel", "car-action");
        let retry = action_button("view-refresh-symbolic", "Try Again", "car-action");
        let voice = action_button(
            "audio-input-microphone-symbolic",
            "Voice Reply",
            "car-action",
        );
        let actions_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions_row.set_homogeneous(true);
        let send = action_button("mail-send-symbolic", "Send", "car-action");
        send.add_css_class("suggested-action");
        for b in [&read_aloud, &cancel, &retry, &voice, &send] {
            actions_row.append(b);
        }

        let mut quick = Vec::new();
        let grid = gtk::Grid::builder()
            .column_homogeneous(true)
            .row_homogeneous(true)
            .column_spacing(8)
            .row_spacing(8)
            .build();
        for (i, label) in car::QUICK_REPLIES.iter().enumerate() {
            let b = quick_button(label);
            grid.attach(&b, (i % 2) as i32, (i / 2) as i32, 1, 1);
            quick.push(b);
        }

        let actions = gtk::Box::new(gtk::Orientation::Vertical, 8);
        actions.add_css_class("car-actions");
        actions.append(&status);
        actions.append(&actions_row);
        actions.append(&grid);

        let thread_col = gtk::Box::new(gtk::Orientation::Vertical, 0);
        thread_col.set_hexpand(true);
        thread_col.append(&body);
        thread_col.append(&actions);

        let placeholder = adw::StatusPage::builder()
            .icon_name("mail-unread-symbolic")
            .title("Select a conversation")
            .description("Tap a name to read it aloud or send a quick reply.")
            .build();
        placeholder.add_css_class("car-placeholder");
        let content_stack = gtk::Stack::new();
        content_stack.add_named(&placeholder, Some("placeholder"));
        content_stack.add_named(&thread_col, Some("thread"));

        let thread_tv = adw::ToolbarView::new();
        thread_tv.add_top_bar(&thread_header);
        thread_tv.set_content(Some(&content_stack));
        let content_page = adw::NavigationPage::builder()
            .title("Conversation")
            .child(&thread_tv)
            .build();

        split.set_sidebar(Some(&sidebar_page));
        split.set_content(Some(&content_page));

        let locked = adw::StatusPage::builder()
            .icon_name("system-lock-screen-symbolic")
            .description("Unlock the phone to see who wrote and to reply.")
            .build();
        locked.add_css_class("car-placeholder");
        let locked_tv = adw::ToolbarView::new();
        locked_tv.add_top_bar(&adw::HeaderBar::new());
        locked_tv.set_content(Some(&locked));
        let root = gtk::Stack::new();
        root.add_named(&locked_tv, Some("locked"));
        root.add_named(&split, Some("car"));

        toasts.set_child(Some(&root));
        window.set_content(Some(&toasts));

        if let Ok(cond) = adw::BreakpointCondition::parse(SPLIT_BREAKPOINT) {
            let bp = adw::Breakpoint::new(cond);
            bp.add_setter(&split, "collapsed", Some(&true.to_value()));
            window.add_breakpoint(bp);
        }

        let car = Rc::new(CarWindow {
            window,
            toasts,
            root,
            locked,
            split,
            list,
            ids: RefCell::new(Vec::new()),
            list_stack,
            content_stack,
            title,
            body,
            sender,
            count,
            hint,
            draft_to,
            draft,
            status,
            notice: RefCell::new(String::new()),
            read_aloud,
            cancel,
            retry,
            voice,
            send,
            quick_grid: grid,
            quick,
            session: RefCell::new(Session::default()),
            speech: RefCell::new(None),
            lock: Rc::new(LockProbe::default()),
            watching_lock: Cell::new(false),
            watching_voice: Cell::new(false),
            clock: Instant::now(),
        });

        let weak = Rc::downgrade(self);
        car.list.connect_row_activated(move |_, row| {
            let Some(ui) = weak.upgrade() else { return };
            let id = ui
                .car
                .borrow()
                .as_ref()
                .and_then(|c| c.ids.borrow().get(row.index() as usize).copied());
            if let Some(id) = id {
                ui.car_open_thread(id);
            }
        });

        let weak = Rc::downgrade(self);
        car.split.connect_show_content_notify(move |split| {
            if split.is_collapsed() && !split.shows_content() {
                if let Some(ui) = weak.upgrade() {
                    ui.car_left_thread();
                }
            }
        });

        let on_click = |button: &gtk::Button, f: fn(&Rc<Ui>)| {
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(ui) = weak.upgrade() {
                    f(&ui);
                }
            });
        };
        on_click(&car.read_aloud, Ui::car_read_aloud);
        on_click(&car.cancel, Ui::car_cancel_voice);
        on_click(&car.retry, Ui::car_start_recording);
        on_click(&car.voice, Ui::car_voice_reply);
        on_click(&car.send, Ui::car_send_draft);
        for (i, b) in car.quick.iter().enumerate() {
            let weak = Rc::downgrade(self);
            let text = car::QUICK_REPLIES[i];
            b.connect_clicked(move |_| {
                if let Some(ui) = weak.upgrade() {
                    ui.car_quick_reply(text);
                }
            });
        }

        let weak = Rc::downgrade(self);
        car.window.connect_close_request(move |w| {
            if let Some(ui) = weak.upgrade() {
                ui.car_end();
                ui.surfaces.set(ui.surfaces.get().close_car());
                ui.consider_quit();
            }
            w.set_visible(false);
            glib::Propagation::Stop
        });

        *self.car.borrow_mut() = Some(car);
        self.refresh_car();
    }

    pub(super) fn refresh_car(self: &Rc<Self>) {
        let Some(car) = self.car.borrow().clone() else {
            return;
        };
        let shown = self.car_conversations();
        if car.session.borrow().hidden() {
            // Emptied, not only covered.
            car.list.remove_all();
            car.ids.borrow_mut().clear();
            car.title.set_title("Conversation");
            car.title.set_subtitle("");
            car.sender.set_label("");
            car.count.set_label("");
            car.draft_to.set_label("");
            car.draft.set_label("");
            car.locked
                .set_title(car::locked_title(shown.iter().any(|c| c.unread > 0)));
            car.root.set_visible_child_name("locked");
            return;
        }
        self.refresh_car_list(&car, &shown);
        self.refresh_car_thread(&car);
        self.car_update_actions(&car);
        car.root.set_visible_child_name("car");
    }

    fn car_update_actions(&self, car: &CarWindow) {
        car.update_actions(self.car_cannot_reply(car.selected()));
    }

    /// Why nothing can be sent to this conversation, if so.
    fn car_cannot_reply(&self, conv: Option<i64>) -> Option<&'static str> {
        if !self.service.get() {
            return Some("The messages service isn't running");
        }
        // A group's messages can only go as MMS.
        let group = !self.mms.get()
            && conv
                .and_then(|id| self.store.conversation(id).ok().flatten())
                .is_some_and(|c| c.numbers.len() > 1);
        group.then_some("Group messages need MMS, which this phone doesn't have")
    }

    /// The conversations the car lists, the ones with new messages first.
    fn car_conversations(&self) -> Vec<Conversation> {
        let conversations = match self.store.conversations(false) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "listing conversations failed");
                Vec::new()
            }
        };
        let mut shown: Vec<Conversation> = conversations
            .into_iter()
            .filter(|c| !self.is_blocked(c))
            .collect();
        shown.sort_by(|a, b| car::cmp_car_list(a.unread, a.last_at, b.unread, b.last_at));
        shown
    }

    fn refresh_car_list(self: &Rc<Self>, car: &CarWindow, shown: &[Conversation]) {
        car.list.remove_all();
        let now = super::local_now();
        let selected = car.selected();
        for c in shown {
            let row = self.car_conversation_row(c, &now);
            if selected == Some(c.id) {
                row.add_css_class("car-selected");
            }
            car.list.append(&row);
        }
        *car.ids.borrow_mut() = shown.iter().map(|c| c.id).collect();
        car.list_stack
            .set_visible_child_name(if shown.is_empty() { "empty" } else { "list" });
        if let Some(id) = selected {
            if !shown.iter().any(|c| c.id == id) {
                car.stop_speech();
                car.drop_voice();
                car.session.borrow_mut().deselect();
                car.split.set_show_content(false);
            }
        }
    }

    fn car_conversation_row(
        self: &Rc<Self>,
        c: &Conversation,
        now: &chrono::DateTime<chrono::Local>,
    ) -> gtk::ListBoxRow {
        let name = self.conversation_name(c);
        let outer = gtk::Box::new(gtk::Orientation::Horizontal, 14);
        outer.add_css_class("car-card");
        let initials = gtk::Label::new(Some(&omatel_theme::initials(&name)));
        initials.add_css_class("initials");
        initials.set_valign(gtk::Align::Center);
        initials.set_size_request(56, 56);
        outer.append(&initials);
        let text = gtk::Box::new(gtk::Orientation::Vertical, 4);
        text.set_hexpand(true);
        text.set_valign(gtk::Align::Center);
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let name_label = gtk::Label::builder()
            .label(&name)
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::End)
            .hexpand(true)
            .css_classes(["car-name"])
            .build();
        if c.unread > 0 {
            name_label.add_css_class("unread-name");
        }
        top.append(&name_label);
        let when = c
            .last
            .as_ref()
            .map(|m| m.at)
            .unwrap_or(c.last_at)
            .max(c.last_at);
        let time = if when > 0 {
            format::list_time(when, now)
        } else {
            String::new()
        };
        let time_l = gtk::Label::builder()
            .label(&time)
            .css_classes(["car-time", "row-meta"])
            .build();
        top.append(&time_l);
        let bottom = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let preview = gtk::Label::builder()
            .label(car::unread_label(c.unread))
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::End)
            .hexpand(true)
            .css_classes(["car-preview"])
            .build();
        if c.unread == 0 {
            preview.add_css_class("dim-label");
        }
        bottom.append(&preview);
        if c.unread > 0 {
            let badge = gtk::Label::new(Some(&c.unread.min(99).to_string()));
            badge.add_css_class("unread-badge");
            badge.set_valign(gtk::Align::Center);
            bottom.append(&badge);
        }
        text.append(&top);
        text.append(&bottom);
        outer.append(&text);
        gtk::ListBoxRow::builder()
            .child(&outer)
            .activatable(true)
            .selectable(true)
            .build()
    }

    pub(super) fn car_open_row(self: &Rc<Self>, n: usize) {
        let id = self
            .car
            .borrow()
            .as_ref()
            .and_then(|c| c.ids.borrow().get(n).copied());
        if let Some(id) = id {
            self.car_open_thread(id);
        } else {
            tracing::warn!(row = n, "no such car row");
        }
    }

    pub(super) fn car_open_thread(self: &Rc<Self>, id: i64) {
        let Ok(Some(_)) = self.store.conversation(id) else {
            return;
        };
        let Some(car) = self.car.borrow().clone() else {
            return;
        };
        car.stop_speech();
        car.set_notice("");
        if car.session.borrow().leaves_voice(id) {
            car.drop_voice();
            car.toast("Voice reply canceled");
        }
        if !car.session.borrow_mut().open(id) {
            return;
        }
        // Not marked read: the car shows no text, so only Read Aloud counts.
        self.refresh_car();
        car.split.set_show_content(true);
    }

    fn refresh_car_thread(self: &Rc<Self>, car: &CarWindow) {
        let conversation = car
            .selected()
            .and_then(|id| self.store.conversation(id).ok().flatten());
        let Some(c) = conversation else {
            car.content_stack.set_visible_child_name("placeholder");
            car.title.set_title("Conversation");
            car.title.set_subtitle("");
            return;
        };
        let name = self.conversation_name(&c);
        car.title.set_title(&name);
        let shown = if c.numbers.len() > 1 {
            format!("{} people", c.numbers.len())
        } else {
            number::display(&Self::primary_number(&c), &self.region())
        };
        car.title
            .set_subtitle(if name == shown { "" } else { &shown });
        car.sender.set_label(&name);
        car.draft_to.set_label(&format!("Your reply to {name}"));
        car.count.set_label(&car::unread_label(c.unread));
        car.content_stack.set_visible_child_name("thread");
    }

    pub(super) fn car_back(self: &Rc<Self>) {
        if let Some(car) = self.car.borrow().clone() {
            car.split.set_show_content(false);
        }
    }

    /// Back to the list on a narrow screen: Done, Cancel and Stop are out
    /// of sight, so nothing may go on.
    fn car_left_thread(self: &Rc<Self>) {
        let Some(car) = self.car.borrow().clone() else {
            return;
        };
        if car.session.borrow().hidden() {
            return;
        }
        car.stop_speech();
        if *car.session.borrow().voice() != Voice::Idle {
            car.drop_voice();
            car.toast("Voice reply canceled");
        }
        self.car_update_actions(&car);
    }

    // ---- sending -----------------------------------------------------------

    fn car_quick_reply(self: &Rc<Self>, text: &'static str) {
        let Some(car) = self.car.borrow().clone() else {
            return;
        };
        let Some(conv) = car.selected() else {
            car.toast("Select a conversation first");
            return;
        };
        car.stop_speech();
        car.set_notice("");
        self.car_update_actions(&car);
        let text = text.to_string();
        self.car_send(&car, Draft { conv, text }, false);
    }

    /// The driver checked the dictated words and tapped Send.
    fn car_send_draft(self: &Rc<Self>) {
        let Some(car) = self.car.borrow().clone() else {
            return;
        };
        let draft = car.session.borrow_mut().take_draft();
        let Some(draft) = draft else { return };
        car.stop_speech();
        self.car_update_actions(&car);
        self.car_send(&car, draft, true);
    }

    /// Send to the message's own conversation, after a fresh look at the
    /// lock. Dictated words come back for another try when it fails.
    fn car_send(self: &Rc<Self>, car: &Rc<CarWindow>, message: Draft, dictated: bool) {
        let weak = Rc::downgrade(self);
        let car = car.clone();
        glib::MainContext::default().spawn_local(async move {
            let hidden = car.lock.hides_messages().await;
            let Some(ui) = weak.upgrade() else { return };
            let mut keep = dictated;
            let failed = if hidden {
                Some("Unlock the phone to reply")
            } else if let Some(why) = ui.car_cannot_reply(Some(message.conv)) {
                Some(why)
            } else if let Some(proxy) = ui.proxy() {
                match proxy
                    .send_to_conversation(message.conv, &message.text)
                    .await
                {
                    Ok(id) => {
                        tracing::info!(message = id, "message handed to the service");
                        None
                    }
                    // In the conversation as "Not sent", for a retry on
                    // the phone: a second Send here would be a second copy.
                    Err(e) if error_is(&e, omatel_api::errors::MMS_UNAVAILABLE) => {
                        keep = false;
                        Some("Not sent: the MMS service isn't running")
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "sending failed");
                        Some("Couldn't send the message")
                    }
                }
            } else {
                Some("The messages service isn't running")
            };
            car.toast(failed.unwrap_or("Sent"));
            if failed.is_some() && keep {
                car.session.borrow_mut().restore_draft(message);
            }
            if hidden {
                ui.car_set_hidden(&car, true);
            }
            ui.refresh_all();
        });
    }

    // ---- read aloud --------------------------------------------------------

    /// Read the open conversation's new messages aloud, or stop.
    fn car_read_aloud(self: &Rc<Self>) {
        let Some(car) = self.car.borrow().clone() else {
            return;
        };
        car.set_notice("");
        if car.speech.borrow().is_some() {
            car.stop_speech();
            self.car_update_actions(&car);
            return;
        }
        let Some(id) = car.selected() else {
            car.toast("Select a conversation first");
            return;
        };
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let hidden = car.lock.hides_messages().await;
            let Some(ui) = weak.upgrade() else { return };
            ui.car_set_hidden(&car, hidden);
            let still_wanted = ui.surfaces.get().car
                && car.selected() == Some(id)
                && *car.session.borrow().voice() == Voice::Idle
                && car.speech.borrow().is_none();
            if still_wanted {
                ui.car_read_messages(&car);
            }
        });
    }

    fn car_read_messages(self: &Rc<Self>, car: &Rc<CarWindow>) {
        let reading = car
            .session
            .borrow()
            .reading(&self.store, |n| self.name_for(n));
        let Some(reading) = reading else { return };
        let Ok(Some(c)) = self.store.conversation(reading.conv) else {
            return;
        };
        let text = car::read_aloud_text(&self.conversation_name(&c), &reading.bodies);
        let Some(engine) = car::detect_tts() else {
            car.toast("No text-to-speech on this phone");
            car.set_notice("Install spd-say, espeak-ng or piper to hear messages");
            self.car_update_actions(car);
            return;
        };
        self.car_speak(car, engine, &text, Some(reading));
    }

    fn car_speak(
        self: &Rc<Self>,
        car: &Rc<CarWindow>,
        engine: TtsEngine,
        text: &str,
        reading: Option<Reading>,
    ) {
        car.stop_speech();
        let model = car::piper_model_path();
        let spawn = car::tts_spawn(
            engine,
            text,
            model.as_deref().and_then(|p| p.to_str()),
            car::audio_player(),
        );
        match spawn_with_stdin(spawn) {
            Ok(child) => {
                *car.speech.borrow_mut() = Some(Speech {
                    child,
                    engine,
                    reading,
                });
                let weak = Rc::downgrade(self);
                glib::timeout_add_local(Duration::from_millis(400), move || match weak.upgrade() {
                    Some(ui) => ui.car_poll_speech(),
                    None => glib::ControlFlow::Break,
                });
            }
            Err(e) => {
                tracing::warn!(error = %e, engine = engine.program(), "text-to-speech failed");
                car.toast("Couldn't read aloud");
            }
        }
        self.car_update_actions(car);
    }

    fn car_poll_speech(self: &Rc<Self>) -> glib::ControlFlow {
        let Some(car) = self.car.borrow().clone() else {
            return glib::ControlFlow::Break;
        };
        let ended = match car.speech.borrow_mut().as_mut() {
            None => return glib::ControlFlow::Break,
            Some(s) => match s.child.try_wait() {
                Ok(None) => return glib::ControlFlow::Continue,
                Ok(Some(status)) => status.success(),
                Err(_) => false,
            },
        };
        let speech = car.speech.borrow_mut().take();
        if let Some(speech) = speech {
            remove_speech_file(speech.engine);
            if !ended {
                tracing::warn!(engine = speech.engine.program(), "text-to-speech failed");
                car.toast("Couldn't read aloud");
            } else if let Some(r) = speech.reading {
                let all = car.session.borrow_mut().finished_reading(&self.store, &r);
                if all {
                    self.mark_read(r.conv);
                }
            }
        }
        self.car_update_actions(&car);
        glib::ControlFlow::Break
    }

    // ---- voice reply -------------------------------------------------------

    /// The Voice Reply button, which says Done while voxtype listens.
    fn car_voice_reply(self: &Rc<Self>) {
        let Some(car) = self.car.borrow().clone() else {
            return;
        };
        if !car.session.borrow().listening() {
            self.car_start_recording();
            return;
        }
        if car.session.borrow_mut().done(car.clock.elapsed()) {
            run_detached("voxtype", car::VOICE_STOP_ARGS);
        }
        self.car_update_actions(&car);
    }

    fn car_start_recording(self: &Rc<Self>) {
        let Some(car) = self.car.borrow().clone() else {
            return;
        };
        car.stop_speech();
        car.set_notice("");
        if let Some(why) = self.car_cannot_reply(car.selected()) {
            car.toast(why);
        } else if car.session.borrow().can_record().is_none() {
            car.toast("Select a conversation first");
        } else if car::detect_voice().is_none() {
            car.toast("Voice dictation isn't available");
            car.set_notice("Install voxtype for a spoken reply");
        } else if voxtype_state() != Vox::Idle {
            car.toast("Voice dictation is busy. Try again in a moment.");
        } else {
            let path = car::voice_output_path();
            let _ = std::fs::remove_file(&path);
            // Waited for: it only signals the daemon, and a cancel must
            // not overtake it.
            match quiet("voxtype").args(car::voice_start_args(&path)).status() {
                Ok(s) if s.success() => {
                    car.session
                        .borrow_mut()
                        .recording_started(car.clock.elapsed());
                    self.car_watch_voice(&car);
                }
                Ok(_) => {
                    car.toast("Voice dictation isn't running");
                    car.set_notice("Start voxtype on the phone, then try again");
                }
                Err(e) => {
                    tracing::warn!(error = %e, "voxtype start failed");
                    car.toast("Voice dictation isn't available");
                }
            }
        }
        self.car_update_actions(&car);
    }

    fn car_watch_voice(self: &Rc<Self>, car: &CarWindow) {
        if car.watching_voice.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(VOICE_POLL, move || {
            let Some(ui) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let Some(car) = ui.car.borrow().clone() else {
                return glib::ControlFlow::Break;
            };
            ui.car_poll_voice(&car);
            let recording = matches!(car.session.borrow().voice(), Voice::Recording { .. });
            car.watching_voice.set(recording);
            if recording {
                glib::ControlFlow::Continue
            } else {
                glib::ControlFlow::Break
            }
        });
    }

    fn car_poll_voice(self: &Rc<Self>, car: &Rc<CarWindow>) {
        let step = car
            .session
            .borrow_mut()
            .poll(voxtype_state(), car.clock.elapsed(), || {
                std::fs::read_to_string(car::voice_output_path()).unwrap_or_default()
            });
        match step {
            Step::Wait => return,
            Step::Changed => {}
            Step::Stop => run_detached("voxtype", car::VOICE_STOP_ARGS),
            Step::Review => {
                let _ = std::fs::remove_file(car::voice_output_path());
                self.car_read_back(car);
            }
            Step::Empty => car.set_notice("Didn't catch that. Tap Voice Reply to try again."),
            Step::GaveUp => {
                run_detached("voxtype", car::VOICE_CANCEL_ARGS);
                car.set_notice("Voice dictation didn't answer. Is voxtype running?");
            }
        }
        self.car_update_actions(car);
    }

    /// Say the dictated words, so they can be checked without looking.
    fn car_read_back(self: &Rc<Self>, car: &Rc<CarWindow>) {
        let draft = match car.session.borrow().voice() {
            Voice::Review(d) => d.clone(),
            _ => return,
        };
        let (Some(engine), Ok(Some(c))) = (car::detect_tts(), self.store.conversation(draft.conv))
        else {
            return;
        };
        let text = car::read_back_text(&self.conversation_name(&c), &draft.text);
        self.car_speak(car, engine, &text, None);
    }

    fn car_cancel_voice(self: &Rc<Self>) {
        let Some(car) = self.car.borrow().clone() else {
            return;
        };
        car.stop_speech();
        car.drop_voice();
        car.set_notice("");
        self.car_update_actions(&car);
    }
}

fn voxtype_state() -> Vox {
    Vox::parse(&std::fs::read_to_string(car::voice_state_path()).unwrap_or_default())
}

fn remove_speech_file(engine: TtsEngine) {
    if engine == TtsEngine::Piper {
        let _ = std::fs::remove_file(car::piper_wav_path());
    }
}

fn action_button(icon: &str, label: &str, class: &str) -> gtk::Button {
    let content = adw::ButtonContent::builder()
        .icon_name(icon)
        .label(label)
        .build();
    gtk::Button::builder()
        .child(&content)
        .hexpand(true)
        .css_classes([class])
        .build()
}

fn set_action_label(button: &gtk::Button, label: &str) {
    if let Some(c) = button.child().and_downcast::<adw::ButtonContent>() {
        c.set_label(label);
    }
}

fn quick_button(label: &str) -> gtk::Button {
    let l = gtk::Label::builder()
        .label(label)
        .wrap(true)
        .justify(gtk::Justification::Center)
        .build();
    gtk::Button::builder()
        .child(&l)
        .hexpand(true)
        .css_classes(["car-quick"])
        .build()
}

fn quiet(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

/// Run a short command without holding up the window. It outlives the
/// app, so a cancel still gets through when the last window closes.
fn run_detached(program: &str, args: &[&str]) {
    match quiet(program).args(args).spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => tracing::warn!(error = %e, program, "command failed to start"),
    }
}

fn spawn_with_stdin(spawn: car::TtsSpawn) -> std::io::Result<Child> {
    let mut child = quiet(&spawn.program)
        .args(&spawn.args)
        .stdin(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        // spd-say reads the next line only once it has spoken the last.
        std::thread::spawn(move || {
            let _ = stdin.write_all(spawn.stdin_text.as_bytes());
        });
    }
    Ok(child)
}

#[cfg(test)]
mod tests;
