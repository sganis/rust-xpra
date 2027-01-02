// src/server/server.rs
// The session: a window manager for the application on one side, an xpra server on the other.
//
// Everything that happens arrives as a `Msg` on one channel and is handled on this one thread.
// The threads behind the channel only wait: for the X server, for the client, for the encoder.
use std::collections::HashMap;
use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use log::{Level, debug, error, info, log};
use serde_json::{Value, json};
use x11rb::connection::Connection;
use x11rb::protocol::composite::{ConnectionExt as _, Redirect};
use x11rb::protocol::damage::ConnectionExt as _;
use x11rb::protocol::Event;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shape::{ConnectionExt as _, SK};
use x11rb::protocol::shm::ConnectionExt as _;
use x11rb::protocol::xfixes::{ConnectionExt as _, CursorNotifyMask};
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::{ReplyError, ReplyOrIdError, RustConnection};
use x11rb::wrapper::ConnectionExt as _;
use xpra::net::packet::Packet;

use crate::server::{Result, Start, session};
use crate::server::clipboard::Clipboard;
use crate::server::cursor::{self, cursor_packet};
use crate::server::encode::{self, Job, Work};
use crate::server::key::Keyboard;
use crate::server::peer::Peer;
use crate::server::session::{Session, resources, wait_for_signal};
use crate::server::window::{Capture, Slot, Window, metadata, title};
use crate::server::wm;

// no window is sent more often than this
const FRAME: Duration = Duration::from_millis(16);
// how long an application that went to the background, and still runs, has to open its first window, unless
// told; and how often to look whether it does
const FIRST: Duration = Duration::from_secs(60);
const LOOK: Duration = Duration::from_millis(500);
// and to open another one, or to end by itself, after its last one: VS Code is still saving then, and
// crashes if its X server goes away
const GRACE: Duration = Duration::from_secs(5);
// how long after the end of a process its windows may still be there
const LINGER: Duration = Duration::from_millis(500);
// frames on their way to the client: more than this would only add delay
const FRAMES: usize = 2;

// what a client takes for a normal end: it reports anything with an "error" in it
pub const SHUTDOWN: &str = "server shutdown";

pub enum Msg {
    X(Event),
    XLost,
    Connected(UnixStream),
    Packet(u64, Packet),
    Gone(u64),
    // and for a window that moves, whether that is text, which is not sent as video
    Encoded { wid: u32, slot: Slot, lossy: bool, text: Option<bool> },
    // the application, with its status
    Exited(i32),
    // the session is to end: with what status, and what to tell the client
    End(i32, String),
}

x11rb::atom_manager! {
    pub Atoms: AtomsCookie {
        CLIPBOARD,
        INCR,
        _MOTIF_WM_HINTS,
        _NET_ACTIVE_WINDOW,
        _NET_FRAME_EXTENTS,
        _NET_REQUEST_FRAME_EXTENTS,
        _NET_SUPPORTED,
        _NET_SUPPORTING_WM_CHECK,
        _NET_WM_ICON,
        _NET_WM_MOVERESIZE,
        _NET_WM_NAME,
        _NET_WM_STATE,
        _NET_WM_STATE_FULLSCREEN,
        _NET_WM_STATE_MAXIMIZED_HORZ,
        _NET_WM_STATE_MAXIMIZED_VERT,
        _NET_WM_STATE_MODAL,
        TARGETS,
        TEXT_UTF8: b"text/plain;charset=utf-8",
        UTF8_STRING,
        WM_CHANGE_STATE,
        WM_DELETE_WINDOW,
        WM_PROTOCOLS,
        WM_TAKE_FOCUS,
    }
}

pub struct Server {
    pub x: Arc<RustConnection>,
    pub root: u32,
    pub atoms: Atoms,
    pub windows: HashMap<u32, Window>,
    pub keyboard: Keyboard,
    pub clipboard: Clipboard,
    jobs: Sender<Work>,
    pub inbox: Sender<Msg>,
    // the connection that has said hello, and those that have not yet
    pub client: Option<Peer>,
    pub waiting: Vec<Peer>,
    pub connections: u64,
    sequence: u64,
    // the top left corner of the client's desktop, which is our (0, 0)
    pub origin: (i32, i32),
    // whether the client can decode h264
    pub video: bool,
    // what to run once there is a client, and the resolution of the screen it was started for
    pub command: Vec<String>,
    pub dpi: u32,
    // what the client shows the session as
    pub name: String,
    // the status the command ended with, and from when on a window that goes is not one of its own,
    // but of what it left in the background
    exited: Option<(i32, Instant)>,
    // whether there has been a window, and since when there is none
    shown: bool,
    empty: Instant,
    // how long to wait for the first one
    first: Duration,
    session: Session,
}

