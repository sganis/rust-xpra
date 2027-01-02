// src/server/session.rs
// What a session has on disk and around it: its private directory, its X server, and the
// `_proxy` command that joins an ssh connection to its socket.
use std::fs::{self, DirBuilder, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use log::{debug, warn};
use x11rb::rust_connection::{DefaultStream, RustConnection};
use xpra::net::rand::secure_random_bytes;

use crate::server::Result;
use crate::server::screen::LARGEST;

const COOKIE: &[u8] = b"MIT-MAGIC-COOKIE-1";
const XVFB_TIMEOUT: Duration = Duration::from_secs(10);
// what to choose a display from: above those of ssh's X11 forwarding
const DISPLAYS: std::ops::Range<u32> = 100..1000;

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

// What ends a session from outside: the rest of it is done as when the application exits, with a goodbye
// to the client and nothing left behind. SIGUSR2 is Grid Engine's word, with `qsub -notify`, that it is
// about to kill the job. It goes to every process of that one, and often comes with a SIGTERM.
const SIGNALS: [i32; 3] = [libc::SIGTERM, libc::SIGINT, libc::SIGUSR2];
// how long that may take: a signal after this ends the process as it is
const ENDING: Duration = Duration::from_secs(3);

fn mask(signals: &[i32]) -> libc::sigset_t {
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        signals.iter().for_each(|signal| { libc::sigaddset(&mut set, *signal); });
        set
    }
}

// To be called before there is any other thread, since they all take the mask of the one they come from.
pub fn wait_for_signal(tell: impl FnOnce(i32) + Send + 'static) {
    let set = mask(&SIGNALS);
    unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()); }
    thread::spawn(move || {
        let wait = || unsafe {
            let mut signal = 0;
            libc::sigwait(&set, &mut signal);
            signal
        };
        tell(wait());
        let told = Instant::now();
        loop {
            let signal = wait();
            if told.elapsed() > ENDING {
                std::process::exit(128 + signal);
            }
        }
    });
}

// A process that we start would be deaf to those signals too. Only what may run between fork and exec.
fn hear_signals(command: &mut Command) {
    unsafe {
        command.pre_exec(|| {
            libc::pthread_sigmask(libc::SIG_SETMASK, &mask(&[]), std::ptr::null_mut());
            Ok(())
        });
    }
}

// A file descriptor that was left open for us, and that what we start is not to inherit.
pub fn take_fd(fd: i32) -> File {
    unsafe {
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        File::from_raw_fd(fd)
    }
}

// For what must never outlive us, however we go.
fn die_with_us(command: &mut Command) {
    hear_signals(command);
    unsafe {
        command.pre_exec(|| {
            // we need them until the end, see `SIGNALS`
            libc::signal(libc::SIGUSR2, libc::SIG_IGN);
            match libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            }
        });
    }
}

// Start a session bus with this environment, which is also what the services it starts get.
fn start_bus(environment: &[(&str, String)]) -> Result<(Child, String)> {
    let mut command = Command::new("dbus-daemon");
    command.args(["--session", "--nofork", "--nopidfile", "--print-address"])
        .envs(environment.iter().map(|(name, value)| (name, value)))
        .stdin(Stdio::null()).stdout(Stdio::piped());
    die_with_us(&mut command);
    let mut bus = command.spawn()?;
    let mut address = String::new();
    BufReader::new(bus.stdout.take().ok_or("no output")?).read_line(&mut address)?;
    if address.trim().is_empty() {
        return Err(format!("it ended: {}", bus.wait()?).into());
    }
    Ok((bus, address.trim().to_string()))
}

// An application that snapd starts, which only works on the user's own bus: systemd is there.
fn is_snap(program: &str, snaps: &Path) -> bool {
    Path::new(program).file_name().is_some_and(|name| snaps.join(name).exists())
}

// Whether the processes that what we start leaves behind become ours, and not those of init.
pub fn adopt(on: bool) {
    unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, libc::c_ulong::from(on)); }
}

// Our own processes, without those that have ended.
fn children() -> impl Iterator<Item = u32> {
    let us = std::process::id().to_string();
    fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(move |entry| {
        let pid = entry.file_name().to_str()?.parse().ok()?;
        let stat = fs::read_to_string(entry.path().join("stat")).ok()?;
        // after its name, which can have anything in it
        let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
        (fields.next()? != "Z" && fields.next()? == us).then_some(pid)
    })
}

