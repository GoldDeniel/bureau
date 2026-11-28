//! Native directory picking for the board's "project path" fields.
//!
//! A browser cannot hand back an absolute filesystem path, and a web file input
//! returns a fake one (`C:\fakepath\…`). Bureau runs on the same machine as the
//! board, so the honest answer is to ask the desktop to draw its own picker and
//! use whatever it returns — a real `kdialog`/`zenity`/`yad` folder dialog.
//!
//! The server is usually a *system* service (`bureau@<user>.service`), which has
//! no `DISPLAY`, `WAYLAND_DISPLAY` or `DBUS_SESSION_BUS_ADDRESS`. A picker
//! spawned there has no desktop to appear on, so the session environment is
//! rebuilt from the logged-in user's own `/run/user/<uid>` and X socket rather
//! than guessed.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// How long one picker dialog may stay open before it is dismissed.
///
/// A dialog waits for a human, so this is generous; it exists so a forgotten
/// dialog cannot pin a request thread forever.
const PICK_TIMEOUT: Duration = Duration::from_secs(300);

/// Which dialog binary is on this machine, in the order KDE users expect.
fn dialog_kind() -> Option<&'static str> {
    ["kdialog", "zenity", "yad"]
        .into_iter()
        .find(|b| which(b).is_some())
}

fn which(bin: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(bin))
        .find(|p| p.is_file())
}

/// The environment a GUI dialog needs, rebuilt for the user who owns the
/// session.
///
/// Under systemd there is no session bus or display, so the values are derived:
/// the runtime dir is `/run/user/<uid>` (systemd creates it per login), the
/// Wayland socket and X socket are discovered on disk, and the dbus address
/// points at the per-user bus if it exists. Anything already present in our own
/// environment wins, so running the server from a terminal keeps working.
fn session_env() -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = Vec::new();
    let uid = unsafe { libc_getuid() };
    let runtime = format!("/run/user/{uid}");

    let have = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    // Plain function, not a closure: `set` borrowed `env` for its whole life,
    // which blocked the `retain` below.
    fn set(env: &mut Vec<(String, String)>, k: &str, v: String) {
        env.push((k.to_string(), v));
    }

    // XDG_RUNTIME_DIR / DBUS: the per-user bus is what makes a KDE dialog a KDE
    // dialog instead of a bare GTK one.
    let runtime = have("XDG_RUNTIME_DIR").unwrap_or(runtime);
    let bus = Path::new(&runtime).join("bus");
    if bus.exists() && have("DBUS_SESSION_BUS_ADDRESS").is_none() {
        set(&mut env, "DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}", bus.display()));
    }
    set(&mut env, "XDG_RUNTIME_DIR", runtime.clone());

    if let Some(d) = have("DISPLAY") {
        set(&mut env, "DISPLAY", d);
    } else if Path::new("/tmp/.X11-unix/X0").exists() {
        set(&mut env, "DISPLAY", ":0".into());
    }

    // XAUTHORITY is the one that actually stops the dialog appearing: Qt opens
    // the X connection, gets "Authorization required", and dies before any
    // window is mapped. The file has a random name (`xauth_tNBHgv`), so it is
    // discovered in the runtime dir rather than guessed.
    if let Some(a) = have("XAUTHORITY") {
        set(&mut env, "XAUTHORITY", a);
    } else if let Some(found) = xauthority_in(Path::new(&runtime)) {
        set(&mut env, "XAUTHORITY", found.display().to_string());
    }

    if let Some(w) = have("WAYLAND_DISPLAY") {
        set(&mut env, "WAYLAND_DISPLAY", w);
        // Let Qt use the native Wayland path rather than being dragged onto
        // XWayland by a stray DISPLAY — this is what the desktop session does.
        set(&mut env, "QT_QPA_PLATFORM", "wayland;xcb".into());
    } else if Path::new(&runtime).join("wayland-0").exists() {
        set(&mut env, "WAYLAND_DISPLAY", "wayland-0".into());
        set(&mut env, "QT_QPA_PLATFORM", "wayland;xcb".into());
    }
    if let Some(p) = have("QT_QPA_PLATFORM") {
        // an inherited preference beats our default
        env.retain(|(k, _)| k != "QT_QPA_PLATFORM");
        env.push(("QT_QPA_PLATFORM".to_string(), p));
    }

    for k in ["XDG_SESSION_TYPE", "XDG_CURRENT_DESKTOP", "XDG_SESSION_DESKTOP"] {
        if let Some(v) = have(k) {
            set(&mut env, k, v);
        }
    }
    env
}

