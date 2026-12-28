# omamessages

omamessages is Omamobile's **Messages** app. It is laid out for a phone held
upright (480 logical pixels wide) and follows your Omarchy theme. It
behaves like AOSP's Messaging app; none of AOSP's code is used.

Messages talks to the modem through **omatel-agent**, the background service
it shares with Phone, from the
[omatel](https://github.com/omamobile/omatel) repository. The agent keeps
running when the app is closed: it stores every incoming SMS and MMS, notifies you with an inline reply, and sends messages.
MMS (pictures, other attachments and group conversations) go through
mmsd-tng, which the agent talks to.
Messages reads the same stores and address book as the agent, and uses
omatel's shared crates, pinned to an omatel release tag.

## What you get

- The conversation list, with pinned conversations first, archived and
  muted conversations, unread counts, drafts, and full-text search.
- Threads with bubbles, day separators and the state of each message
  (Sending, Sent, Delivered, Not sent with a tap to retry). Older messages
  load as you scroll up. The composer counts SMS parts.
- MMS: pictures (JPEG, PNG, GIF and WebP, up to 25 megapixels) shown in
  their bubbles, those of people who aren't in your contacts after a tap;
  other attachments as a file row. A tap opens pictures, videos and sounds
  in the app your desktop picks, asks first for contact cards, calendars
  and PDFs, and offers to save anything else, also a file whose name
  doesn't fit its type. The attach button picks
  pictures (or any file) for the next message, shown above the composer
  until it goes. Group conversations show who wrote each message.
- Writing to a contact, to any number, or to several people at once (the
  + on a suggestion adds a person to a group message), blocking, and
  settings (notifications, what the lock screen shows, delivery reports,
  and mmsd-tng's MMSC, MMS proxy, MMS APN and this phone's own number).
- Export and import of all messages as JSON (`omamessages --export FILE`,
  `--import FILE`; the format is in omatel's `docs/export-format.md`).
- `sms:`, `smsto:`, `mms:` and `mmsto:` links, with `?body=`.
- A car display (`omamessages --car`): a second landscape window in the
  same process for Android Auto / linux-auto, with large tap targets,
  read aloud, voice reply and quick replies.

Not yet: RCS (not planned). Messages doesn't shrink pictures to the
carrier's size limit yet (the agent says when one is too big). The agent
takes their metadata out, so they don't say where they were taken.

**MMS settings.** mmsd-tng keeps the carrier's MMSC, MMS proxy and MMS APN
and this phone's own number in `~/.mms/modemmanager/mms`. Messages'
settings change them through mmsd-tng's own D-Bus interface while it runs
(they apply at once), and in that file while it doesn't (mmsd-tng reads it
when it starts). An empty MMSC lets mmsd-tng look the carrier up; an empty
proxy is "none".

The own number is what leaves this phone out of a group's members.
mmsd-tng goes by the SIM's when ModemManager gives one, and then takes no
other. Where it doesn't, as on a phone whose modem runs through
`omamobile-mmd`, fill it in before the first group message, with or without
the country code (Messages adds the region's). mmsd-tng 2.6.4 doesn't apply
it again when it starts;
[mmsd!133](https://gitlab.com/kop316/mmsd/-/merge_requests/133), merged
after that release, fixes that.

## Install

On Omamobile, install the `omamessages` package; it brings in
`omatel-agent`. Start the agent once for your user:

```
systemctl --user enable --now omatel-agent
```

To build the package from a checkout, run `bin/install` on the phone, or
`bin/cross package` on an x86_64 laptop (see
[docs/development.md](docs/development.md)).

## Use

Open **Messages** from the app launcher, or:

```
omamessages                          # the conversation list
omamessages sms:+12025550100?body=hi # a new message, filled in (never sent by itself)
omamessages --compose
omamessages --car                    # the car display window (Android Auto / linux-auto)
omamessages --export FILE            # all messages as JSON; --import FILE
```

Without the agent the app still shows its data, with a banner saying the
service isn't running.

## Car display

`omamessages --car` opens a second window in the **same process**, titled
**Messages (Car)** (CSS class `car-window`), so Hyprland can send only that
window to the landscape car screen (`800x480` or `1280x720`). The phone
window stays put. Closing one window does not quit the other; both share
the live `omatel-agent` connection, conversations and read state.

If Messages is already running, `--car` is forwarded to that instance. The
Car Viewport Shell can also call the GApplication actions
`app.open-car-window` and `app.close-car-window`:

```
gapplication action org.omamobile.Messages open-car-window
gapplication action org.omamobile.Messages close-car-window
```

The car window is touch-only, with no on-screen keyboard:

- **It shows who wrote, not what.** Read Aloud speaks the new messages
  (`spd-say`, `espeak-ng` or `piper` when installed). They count as read
  once they were read to the end, not when the conversation opens. A
  picture without text is announced as "Picture", and in a group each
  message starts with who wrote it.
- **Voice Reply** (`voxtype` when installed) shows the dictated words and
  reads them back. Nothing is sent until you tap Send; Try Again and
  Cancel are next to it. Opening another conversation, going back or
  closing the window cancels the reply.
- **Quick replies** go out with one tap.
- **While the phone is locked** it shows only whether there is a new
  message, and it can't send, unless Settings > "Sender and text on the
  lock screen" is on. The lock is read from Hyprland, logind and
  `org.freedesktop.ScreenSaver`; if none of them answers, the phone counts
  as unlocked.

## Where things are kept

| What | Where |
| --- | --- |
| Messages, block list | `~/.local/share/omatel/messages.db, blocked.db` |
| Contacts | `~/.local/share/contacts/<book>/*.vcf` |
| Settings | `~/.config/omatel/settings.toml` |
| Logs | `journalctl -t omamessages` (states only, never numbers or text) |

omamessages is released under the GNU General Public License, version 3 or
later. Its theme support comes from omatel's `omatel-theme`, adapted from
[gliff](https://github.com/omacom/gliff) (MIT); see NOTICE.