// Dropping it takes the X server down and removes the directory.
pub struct Session {
    pub display: u32,
    dir: PathBuf,
    // on that directory: for us alone, and systemd-tmpfiles, which deletes what is ten days old, heeds it too
    _lock: File,
    xvfb: Child,
    bus: Option<Child>,
}

impl Session {
    // On this display, or else on one that is free.
    pub fn start(display: Option<u32>, xvfb: &str) -> Result<(Session, RustConnection)> {
        if let Some(display) = display {
            return Session::take(display, xvfb)?.ok_or_else(|| format!("display :{display} is already in use").into());
        }
        for display in DISPLAYS {
            let free = ["/tmp/.X11-unix/X", "/tmp/.X"].iter().zip(["", "-lock"])
                .all(|(before, after)| fs::symlink_metadata(format!("{before}{display}{after}")).is_err());
            if let Some(started) = if free { Session::take(display, xvfb)? } else { None } {
                return Ok(started);
            }
        }
        Err("there is no free display".into())
    }

    // Nothing if somebody has that display, or gets it first.
    fn take(display: u32, xvfb: &str) -> Result<Option<(Session, RustConnection)>> {
        let x_socket = format!("/tmp/.X11-unix/X{display}");
        // checked first, since connecting below must never reach somebody else's display
        if UnixStream::connect(&x_socket).is_ok() {
            return Ok(None);
        }
        private_dir(&base())?;
        let dir = base().join(display.to_string());
        private_dir(&dir)?;
        // one of our own sessions may be starting here right now, or ending, which removes the directory
        let Ok(lock) = File::open(&dir) else {
            return Ok(None);
        };
        let locked = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
        if !locked || fs::symlink_metadata(&dir).ok().map(|now| now.ino()) != Some(lock.metadata()?.ino()) {
            return Ok(None);
        }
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
        die_with_us(&mut command);
        let child = command.spawn().map_err(|e| format!("cannot run {xvfb}: {e}"))?;
        let mut session = Session { display, dir, _lock: lock, xvfb: child, bus: None };
        let deadline = Instant::now() + XVFB_TIMEOUT;
        let stream = loop {
            if let Ok(stream) = UnixStream::connect(&x_socket) {
                break stream;
            }
            if let Some(status) = session.xvfb.try_wait()? {
                if UnixStream::connect(&x_socket).is_ok() {
                    return Ok(None);
                }
                return Err(format!("{xvfb} failed to start: {status}").into());
            }
            if Instant::now() > deadline {
                return Err(format!("{xvfb} is not answering").into());
            }
            thread::sleep(Duration::from_millis(3));
        };
        let (stream, _) = DefaultStream::from_unix_stream(stream)?;
        let x = RustConnection::connect_to_stream_with_auth_info(stream, 0, COOKIE.to_vec(), cookie.to_vec())?;
        Ok(Some((session, x)))
    }

    pub fn listen(&self) -> Result<UnixListener> {
        let socket = self.dir.join("socket");
        let _ = fs::remove_file(&socket);
        Ok(UnixListener::bind(socket)?)
    }

    // Whether anything of the application still runs, also what it left in the background.
    pub fn in_use(&self) -> bool {
        let bus = self.bus.as_ref().map(Child::id);
        children().any(|pid| pid != self.xvfb.id() && Some(pid) != bus)
    }

    fn runtime(&self) -> PathBuf {
        self.dir.join("runtime")
    }