/// Find the session's X authority file.
///
/// KDE writes `xauth_<random>` into the runtime dir, so the name cannot be
/// constructed — it is read from the directory. Falls back to `~/.Xauthority`
/// for X11 sessions that still use the classic location.
fn xauthority_in(runtime: &Path) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = std::fs::read_dir(runtime)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("xauth_"))
        })
        .collect();
    candidates.sort();
    if let Some(found) = candidates.pop() {
        return Some(found);
    }
    let classic = PathBuf::from(std::env::var("HOME").ok()?).join(".Xauthority");
    classic.is_file().then_some(classic)
}

/// `getuid()` without pulling in the `libc` crate's types everywhere.
///
/// SAFETY: `getuid` is always safe to call and cannot fail.
unsafe fn libc_getuid() -> u32 {
    unsafe extern "C" {
        fn getuid() -> u32;
    }
    unsafe { getuid() }
}

/// Whether this machine can actually show a picker.
///
/// The XDG portal counts first: it is the desktop's own chooser (KDE's
/// `KFileWidget`, i.e. the Dolphin dialog) rather than a bare Qt file dialog,
/// and it is the only path that works under a Flatpak sandbox.
pub fn available() -> bool {
    portal_available() || dialog_kind().is_some()
}

/// Does this session expose `org.freedesktop.portal.Desktop`?
fn portal_available() -> bool {
    let mut cmd = Command::new("gdbus");
    cmd.args([
        "call",
        "--session",
        "--dest",
        "org.freedesktop.portal.Desktop",
        "--object-path",
        "/org/freedesktop/portal/desktop",
        "--method",
        "org.freedesktop.DBus.Peer.Ping",
    ]);
    for (k, v) in session_env() {
        cmd.env(k, v);
    }
    cmd.stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Ask the desktop for a directory and return the absolute path.
///
/// Tries the XDG portal first (native KDE/Dolphin chooser), then falls back to
/// `kdialog`/`zenity`/`yad`. `start` is where the dialog opens: the value
/// already in the field, else the user's home. `parent` is the board's window
/// handle so the chooser is a modal child of it instead of a stray window.
/// Returns `Ok(None)` when the human cancels — that is a normal answer, not an
/// error.
pub fn pick_directory(start: Option<&str>, parent: Option<&str>) -> Result<Option<String>> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
    let dir = start
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| PathBuf::from(&home));

    if portal_available() {
        match pick_via_portal(&dir, parent) {
            // A portal that answers "cancelled" is final: do not then fall back
            // to a second dialog the user would have to dismiss twice.
            Ok(answer) => return Ok(answer),
            Err(e) => {
                // A *broken* portal (no backend, wrong bus) falls through to the
                // classic dialog rather than failing the click outright.
                last_portal_error(e);
            }
        }
    }
    pick_via_binary(&dir)
}

/// The last portal failure, surfaced by the API when the fallback also fails so
/// the message names both attempts instead of only the second.
static PORTAL_ERR: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn last_portal_error(e: anyhow::Error) {
    if let Ok(mut slot) = PORTAL_ERR.lock() {
        *slot = Some(e.to_string());
    }
}

fn portal_error() -> Option<String> {
    PORTAL_ERR.lock().ok().and_then(|s| s.clone())
}

