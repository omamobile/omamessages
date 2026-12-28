// SPDX-License-Identifier: GPL-3.0-or-later
//! Whether the phone is locked, for the car window: the car display stays
//! on when the phone's own screen locks, so the lock screen doesn't cover
//! it.
//!
//! Hyprland is asked first (`j/locked` on its request socket), because
//! Omarchy's lock is a session lock that sets neither logind's LockedHint
//! nor the ScreenSaver interface. Then the two the agent asks. As in the
//! agent, a phone where nothing answers counts as unlocked; a Hyprland
//! that is there but gives no clear "unlocked" counts as locked.

use std::cell::RefCell;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use gtk4::{gio, glib};
use omatel_api::settings::Settings;
use zbus::zvariant::OwnedObjectPath;
use zbus::Connection;

const HYPRLAND_TIMEOUT: Duration = Duration::from_millis(250);
const DBUS_TIMEOUT: Duration = Duration::from_millis(300);

/// Whether the car window hides senders and text and refuses to send.
/// `details` is the owner's "Sender and text on the lock screen" setting.
pub fn hides(locked: bool, details: bool) -> bool {
    locked && !details
}

/// Hyprland's answer to `j/locked`: only a clear "false" is unlocked.
fn reply_is_locked(reply: &str) -> bool {
    let compact: String = reply.split_whitespace().collect();
    !compact.contains("\"locked\":false")
}

/// What one compositor says; None if nothing listens on the socket.
fn ask_hyprland(socket: &Path) -> Option<bool> {
    let mut s = match UnixStream::connect(socket) {
        Ok(s) => s,
        Err(e) if matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::NotFound) => {
            return None;
        }
        Err(_) => return Some(true),
    };
    let ask = || -> std::io::Result<String> {
        s.set_read_timeout(Some(HYPRLAND_TIMEOUT))?;
        s.set_write_timeout(Some(HYPRLAND_TIMEOUT))?;
        s.write_all(b"j/locked")?;
        let mut data = String::new();
        s.take(4096).read_to_string(&mut data)?;
        Ok(data)
    };
    Some(ask().map_or(true, |reply| reply_is_locked(&reply)))
}

/// Whether any Hyprland under `runtime` (`$XDG_RUNTIME_DIR`) is locked;
/// None when none is running.
pub fn hyprland_locked(runtime: &Path) -> Option<bool> {
    std::fs::read_dir(runtime.join("hypr"))
        .ok()?
        .flatten()
        .filter_map(|d| ask_hyprland(&d.path().join(".socket.sock")))
        .reduce(|a, b| a || b)
}

#[zbus::proxy(
    interface = "org.freedesktop.login1.User",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1/user/self"
)]
trait LoginUser {
    #[zbus(property)]
    fn display(&self) -> zbus::Result<(String, OwnedObjectPath)>;
}

#[zbus::proxy(
    interface = "org.freedesktop.login1.Session",
    default_service = "org.freedesktop.login1"
)]
trait LoginSession {
    #[zbus(property)]
    fn locked_hint(&self) -> zbus::Result<bool>;
}

#[zbus::proxy(
    interface = "org.freedesktop.ScreenSaver",
    default_service = "org.freedesktop.ScreenSaver",
    default_path = "/org/freedesktop/ScreenSaver"
)]
trait ScreenSaver {
    fn get_active(&self) -> zbus::Result<bool>;
}

async fn logind_locked(system: &Connection) -> zbus::Result<bool> {
    use zbus::proxy::CacheProperties::No;
    let user = LoginUserProxy::builder(system)
        .cache_properties(No)
        .build()
        .await?;
    let (_, path) = user.display().await?;
    if path.as_str() == "/" {
        return Ok(false);
    }
    LoginSessionProxy::builder(system)
        .path(path)?
        .cache_properties(No)
        .build()
        .await?
        .locked_hint()
        .await
}

async fn screensaver_active(session: &Connection) -> zbus::Result<bool> {
    ScreenSaverProxy::new(session).await?.get_active().await
}

/// Asks about the lock, keeping its two bus connections.
#[derive(Default)]
pub struct LockProbe {
    system: RefCell<Option<Connection>>,
    session: RefCell<Option<Connection>>,
}

impl LockProbe {
    async fn locked(&self) -> bool {
        if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
            let hyprland = gio::spawn_blocking(move || hyprland_locked(Path::new(&runtime))).await;
            if !matches!(hyprland, Ok(None | Some(false))) {
                return true;
            }
        }
        let system = self.system.borrow().clone();
        let logind = glib::future_with_timeout(DBUS_TIMEOUT, async {
            let conn = match system {
                Some(c) => c,
                None => Connection::system().await?,
            };
            *self.system.borrow_mut() = Some(conn.clone());
            logind_locked(&conn).await
        });
        if matches!(logind.await, Ok(Ok(true))) {
            return true;
        }
        let session = self.session.borrow().clone();
        let saver = glib::future_with_timeout(DBUS_TIMEOUT, async {
            let conn = match session {
                Some(c) => c,
                None => Connection::session().await?,
            };
            *self.session.borrow_mut() = Some(conn.clone());
            screensaver_active(&conn).await
        });
        matches!(saver.await, Ok(Ok(true)))
    }

    /// Whether the car window must hide messages now. The setting is read
    /// again each time, as the agent does.
    pub async fn hides_messages(&self) -> bool {
        self.locked().await && hides(true, Settings::load().lockscreen_details)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn a_locked_phone_hides_messages_unless_the_owner_allows_them() {
        assert!(hides(true, false));
        assert!(!hides(true, true));
        assert!(!hides(false, false));
        assert!(!hides(false, true));
        assert!(!Settings::default().lockscreen_details);
    }

    #[test]
    fn only_a_clear_unlocked_answer_counts() {
        assert!(!reply_is_locked("{\n    \"locked\": false\n}"));
        assert!(reply_is_locked("{\"locked\": true}"));
        assert!(reply_is_locked("unknown request"));
        assert!(reply_is_locked(""));
    }

    #[test]
    fn asks_every_hyprland_under_the_runtime_directory() {
        let root = std::env::temp_dir().join(format!("omamessages-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let serve = |name: &str, reply: &'static str| {
            let dir = root.join("hypr").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let l = UnixListener::bind(dir.join(".socket.sock")).unwrap();
            std::thread::spawn(move || {
                for s in l.incoming() {
                    let mut s = s.unwrap();
                    let mut request = [0; 8];
                    s.read_exact(&mut request).unwrap();
                    assert_eq!(&request, b"j/locked");
                    s.write_all(reply.as_bytes()).unwrap();
                }
            });
        };
        assert_eq!(hyprland_locked(&root), None);

        let stale = root.join("hypr/stale");
        std::fs::create_dir_all(&stale).unwrap();
        drop(UnixListener::bind(stale.join(".socket.sock")).unwrap());
        assert_eq!(hyprland_locked(&root), None, "a socket left behind");

        serve("a", "{\"locked\": false}");
        assert_eq!(hyprland_locked(&root), Some(false));
        serve("b", "{\"locked\": true}");
        assert_eq!(hyprland_locked(&root), Some(true), "any one locked");
        let _ = std::fs::remove_dir_all(&root);
    }
}