    // Run the application, for a screen of this resolution: see `resources` for the rest of it.
    pub fn spawn(&mut self, command: &[String], dpi: u32) -> Result<Child> {
        let mut environment = vec![
            ("DISPLAY", format!(":{}", self.display)),
            ("XAUTHORITY", self.dir.join("Xauthority").display().to_string()),
            // or else it follows from the height of the display, which makes for a huge pointer
            ("XCURSOR_SIZE", "24".into()),
            // Java waits for a window manager to put its windows into others, and gets the place of
            // everything in them wrong when none does
            ("_JAVA_AWT_WM_NONREPARENTING", "1".into()),
            // Qt 5 would round 150% up to 200%
            ("QT_SCALE_FACTOR_ROUNDING_POLICY", "PassThrough".into()),
        ];
        // Java does not look at the resources, and knows whole numbers only
        let scale = (dpi + 48) / 96;
        if scale > 1 {
            let own = std::env::var("JAVA_TOOL_OPTIONS").unwrap_or_default();
            environment.push(("JAVA_TOOL_OPTIONS", format!("-Dsun.java2d.uiScale={scale} {own}")));
        }
        // On the user's own bus, GNOME's applications would open their windows in the session that one is of.
        // A bus needs a runtime directory to itself too: in the user's, the desktop portal cannot mount what
        // another one has mounted there, and GTK waits 25 seconds for it before it opens a window.
        let runtime = self.runtime();
        private_dir(&runtime)?;
        let shared = environment.len();
        environment.push(("XDG_RUNTIME_DIR", runtime.display().to_string()));
        let own = !is_snap(&command[0], Path::new("/snap/bin"));
        match own.then(|| start_bus(&environment)) {
            None => {}
            Some(Ok((bus, address))) => {
                self.bus = Some(bus);
                environment.push(("DBUS_SESSION_BUS_ADDRESS", address));
            }
            Some(Err(e)) => {
                warn!("no session bus for the application: dbus-daemon: {e}");
                environment.truncate(shared);
            }
        }
        let mut child = Command::new(&command[0]);
        child.args(&command[1..]).envs(environment);
        hear_signals(&mut child);
        adopt(true);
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
        for child in self.bus.iter_mut().chain([&mut self.xvfb]) {
            unsafe { libc::kill(child.id() as i32, libc::SIGTERM); }
            let _ = child.wait();
        }
        // the desktop portal's, which it does not always get to unmount, and which cannot be deleted
        if self.bus.is_some() {
            let unmount = |program| Command::new(program).arg("-uzq").arg(self.runtime().join("doc"))
                .stderr(Stdio::null()).status();
            let _ = unmount("fusermount3").or_else(|_| unmount("fusermount"));
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn socket(display: u32) -> PathBuf {
    base().join(display.to_string()).join("socket")
}

// The sessions of this user on this host, by display, and a connection to each.
pub fn live() -> Vec<(u32, UnixStream)> {
    let mut live: Vec<(u32, UnixStream)> = fs::read_dir(base()).into_iter().flatten().flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .filter_map(|display| Some((display, UnixStream::connect(socket(display)).ok()?)))
        .collect();
    live.sort_by_key(|(display, _)| *display);
    live
}

pub fn connect(display: Option<u32>) -> Result<UnixStream> {
    if let Some(display) = display {
        return UnixStream::connect(socket(display))
            .map_err(|e| format!("no session on display :{display}: {e}").into());
    }
    let mut live = live();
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
    fn what_was_left_in_the_background_is_ours_until_it_ends() {
        adopt(true);
        // the shell ends at once, and what it started goes on
        let shell = Command::new("sh").args(["-c", "sleep 30 > /dev/null 2>&1 & echo $!"]).output().unwrap();
        adopt(false);
        let left: u32 = String::from_utf8(shell.stdout).unwrap().trim().parse().unwrap();
        assert!(children().any(|pid| pid == left));
        unsafe { libc::kill(left as i32, libc::SIGKILL); }
        let deadline = Instant::now() + Duration::from_secs(5);
        while children().any(|pid| pid == left) {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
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
    fn a_snap_is_known_by_its_name() {
        let snaps = std::env::temp_dir().join(format!("xpra-server-test-snap-{}", std::process::id()));
        fs::create_dir(&snaps).unwrap();
        fs::write(snaps.join("firefox"), "").unwrap();
        let found = ["firefox", "/usr/bin/firefox", "xterm", "/", ""].map(|program| is_snap(program, &snaps));
        fs::remove_dir_all(&snaps).unwrap();
        assert_eq!(found, [true, true, false, false, false]);
    }

    #[test]
    fn relay_copies_until_the_end() {
        let data = vec![7u8; 1_000_000];
        let mut out = Vec::new();
        relay(&data[..], &mut out);
        assert_eq!(out, data);
    }
}