/// The portal handshake, done properly over a single D-Bus connection.
///
/// `OpenFile` returns a request handle and the answer arrives later as a
/// `Response` signal on that handle. The crucial detail: **the request lives
/// only as long as the client that opened it stays connected.** Shelling out to
/// `gdbus call` disconnects the moment it prints the handle, so the portal
/// tears the request down and the signal never fires — which is why this uses
/// one `zbus` connection for both the call and the signal.
fn pick_via_portal(dir: &Path, parent: Option<&str>) -> Result<Option<String>> {
    let token = format!("bureau_{}", std::process::id());
    let title = "Choose the project directory";
    let parent = parent.unwrap_or("").to_string();

    let runtime = session_env()
        .into_iter()
        .find(|(k, _)| k == "XDG_RUNTIME_DIR")
        .map(|(_, v)| v);
    let bus_addr = session_env()
        .into_iter()
        .find(|(k, _)| k == "DBUS_SESSION_BUS_ADDRESS")
        .map(|(_, v)| v)
        .unwrap_or_else(|| {
            let rt = runtime.clone().unwrap_or_else(|| "/run/user/1000".into());
            format!("unix:path={rt}/bus")
        });

    zbus::block_on(async move {
        let conn = zbus::connection::Builder::address(bus_addr.as_str())
            .context("could not parse the session bus address")?
            .build()
            .await
            .context("could not connect to the session bus for the portal")?;

        // Subscribe BEFORE the call: a Response emitted into the void is
        // indistinguishable from a cancel.
        let mut signals = zbus::MessageStream::from(&conn);

        let opts = zbus::zvariant::Value::from(zbus::zvariant::Dict::from({
            let mut d = std::collections::HashMap::new();
            d.insert("directory", zbus::zvariant::Value::from(true));
            d.insert("multiple", zbus::zvariant::Value::from(false));
            d.insert("modal", zbus::zvariant::Value::from(true));
            d.insert("handle_token", zbus::zvariant::Value::from(token.clone()));
            // The portal wants a NUL-terminated byte string for a folder.
            d.insert(
                "current_folder",
                zbus::zvariant::Value::from(format!("{}\0", dir.display()).as_bytes()),
            );
            d
        }));

        let reply = conn
            .call_method(
                Some("org.freedesktop.portal.Desktop"),
                "/org/freedesktop/portal/desktop",
                Some("org.freedesktop.portal.FileChooser"),
                "OpenFile",
                &(parent.as_str(), title, opts),
            )
            .await
            .context("the desktop portal refused the FileChooser request")?;
        let handle: zbus::zvariant::OwnedObjectPath = reply
            .body()
            .deserialize()
            .context("the portal returned an unreadable request handle")?;

        // Wait for Response on that handle.
        use futures_util::StreamExt;
        let deadline = std::time::Instant::now() + PICK_TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                anyhow::bail!("the directory picker was left open too long");
            }
            let msg = match tokio::time::timeout(left, signals.next()).await {
                Ok(Some(Ok(m))) => m,
                Ok(Some(Err(e))) => anyhow::bail!("session bus error: {e}"),
                Ok(None) | Err(_) => anyhow::bail!("the directory picker was left open too long"),
            };
            let h = msg.header();
            if msg.message_type() != zbus::message::Type::Signal
                || h.interface().map(|i| i.as_str()) != Some("org.freedesktop.portal.Request")
                || h.member().map(|m| m.as_str()) != Some("Response")
            {
                continue;
            }
            if h.path().map(|p| p.as_str()) != Some(handle.as_str()) {
                continue;
            }
            let body: (u32, std::collections::HashMap<String, zbus::zvariant::OwnedValue>) = msg
                .body()
                .deserialize()
                .context("unreadable portal Response")?;
            let (code, results) = body;
            // 0 = picked, 1 = dismissed, 2 = closed some other way.
            if code != 0 {
                return Ok(None);
            }
            let Some(uris) = results.get("uris") else {
                return Ok(None);
            };
            let uris: Vec<String> = uris
                .try_clone()
                .ok()
                .and_then(|v| v.try_into().ok())
                .unwrap_or_default();
            return Ok(uris.into_iter().next().map(|u| clean_path(&u)));
        }
    })
}