// Run the command on a new display until it exits and its windows are gone, and return its exit status. It
// starts with the first client, since most applications only ask once what screen they are drawing for.
pub fn run(start: Start, xvfb: &str) -> Result<i32> {
    let (inbox, messages) = channel();
    let tx = inbox.clone();
    wait_for_signal(move |signal| {
        let _ = tx.send(Msg::End(128 + signal, SHUTDOWN.into()));
    });
    let mut displayfd = start.displayfd.map(session::take_fd);
    // in one write, since who reads it may be gone after the first
    let mut tell = |line: String| displayfd.take().map_or(Ok(()), |mut file| file.write_all(line.as_bytes()));
    let (session, x) = Session::start(start.display, xvfb).inspect_err(|e| {
        let _ = tell(format!("error: {e}\n"));
    })?;
    let display = session.display;
    let x = Arc::new(x);
    let listener = session.listen()?;
    let first = start.timeout.map_or(FIRST, Duration::from_secs);
    let mut server = Server::new(x.clone(), inbox.clone(), session, start.name, start.command, first)?;
    let tx = inbox.clone();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = tx.send(Msg::Connected(stream));
        }
    });
    thread::spawn(move || {
        while let Ok(event) = x.wait_for_event() {
            let _ = inbox.send(Msg::X(event));
        }
        let _ = inbox.send(Msg::XLost);
    });
    info!("display :{display} is ready");
    tell(format!("{display}\n"))?;
    let (code, reason) = server.run(&messages)?;
    info!("the session ends with status {code}: {reason}");
    if let Some(client) = server.client.take() {
        let _ = client.close(&reason).join();
    }
    Ok(code)
}

// One thing that went wrong does not end the session. What the X server reports is about a single
// request, typically on a window that has just gone; losing the X server itself is `Msg::XLost`.
pub fn survive(result: Result<()>) {
    let Err(e) = result else {
        return;
    };
    let reported = matches!(e.downcast_ref(), Some(ReplyError::X11Error(_)))
        || matches!(e.downcast_ref(), Some(ReplyOrIdError::X11Error(_)));
    log!(if reported { Level::Debug } else { Level::Warn }, "{e}");
}

impl Server {
    fn new(x: Arc<RustConnection>, inbox: Sender<Msg>, session: Session, name: String,
            command: Vec<String>, first: Duration) -> Result<Server> {
        let root = x.setup().roots[0].root;
        x.change_window_attributes(root, &ChangeWindowAttributesAux::new()
            .event_mask(EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY))?.check()?;
        // an extension only works once its version has been asked for
        x.composite_query_version(0, 4)?.reply()?;
        x.damage_query_version(1, 1)?.reply()?;
        x.xfixes_query_version(5, 0)?.reply()?;
        x.shm_query_version()?.reply()?;
        x.randr_query_version(1, 3)?.reply()?;
        x.composite_redirect_subwindows(root, Redirect::MANUAL)?.check()?;
        x.xfixes_select_cursor_input(root, CursorNotifyMask::DISPLAY_CURSOR)?;
        cursor::set_default(&x, root)?;
        let atoms = Atoms::new(&*x)?.reply()?;
        wm::declare(&x, root, &atoms)?;
        let keyboard = Keyboard::new(x.clone())?;
        let clipboard = Clipboard::new(&x, root, &atoms)?;
        let (jobs, queue) = channel();
        let done = inbox.clone();
        thread::spawn(move || encode::run(queue, done));
        Ok(Server {
            x, root, atoms, windows: HashMap::new(), keyboard, clipboard, jobs, inbox,
            client: None, waiting: Vec::new(), connections: 0, sequence: 0, origin: (0, 0),
            video: false, command, dpi: 96, name, exited: None, shown: false, empty: Instant::now(), first, session,
        })
    }

    // Start the application, unless it has been already.
    pub fn launch(&mut self) -> Result<()> {
        let command = std::mem::take(&mut self.command);
        if command.is_empty() {
            return Ok(());
        }
        // left alone at 96, since they would replace those in the user's ~/.Xdefaults
        if self.dpi > 96 {
            self.x.change_property8(PropMode::REPLACE, self.root, AtomEnum::RESOURCE_MANAGER, AtomEnum::STRING,
                resources(self.dpi).as_bytes())?.check()?;
        }
        let inbox = self.inbox.clone();
        match self.session.spawn(&command, self.dpi) {
            Ok(mut child) => {
                thread::spawn(move || {
                    let code = child.wait().map_or(1, |status| {
                        status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
                    });
                    let _ = inbox.send(Msg::Exited(code));
                });
            }
            Err(e) => {
                error!("{e}");
                inbox.send(Msg::End(127, format!("error: {e}")))?;
            }
        }
        Ok(())
    }

