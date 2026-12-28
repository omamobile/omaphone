// SPDX-License-Identifier: GPL-3.0-or-later
//! Whether the phone is locked, for the car window: it stays on the car's
//! display while the phone is locked, so it has to hide private things
//! itself.
//!
//! On Omamobile the answer comes from Hyprland, which enforces the session
//! lock (`j/locked` on its request socket, as omamobile-sensors asks).
//! Hyprland has no event for it, so it is polled while the car window is
//! open. logind's `LockedHint` and the ScreenSaver interface, which
//! omatel-agent reads, count too, but Omarchy's lock may set neither.
//!
//! Where there is a Hyprland, anything but a clear "unlocked" is locked.
//! Without one (another desktop), no answer at all means unlocked.

use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gtk4::{gio, glib};
use zbus::zvariant::OwnedObjectPath;
use zbus::Connection;

/// Time between questions while the car window is open.
pub const POLL: Duration = Duration::from_millis(500);
/// Time for one whole answer.
const TIMEOUT: Duration = Duration::from_millis(250);

/// What the compositors say about the session lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compositor {
    /// No Hyprland is running.
    Absent,
    Unlocked,
    /// Locked, or an answer that is late or makes no sense.
    Locked,
}

/// Put the sources together. `expected`: the session runs in Hyprland.
/// `hint`: `LockedHint` or an active ScreenSaver.
pub fn is_locked(compositor: Compositor, expected: bool, hint: bool) -> bool {
    hint || match compositor {
        Compositor::Locked => true,
        Compositor::Unlocked => false,
        Compositor::Absent => expected,
    }
}

/// Only a clear `"locked": false` is unlocked.
fn says_unlocked(reply: &str) -> bool {
    let compact: String = reply.chars().filter(|c| !c.is_whitespace()).collect();
    compact.starts_with('{') && compact.ends_with('}') && compact.contains("\"locked\":false")
}

/// Ask the compositor at this socket. None: nothing listens there (left
/// behind by one that has gone).
fn ask(socket: &Path) -> Option<bool> {
    let mut stream = match UnixStream::connect(socket) {
        Ok(s) => s,
        Err(e) if matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::NotFound) => {
            return None
        }
        Err(_) => return Some(true),
    };
    let reply = || -> std::io::Result<String> {
        let end = Instant::now() + TIMEOUT;
        stream.set_write_timeout(Some(TIMEOUT))?;
        stream.write_all(b"j/locked")?;
        let mut data = Vec::new();
        let mut chunk = [0u8; 1024];
        while data.len() < 4096 {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(ErrorKind::TimedOut.into());
            }
            stream.set_read_timeout(Some(left))?;
            match stream.read(&mut chunk)? {
                0 => break,
                n => data.extend_from_slice(&chunk[..n]),
            }
        }
        Ok(String::from_utf8_lossy(&data).into_owned())
    }();
    Some(!reply.is_ok_and(|r| says_unlocked(&r)))
}

/// Ask every Hyprland under this runtime directory: one locked is enough.
fn ask_compositors(runtime: &Path) -> Compositor {
    let Ok(dirs) = std::fs::read_dir(runtime.join("hypr")) else {
        return Compositor::Absent;
    };
    let mut found = Compositor::Absent;
    for d in dirs.flatten() {
        match ask(&d.path().join(".socket.sock")) {
            Some(true) => return Compositor::Locked,
            Some(false) => found = Compositor::Unlocked,
            None => {}
        }
    }
    found
}

/// The lock state's sources, connected once for the time they are polled.
pub struct LockProbe {
    runtime: Option<PathBuf>,
    expected: bool,
    system: Option<Connection>,
    session: Option<Connection>,
}

impl LockProbe {
    pub async fn new() -> Self {
        let bus = |c: zbus::Result<Connection>| c.ok();
        Self {
            runtime: std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
            expected: std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some(),
            system: timed(async { bus(Connection::system().await) }).await,
            session: timed(async { bus(Connection::session().await) }).await,
        }
    }

    #[cfg(test)]
    pub fn on_buses(system: Connection, session: Connection) -> Self {
        Self {
            runtime: None,
            expected: false,
            system: Some(system),
            session: Some(session),
        }
    }