/// Every `file://…` string inside a portal `a{sv}` results map.
fn collect_uris(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(i) = rest.find("file://") {
        let tail = &rest[i..];
        let end = tail.find('"').unwrap_or(tail.len());
        out.push(tail[..end].to_string());
        rest = &tail[end..];
    }
    out
}

/// The classic dialog, for a session with no portal (a bare X server, another
/// desktop, or an older distro).
fn pick_via_binary(dir: &Path) -> Result<Option<String>> {
    let kind = dialog_kind().context("no directory picker on this machine").map_err(|e| {
        match portal_error() {
            Some(p) => e.context(format!("the desktop portal also failed: {p}")),
            None => e,
        }
    })?;

    let mut cmd = Command::new(kind);
    match kind {
        // KDE: `--title` before the positional path.
        "kdialog" => {
            cmd.arg("--title").arg("Choose the project directory");
            cmd.arg("--getexistingdirectory").arg(dir);
        }
        // zenity/yad share the flag shape.
        _ => {
            cmd.arg("--file-selection")
                .arg("--directory")
                .arg("--title")
                .arg("Choose the project directory");
            cmd.arg(format!("--filename={}/", dir.display()));
        }
    }
    for (k, v) in session_env() {
        cmd.env(k, v);
    }
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());

    let mut child = cmd
        .spawn()
        .with_context(|| format!("could not start {kind}"))?;

    // Poll rather than block so a forgotten dialog cannot pin the request.
    let started = Instant::now();
    loop {
        match child.try_wait()? {
            Some(status) => {
                let out = child.wait_with_output()?;
                if !status.success() {
                    // A cancelled dialog exits non-zero and must not read as a
                    // server error.
                    return Ok(None);
                }
                let picked = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if picked.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(clean_path(&picked)));
            }
            None if started.elapsed() > PICK_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!("the directory picker was left open too long and was closed");
            }
            None => std::thread::sleep(Duration::from_millis(120)),
        }
    }
}

/// Normalise what a dialog returns: trailing slashes trimmed, and `file://` URIs
/// decoded in case a backend returns them instead of a bare path.
fn clean_path(raw: &str) -> String {
    let p = raw.strip_prefix("file://").unwrap_or(raw);
    let p = if p.contains('%') { percent_decode(p) } else { p.to_string() };
    let trimmed = p.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".into()
    } else {
        trimmed.to_string()
    }
}

/// Minimal `%XX` decoding — directory names contain spaces and quotes often
/// enough that a `file://` URI would otherwise land on disk wrong.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(b) = u8::from_str_radix(hex, 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trailing_slashes_are_trimmed_but_root_survives() {
        assert_eq!(clean_path("/home/you/Projects/margdawn/"), "/home/you/Projects/margdawn");
        assert_eq!(clean_path("/home/you/Projects/margdawn"), "/home/you/Projects/margdawn");
        assert_eq!(clean_path("/"), "/", "the root directory must not become empty");
    }

    #[test]
    fn a_file_uri_is_decoded_into_a_real_path() {
        assert_eq!(clean_path("file:///home/you/My%20Project/"), "/home/you/My Project");
        assert_eq!(clean_path("file:///tmp/a%2Bb"), "/tmp/a+b");
    }

    /// The session env must always carry the runtime dir, or a system-service
    /// dialog has nothing to display on: that is the bug this module exists for.
    #[test]
    fn session_env_always_names_a_runtime_dir() {
        let env = session_env();
        let k: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert!(k.contains(&"XDG_RUNTIME_DIR"), "got {k:?}");
    }
}