    // Whether the application is over, as the status to end with and what to tell the client, or else how
    // long until that has to be looked at again. One that goes to the background, as editors do, exits
    // before its windows show or go away: it is over once it has had none for a while.
    fn over(&self) -> std::result::Result<(i32, String), Option<Duration>> {
        let Some((code, since)) = self.exited else {
            return Err(None);
        };
        if self.windows.values().any(|window| !window.popup) {
            return Err(None);
        }
        let left = if self.shown { GRACE } else { self.first }.saturating_sub(self.empty.elapsed());
        let gone = code == 0 && !self.shown && !self.session.in_use();
        match code {
            0 if gone => Ok((1, "error: the application ended without opening a window".into())),
            0 if self.empty >= since && !left.is_zero() => Err(Some(if self.shown { left } else { left.min(LOOK) })),
            0 if self.shown => Ok((0, SHUTDOWN.into())),
            0 => Ok((1, format!("error: the application opened no window in {} seconds", self.first.as_secs()))),
            _ => Ok((code, format!("error: the application ended with status {code}"))),
        }
    }

    fn run(&mut self, messages: &Receiver<Msg>) -> Result<(i32, String)> {
        loop {
            let over = match self.over() {
                Ok(end) => return Ok(end),
                Err(left) => left,
            };
            let wait = self.paint()?.into_iter().chain(over).min();
            self.x.flush()?;
            let first = match wait {
                None => messages.recv()?,
                Some(wait) => match messages.recv_timeout(wait) {
                    Ok(message) => message,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(e) => return Err(e.into()),
                },
            };
            // all there is, so that a burst of changes makes one picture
            for message in std::iter::once(first).chain(messages.try_iter()) {
                let result = match message {
                    Msg::X(event) => self.x_event(event),
                    Msg::XLost => return Err("lost the X server".into()),
                    Msg::Connected(stream) => self.connected(stream),
                    Msg::Packet(id, packet) => self.packet(id, &packet),
                    Msg::Gone(id) => self.gone(id),
                    Msg::Encoded { wid, slot, lossy, text } => self.encoded(wid, slot, lossy, text),
                    Msg::Exited(code) => {
                        let mut since = Instant::now();
                        if self.shown {
                            since += LINGER;
                        } else {
                            self.empty = since;
                        }
                        self.exited = Some((code, since));
                        Ok(())
                    }
                    Msg::End(code, reason) => return Ok((code, reason)),
                };
                survive(result);
            }
        }
    }

    pub fn send(&self, packet: Value) {
        if let Some(client) = &self.client {
            client.send(packet);
        }
    }

    // ---- pictures ----

    // Capture whatever is due, and return how long to wait for what is not.
    fn paint(&mut self) -> Result<Option<Duration>> {
        let Some(client) = &self.client else {
            return Ok(None);
        };
        let now = Instant::now();
        let mut wait: Option<Duration> = None;
        for window in self.windows.values_mut().filter(|window| window.frames.len() < FRAMES) {
            let changed = window.dirty || window.full;
            if !changed && !window.lossy {
                continue;
            }
            let due = window.last + if changed { FRAME } else { window.refresh() };
            if due > now {
                wait = Some(wait.map_or(due - now, |wait| wait.min(due - now)));
                continue;
            }
            let mut captured = None;
            survive(window.capture(&self.x, !changed, self.video).map(|result| captured = result));
            let Some(Capture { areas, slot, moving }) = captured else {
                continue;
            };
            window.last = now;
            let sequence = self.sequence + 1;
            self.sequence += areas.len() as u64;
            window.frames.push_back(self.sequence);
            if !changed {
                window.lossy = false;
            }
            self.jobs.send(Work::Encode(Job {
                wid: window.id, client: client.id, areas, slot, lossless: !changed, moving, sequence,
                out: client.out.clone(),
            }))?;
        }
        Ok(wait)
    }

    fn encoded(&mut self, wid: u32, slot: Slot, lossy: bool, text: Option<bool>) -> Result<()> {
        match self.windows.get_mut(&wid) {
            Some(window) => {
                window.lossy |= lossy;
                window.text = text.unwrap_or(window.text);
                window.give_back(&self.x, slot)
            }
            None => slot.free(&self.x),
        }
    }

    // ---- the application ----

