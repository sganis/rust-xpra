// src/server/session.rs
// What a session has on disk and around it: its private directory, its X server, and the
// `_proxy` command that joins an ssh connection to its socket.
use std::fs::{self, DirBuilder, File};
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use log::debug;
use x11rb::rust_connection::{DefaultStream, RustConnection};
use xpra::net::rand::secure_random_bytes;

use crate::server::Result;
use crate::server::screen::LARGEST;

const COOKIE: &[u8] = b"MIT-MAGIC-COOKIE-1";
const XVFB_TIMEOUT: Duration = Duration::from_secs(10);

// Not under $XDG_RUNTIME_DIR: that one is deleted when the user's last login ends, which is
// exactly when a session has to stay reachable.
fn base() -> PathBuf {
    PathBuf::from(format!("/tmp/xpra-server-{}", unsafe { libc::getuid() }))
}

// Create a directory only we can enter, or check that the one already there is such a one: /tmp
// is shared, so somebody else could have made it first.
fn private_dir(path: &PathBuf) -> Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e.into()),
        _ => {}
    }
    let meta = fs::symlink_metadata(path)?;
    let ours = meta.is_dir() && meta.uid() == unsafe { libc::getuid() };
    if !ours || meta.permissions().mode() & 0o077 != 0 {
        return Err(format!("{} is not a private directory of this user", path.display()).into());
    }
    Ok(())
}

// One Xauthority entry: a big-endian family, then the address, display number, protocol name and
// cookie, each with its length ahead of it. Family 0xffff matches any address.
fn auth_entry(display: u32, cookie: &[u8]) -> Vec<u8> {
    let mut entry = vec![0xff, 0xff];
    for field in [b"".as_slice(), display.to_string().as_bytes(), COOKIE, cookie] {
        entry.extend_from_slice(&(field.len() as u16).to_be_bytes());
        entry.extend_from_slice(field);
    }
    entry
}

// Dropping it takes the X server down and removes the directory.
pub struct Session {
    pub display: u32,
    dir: PathBuf,
    xvfb: Child,
}

impl Session {
    pub fn start(display: u32, xvfb: &str) -> Result<(Session, RustConnection)> {
        let x_socket = format!("/tmp/.X11-unix/X{display}");
        // checked first, since connecting below must never reach somebody else's display
        if UnixStream::connect(&x_socket).is_ok() {
            return Err(format!("display :{display} is already in use").into());
        }
        private_dir(&base())?;
        let dir = base().join(display.to_string());
        private_dir(&dir)?;
        let mut cookie = [0u8; 16];
        secure_random_bytes(&mut cookie);
        let auth = dir.join("Xauthority");
        let _ = fs::remove_file(&auth);
        File::options().write(true).create_new(true).mode(0o600).open(&auth)?
            .write_all(&auth_entry(display, &cookie))?;
        let mut command = Command::new(xvfb);
        command.arg(format!(":{display}"))
            .args(["-screen", "0", &format!("{}x{}x24+32", LARGEST.0, LARGEST.1)])
            .args(["-nolisten", "tcp", "-noreset", "-dpi", "96"])
            .args(["+extension", "GLX", "+extension", "Composite", "+extension", "RANDR", "+extension", "RENDER"])
            .arg("-auth").arg(&auth).stdin(Stdio::null());
        // so that it never outlives us, however we go
        unsafe {
            command.pre_exec(|| match libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            });
        }
        let child = command.spawn().map_err(|e| format!("cannot run {xvfb}: {e}"))?;
        let mut session = Session { display, dir, xvfb: child };
        let deadline = Instant::now() + XVFB_TIMEOUT;
        let stream = loop {
            if let Ok(stream) = UnixStream::connect(&x_socket) {
                break stream;
            }
            if let Some(status) = session.xvfb.try_wait()? {
                return Err(format!("{xvfb} failed to start: {status}").into());
            }
            if Instant::now() > deadline {
                return Err(format!("{xvfb} is not answering").into());
            }
            thread::sleep(Duration::from_millis(3));
        };
        let (stream, _) = DefaultStream::from_unix_stream(stream)?;
        let x = RustConnection::connect_to_stream_with_auth_info(stream, 0, COOKIE.to_vec(), cookie.to_vec())?;
        Ok((session, x))
    }

    pub fn listen(&self) -> Result<UnixListener> {
        let socket = self.dir.join("socket");
        let _ = fs::remove_file(&socket);
        Ok(UnixListener::bind(socket)?)
    }

    // Run the application, for a screen of this resolution: see `resources` for the rest of it.
    pub fn spawn(&self, command: &[String], dpi: u32) -> Result<Child> {
        let mut child = Command::new(&command[0]);
        child.args(&command[1..])
            .env("DISPLAY", format!(":{}", self.display))
            .env("XAUTHORITY", self.dir.join("Xauthority"))
            // or else it follows from the height of the display, which makes for a huge pointer
            .env("XCURSOR_SIZE", "24")
            // Java waits for a window manager to put its windows into others, and gets the place of
            // everything in them wrong when none does
            .env("_JAVA_AWT_WM_NONREPARENTING", "1")
            // Qt 5 would round 150% up to 200%
            .env("QT_SCALE_FACTOR_ROUNDING_POLICY", "PassThrough");
        // Java does not look at the resources, and knows whole numbers only
        let scale = (dpi + 48) / 96;
        if scale > 1 {
            let own = std::env::var("JAVA_TOOL_OPTIONS").unwrap_or_default();
            child.env("JAVA_TOOL_OPTIONS", format!("-Dsun.java2d.uiScale={scale} {own}"));
        }
        child.spawn()
            .map_err(|e| format!("cannot run {}: {e}", command[0]).into())
    }
}