    pub async fn locked(&self) -> bool {
        let compositor = match self.runtime.clone() {
            Some(dir) => gio::spawn_blocking(move || ask_compositors(&dir))
                .await
                .unwrap_or(Compositor::Locked),
            None => Compositor::Absent,
        };
        if is_locked(compositor, self.expected, false) {
            return true;
        }
        let hint = timed(self.locked_hint()).await.unwrap_or(false)
            || timed(self.screen_saver()).await.unwrap_or(false);
        is_locked(compositor, self.expected, hint)
    }

    /// logind's hint for the user's display session, as omatel-agent reads it.
    async fn locked_hint(&self) -> Option<bool> {
        const NAME: &str = "org.freedesktop.login1";
        let bus = self.system.as_ref()?;
        let user = zbus::Proxy::new(
            bus,
            NAME,
            "/org/freedesktop/login1/user/self",
            "org.freedesktop.login1.User",
        )
        .await
        .ok()?;
        let (_, path): (String, OwnedObjectPath) = user.get_property("Display").await.ok()?;
        if path.as_str() == "/" {
            return None;
        }
        let session = zbus::Proxy::new(bus, NAME, path, "org.freedesktop.login1.Session")
            .await
            .ok()?;
        session.get_property("LockedHint").await.ok()
    }

    async fn screen_saver(&self) -> Option<bool> {
        let saver = zbus::Proxy::new(
            self.session.as_ref()?,
            "org.freedesktop.ScreenSaver",
            "/org/freedesktop/ScreenSaver",
            "org.freedesktop.ScreenSaver",
        )
        .await
        .ok()?;
        saver.call("GetActive", &()).await.ok()
    }
}

async fn timed<T>(f: impl std::future::Future<Output = Option<T>>) -> Option<T> {
    glib::future_with_timeout(TIMEOUT, f).await.ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    struct Runtime(PathBuf);

    impl Runtime {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("omaphone-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("hypr")).unwrap();
            Self(dir)
        }

        /// A compositor that answers every question with `reply`, or takes
        /// the question and never answers.
        fn compositor(&self, name: &str, reply: Option<&'static str>) {
            let dir = self.0.join("hypr").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let l = UnixListener::bind(dir.join(".socket.sock")).unwrap();
            std::thread::spawn(move || {
                let mut silent = Vec::new();
                for mut s in l.incoming().flatten() {
                    let mut q = [0u8; 64];
                    let n = s.read(&mut q).unwrap_or(0);
                    assert_eq!(&q[..n], b"j/locked");
                    match reply {
                        Some(r) => s.write_all(r.as_bytes()).unwrap(),
                        None => silent.push(s),
                    }
                }
            });
        }
    }

    impl Drop for Runtime {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const LOCKED: Option<&str> = Some("{\n    \"locked\": true\n}\n");
    const UNLOCKED: Option<&str> = Some("{\n    \"locked\": false\n}\n");

    #[test]
    fn hyprland_says_locked_or_unlocked() {
        let r = Runtime::new("lock-plain");
        assert_eq!(ask_compositors(&r.0), Compositor::Absent);
        r.compositor("a", UNLOCKED);
        assert_eq!(ask_compositors(&r.0), Compositor::Unlocked);
        r.compositor("b", LOCKED);
        assert_eq!(ask_compositors(&r.0), Compositor::Locked);
    }

    #[test]
    fn unclear_hyprland_answers_count_as_locked() {
        for (name, reply) in [("silent", None), ("odd", Some("unknown request"))] {
            let r = Runtime::new(&format!("lock-{name}"));
            r.compositor("a", reply);
            assert_eq!(ask_compositors(&r.0), Compositor::Locked, "{name}");
        }
    }

    #[test]
    fn a_dead_compositors_socket_is_no_answer() {
        let r = Runtime::new("lock-dead");
        let dir = r.0.join("hypr/gone");
        std::fs::create_dir_all(&dir).unwrap();
        drop(UnixListener::bind(dir.join(".socket.sock")).unwrap());
        assert_eq!(ask_compositors(&r.0), Compositor::Absent);
        r.compositor("live", UNLOCKED);
        assert_eq!(ask_compositors(&r.0), Compositor::Unlocked);
    }

    #[test]
    fn any_source_can_lock() {
        use Compositor::*;
        assert!(!is_locked(Unlocked, true, false));
        assert!(is_locked(Locked, true, false));
        assert!(is_locked(Unlocked, true, true));
        // Hyprland should be there but doesn't answer.
        assert!(is_locked(Absent, true, false));
        // Another desktop: only the hint counts.
        assert!(!is_locked(Absent, false, false));
        assert!(is_locked(Absent, false, true));
    }
}