    fn x_event(&mut self, event: Event) -> Result<()> {
        match event {
            Event::DamageNotify(e) => {
                if let Some(window) = self.windows.get_mut(&e.drawable) {
                    window.dirty = true;
                }
            }
            Event::MapRequest(e) => self.map(e.window)?,
            Event::ClientMessage(e) => self.message(&e)?,
            // a popup, which is mapped without asking us first
            Event::MapNotify(e) if e.override_redirect => self.show(e.window, true)?,
            Event::UnmapNotify(UnmapNotifyEvent { window, .. })
            | Event::DestroyNotify(DestroyNotifyEvent { window, .. }) => {
                if let Some(window) = self.windows.remove(&window) {
                    self.send(json!(["window-destroy", window.id]));
                    self.jobs.send(Work::Forget(window.id))?;
                    self.empty = Instant::now();
                    window.free(&self.x)?;
                }
            }
            Event::ConfigureRequest(e) => self.configure_request(&e)?,
            Event::ConfigureNotify(e) => {
                if let Some(window) = self.windows.get_mut(&e.window) {
                    let (moved, resized) = window.place(&self.x, e.x, e.y, e.width, e.height)?;
                    if window.popup {
                        self.tell_place(e.window, moved, resized);
                        if resized {
                            self.surround(e.window)?;
                        }
                    }
                }
            }
            Event::ShapeNotify(e) if e.shape_kind == SK::BOUNDING => {
                self.surround(e.affected_window)?;
                if let Some(window) = self.windows.get_mut(&e.affected_window) {
                    window.full = true;
                }
            }
            Event::PropertyNotify(e) => {
                self.more(&e)?;
                let named = e.atom == self.atoms._NET_WM_NAME || e.atom == u32::from(AtomEnum::WM_NAME);
                if named && self.windows.contains_key(&e.window) {
                    let title = title(&self.x, e.window, &self.atoms)?;
                    self.send(json!(["window-metadata", e.window, { "title": title }]));
                }
                if e.atom == self.atoms._NET_WM_ICON && self.windows.contains_key(&e.window) {
                    self.send_icon(e.window)?;
                }
            }
            Event::XfixesCursorNotify(_) => self.send_cursor()?,
            Event::XfixesSelectionNotify(e) => self.owner_changed(e.owner),
            Event::SelectionNotify(e) => self.answered(&e)?,
            Event::SelectionRequest(e) => self.hand_out(&e)?,
            Event::MappingNotify(e) if e.request == Mapping::KEYBOARD => self.keyboard.reload()?,
            Event::Error(e) => debug!("{e:?}"),
            _ => {}
        }
        Ok(())
    }

    fn map(&mut self, id: u32) -> Result<()> {
        self.x.configure_window(id, &ConfigureWindowAux::new().border_width(0))?;
        self.x.change_window_attributes(id, &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE))?;
        self.set_frame(id)?;
        self.x.map_window(id)?;
        self.show(id, false)
    }

    fn show(&mut self, id: u32, popup: bool) -> Result<()> {
        // an application may ask twice before it learns of the first time
        if self.windows.contains_key(&id) {
            return Ok(());
        }
        let window = Window::new(&self.x, id, popup)?;
        self.announce(&window)?;
        self.windows.insert(id, window);
        if !popup && !self.shown {
            self.shown = true;
            // it was only to know whether to wait, and we would have to clear up after each of them
            session::adopt(false);
        }
        if popup {
            self.x.shape_select_input(id, true)?;
            self.surround(id)?;
        }
        Ok(())
    }

    pub fn announce(&self, w: &Window) -> Result<()> {
        if self.client.is_some() {
            let metadata = metadata(&self.x, w, &self.atoms)?;
            self.send(json!(["window-create", w.id, w.x, w.y, w.w, w.h, metadata, {}]));
            if !w.popup {
                self.send_icon(w.id)?;
            }
        }
        Ok(())
    }

    // The application asks for another place or size for its window, and gets it.
    fn configure_request(&mut self, e: &ConfigureRequestEvent) -> Result<()> {
        self.x.configure_window(e.window, &ConfigureWindowAux::from_configure_request(e))?;
        let Some(window) = self.windows.get_mut(&e.window) else {
            return Ok(());
        };
        // asked for rather than worked out, since an earlier request may not have been reported yet
        let now = self.x.get_geometry(e.window)?.reply()?;
        let (moved, resized) = window.place(&self.x, now.x, now.y, now.width, now.height)?;
        self.tell_place(e.window, moved, resized);
        Ok(())
    }

    // Have the client follow what the application did to its window.
    fn tell_place(&mut self, wid: u32, moved: bool, resized: bool) {
        let Some(w) = self.windows.get_mut(&wid).filter(|_| moved || resized) else {
            return;
        };
        w.resizes += 1;
        let packet = match moved {
            false => json!(["window-resized", wid, w.w, w.h, w.resizes]),
            true => json!(["window-move-resize", wid, w.x, w.y, w.w, w.h, w.resizes]),
        };
        self.send(packet);
    }

    pub fn send_cursor(&self) -> Result<()> {
        if let Some(client) = &self.client {
            let cursor = self.x.xfixes_get_cursor_image_and_name()?.reply()?;
            let _ = client.out.send(cursor_packet(&cursor));
        }
        Ok(())
    }
}