// The X resources that have applications draw for a screen of this resolution. The font xterm uses by
// default is a bitmap, which has a single size.
pub fn resources(dpi: u32) -> String {
    format!("Xft.dpi:\t{dpi}\nXTerm*faceName:\tmonospace\n")
}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe { libc::kill(self.xvfb.id() as i32, libc::SIGTERM); }
        let _ = self.xvfb.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn connect(display: Option<u32>) -> Result<UnixStream> {
    let socket = |display: u32| base().join(display.to_string()).join("socket");
    if let Some(display) = display {
        return UnixStream::connect(socket(display))
            .map_err(|e| format!("no session on display :{display}: {e}").into());
    }
    let mut live: Vec<(u32, UnixStream)> = fs::read_dir(base()).into_iter().flatten().flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .filter_map(|display| Some((display, UnixStream::connect(socket(display)).ok()?)))
        .collect();
    match live.len() {
        0 => Err("no session is running".into()),
        1 => Ok(live.remove(0).1),
        _ => {
            let displays: Vec<String> = live.iter().map(|(display, _)| format!(":{display}")).collect();
            Err(format!("several sessions are running, choose one: {}", displays.join(" ")).into())
        }
    }
}

// A plain read and write loop: `std::io::copy` uses splice() on sshd's pipes, and stalled there.
fn relay(mut from: impl Read, mut to: impl Write) {
    let mut buffer = vec![0u8; 256 * 1024];
    loop {
        match from.read(&mut buffer) {
            Ok(n) if n > 0 && to.write_all(&buffer[..n]).is_ok() => {}
            end => {
                debug!("relay finished: {end:?}");
                return;
            }
        }
    }
}

// Join stdin and stdout, which are the ssh connection, to the session's socket.
pub fn proxy(display: Option<u32>) -> Result<()> {
    let socket = connect(display)?;
    let to_server = socket.try_clone()?;
    // the file descriptors themselves, since `Stdout` would buffer
    let stdin = File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    let stdout = File::from(std::io::stdout().as_fd().try_clone_to_owned()?);
    thread::spawn(move || {
        relay(stdin, &to_server);
        // the client is gone: this ends the other direction too
        let _ = to_server.shutdown(std::net::Shutdown::Both);
    });
    relay(socket, stdout);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_authority_entry_is_length_prefixed_fields() {
        assert_eq!(auth_entry(17, &[1, 2]), [
            &[0xff, 0xff, 0, 0, 0, 2][..], b"17", &[0, 18], b"MIT-MAGIC-COOKIE-1", &[0, 2, 1, 2],
        ].concat());
    }

    #[test]
    fn a_directory_others_can_enter_is_refused() {
        let dir = std::env::temp_dir().join(format!("xpra-server-test-{}", std::process::id()));
        private_dir(&dir).unwrap();
        // again: it exists now, and is still ours
        private_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(private_dir(&dir).is_err());
        fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn relay_copies_until_the_end() {
        let data = vec![7u8; 1_000_000];
        let mut out = Vec::new();
        relay(&data[..], &mut out);
        assert_eq!(out, data);
    }
}
