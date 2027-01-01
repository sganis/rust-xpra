// src/server/window.rs
// One top-level window: its pixels, what has changed in them, and what the client is told of it.
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use x11rb::connection::Connection;
use x11rb::properties::{WmClass, WmSizeHints};
use x11rb::protocol::damage::{ConnectionExt as _, ReportLevel};
use x11rb::protocol::composite::ConnectionExt as _;
use x11rb::protocol::shm::ConnectionExt as _;
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, ImageFormat, Rectangle};
use x11rb::rust_connection::{ReplyOrIdError, RustConnection};

use crate::server::Result;
use crate::server::server::Atoms;
use crate::server::wm::{decorations, has, sizes, states};

// up to this many pixels, lossless is always the quicker and the smaller choice
pub const SMALL: u32 = 256 * 256;
// what makes a window one that moves: this many changes larger than that, within this time
const MOVES: usize = 6;
const MOTION: Duration = Duration::from_secs(2);
// how long a window has to stay still before a lossy picture of it is replaced by the exact one
const REFRESH: Duration = Duration::from_millis(150);

pub type XResult<T> = std::result::Result<T, ReplyOrIdError>;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl Rect {
    pub fn is_even(&self) -> bool {
        self.w % 2 == 0 && self.h % 2 == 0
    }

    pub fn size(&self) -> u32 {
        self.w as u32 * self.h as u32
    }

    // the smallest area that holds both
    fn and(self, other: Rect) -> Rect {
        let (x, y) = (self.x.min(other.x), self.y.min(other.y));
        let (right, bottom) = ((self.x + self.w).max(other.x + other.w), (self.y + self.h).max(other.y + other.h));
        Rect { x, y, w: right - x, h: bottom - y }
    }
}

fn total(areas: &[Rect]) -> u32 {
    areas.iter().map(Rect::size).sum()
}

// The part of a window that moves, if any: `video` is what it was until now, and `moves` the times
// of the last large changes. It only grows, since every change of size starts the video over.
fn motion(areas: &[Rect], video: Option<Rect>, moves: &mut VecDeque<Instant>, now: Instant) -> Option<Rect> {
    if total(areas) <= SMALL {
        return video;
    }
    moves.push_back(now);
    if moves.len() > MOVES {
        moves.pop_front();
    }
    if moves.len() < MOVES || now - moves[0] > MOTION {
        return None;
    }
    areas.iter().copied().chain(video).reduce(Rect::and)
}

// h264 only does even sizes, so an odd last column or row goes by itself.
fn even(area: Rect) -> Vec<Rect> {
    let (w, h) = (area.w & !1, area.h & !1);
    let mut areas = vec![Rect { w, h, ..area }];
    if w != area.w {
        areas.push(Rect { x: area.x + w, w: 1, ..area });
    }
    if h != area.h {
        areas.push(Rect { y: area.y + h, w, h: 1, ..area });
    }
    areas
}

// A shared memory segment the X server writes a picture into.
pub struct Slot {
    seg: u32,
    data: *mut u8,
    len: usize,
}

// SAFETY: a slot is owned by one thread at a time, and the X server only writes to it while the
// session is waiting for the reply that says it is done
unsafe impl Send for Slot {}

impl Slot {
    fn new(x: &RustConnection, len: usize) -> Result<Slot> {
        let seg = x.generate_id()?;
        // SAFETY: a new segment, attached at an address the system chooses and checked
        let (id, data) = unsafe {
            let id = libc::shmget(libc::IPC_PRIVATE, len, libc::IPC_CREAT | 0o600);
            if id < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            (id, libc::shmat(id, std::ptr::null(), 0))
        };
        let attached = x.shm_attach(seg, id as u32, false)?.check();
        // it goes away by itself once both of us have detached
        unsafe { libc::shmctl(id, libc::IPC_RMID, std::ptr::null_mut()); }
        if data as isize == -1 {
            return Err("cannot attach shared memory".into());
        }
        let slot = Slot { seg, data: data.cast(), len };
        attached?;
        Ok(slot)
    }

    pub fn free(self, x: &RustConnection) -> Result<()> {
        x.shm_detach(self.seg)?;
        Ok(())
    }

    pub fn pixels(&self) -> &[u8] {
        // SAFETY: attached for as long as the slot exists
        unsafe { std::slice::from_raw_parts(self.data, self.len) }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        unsafe { libc::shmdt(self.data.cast()); }
    }
}

pub struct Capture {
    // what to send, whose pixels follow one another in the slot
    pub areas: Vec<Rect>,
    pub slot: Slot,
    // the first area is the next frame of a video
    pub moving: bool,
}

pub struct Window {
    pub id: u32,
    // a menu or a tooltip, which the application puts where it wants without asking us
    pub popup: bool,
    // the window a dialog belongs to
    pub owner: Option<u32>,
    pub x: i16,
    pub y: i16,
    pub w: u16,
    pub h: u16,
    damage: u32,
    region: u32,
    // The window's own storage, which is complete even where the window is off the screen.
    pub pixmap: u32,
    // free ones only: the others are with the encoder
    slots: Vec<Slot>,
    // some of it has changed / all of it has to be sent / the client has a lossy picture of it
    pub dirty: bool,
    pub full: bool,
    pub lossy: bool,
    pub last: Instant,
    // when the last large changes were, and the part of the window being sent as video
    moves: VecDeque<Instant>,
    video: Option<Rect>,
    // whether that part is text, going by its last picture
    pub text: bool,
    // the last sequence number of each frame the client has not acknowledged yet
    pub frames: VecDeque<u64>,
    // the size the client last reported
    pub seen: (u16, u16),
    // counts the application's own resizes, see `is_stale` in server.rs
    pub resizes: u64,
}

impl Window {
    pub fn new(x: &RustConnection, id: u32, popup: bool) -> XResult<Window> {
        let geometry = x.get_geometry(id)?.reply()?;
        let owner = x.get_property(false, id, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, 0, 1)?.reply()?;
        let owner = owner.value32().and_then(|mut ids| ids.next());
        let (damage, region, pixmap) = (x.generate_id()?, x.generate_id()?, x.generate_id()?);
        x.composite_name_window_pixmap(id, pixmap)?.check()?;
        x.damage_create(damage, id, ReportLevel::NON_EMPTY)?;
        x.xfixes_create_region(region, &[])?;
        let (w, h) = (geometry.width, geometry.height);
        Ok(Window {
            id, popup, owner, x: geometry.x, y: geometry.y, w, h, damage, region, pixmap, slots: Vec::new(),
            dirty: false, full: true, lossy: false, last: Instant::now(), frames: VecDeque::new(),
            moves: VecDeque::new(), video: None, text: false,
            // the count starts at 1, since 0 means that we do not keep one
            seen: (w, h), resizes: 1,
        })
    }

    // Where the window is now, and whether that is another place and another size than before.
    pub fn place(&mut self, x: &RustConnection, left: i16, top: i16, w: u16, h: u16) -> XResult<(bool, bool)> {
        let changed = ((self.x, self.y) != (left, top), (self.w, self.h) != (w, h));
        (self.x, self.y) = (left, top);
        if changed.1 {
            self.resized(x)?;
        }
        Ok(changed)
    }

    // The storage is replaced when the size changes, so get hold of the new one.
    fn resized(&mut self, x: &RustConnection) -> XResult<()> {
        x.free_pixmap(self.pixmap)?;
        self.pixmap = x.generate_id()?;
        x.composite_name_window_pixmap(self.id, self.pixmap)?;
        let geometry = x.get_geometry(self.pixmap)?.reply()?;
        (self.w, self.h) = (geometry.width, geometry.height);
        (self.full, self.video) = (true, None);
        Ok(())
    }

    pub fn acknowledged(&mut self, sequence: u64) {
        while self.frames.front().is_some_and(|last| *last <= sequence) {
            self.frames.pop_front();
        }
    }

    pub fn give_back(&mut self, x: &RustConnection, slot: Slot) -> Result<()> {
        if slot.len != self.w as usize * self.h as usize * 4 {
            return slot.free(x);
        }
        self.slots.push(slot);
        Ok(())
    }

    // How long to wait after the last picture before sending the exact one. Longer for what moves
    // slowly, or every step of it would be sent twice.
    pub fn refresh(&self) -> Duration {
        match (self.video, self.moves.front(), self.moves.back()) {
            (Some(_), Some(first), Some(last)) => REFRESH.max((*last - *first) * 2 / (MOVES as u32 - 1)),
            _ => REFRESH,
        }
    }

    // Copy what has changed, or everything, out of the window.
    pub fn capture(&mut self, x: &RustConnection, all: bool, video: bool) -> Result<Option<Capture>> {
        x.damage_subtract(self.damage, x11rb::NONE, self.region)?;
        let changed = x.xfixes_fetch_region(self.region)?.reply()?.rectangles;
        let mut areas = match all || self.full {
            true => vec![Rect { x: 0, y: 0, w: self.w, h: self.h }],
            false => areas(&changed, self.w, self.h),
        };
        (self.dirty, self.full) = (false, false);
        if areas.is_empty() {
            return Ok(None);
        }
        self.video = match all || !video {
            true => None,
            false => motion(&areas, self.video, &mut self.moves, Instant::now()),
        };
        // a small change to a window that moves is still sent by itself
        let moving = self.video.is_some() && total(&areas) > SMALL;
        if let (true, Some(region)) = (moving, self.video) {
            areas = if self.text { vec![region] } else { even(region) };
        }
        let len = self.w as usize * self.h as usize * 4;
        let slot = loop {
            match self.slots.pop() {
                Some(slot) if slot.len == len => break slot,
                Some(slot) => slot.free(x)?,
                None => break Slot::new(x, len)?,
            }
        };
        let mut offset = 0;
        let mut pending = Vec::with_capacity(areas.len());
        for area in &areas {
            pending.push(x.shm_get_image(
                self.pixmap, area.x as i16, area.y as i16, area.w, area.h, !0,
                ImageFormat::Z_PIXMAP.into(), slot.seg, offset,
            )?);
            offset += area.size() * 4;
        }
        for image in pending {
            image.reply()?;
        }
        Ok(Some(Capture { areas, slot, moving }))
    }

    // Everything but the window itself, which the application has already destroyed or unmapped.
    pub fn free(self, x: &RustConnection) -> Result<()> {
        x.damage_destroy(self.damage)?;
        x.xfixes_destroy_region(self.region)?;
        x.free_pixmap(self.pixmap)?;
        self.slots.into_iter().try_for_each(|slot| slot.free(x))
    }
}

// The areas to send for what has changed: every one by itself when they are few and far apart (a
// cursor at the top and a status line at the bottom), or else the one that holds them all.
fn areas(changed: &[Rectangle], w: u16, h: u16) -> Vec<Rect> {
    let clip = |start: i16, len: u16, max: u16| {
        let end = (start as i32 + len as i32).clamp(0, max as i32);
        let start = (start as i32).clamp(0, end);
        (start as u16, (end - start) as u16)
    };
    let rects: Vec<Rect> = changed.iter().map(|r| {
        let ((x, w), (y, h)) = (clip(r.x, r.width, w), clip(r.y, r.height, h));
        Rect { x, y, w, h }
    }).filter(|r| r.size() > 0).collect();
    let Some(bounds) = rects.iter().copied().reduce(Rect::and) else {
        return rects;
    };
    if rects.len() <= 8 && total(&rects) * 2 <= bounds.size() {
        return rects;
    }
    // most of the window: all of it compresses better than an odd-shaped part
    if bounds.size() / 3 > w as u32 * h as u32 / 4 {
        return vec![Rect { x: 0, y: 0, w, h }];
    }
    vec![bounds]
}

// A window and what belongs to it, however indirectly, in the order they are `stacked`.
pub fn family(stacked: &[u32], wid: u32, owner: impl Fn(u32) -> Option<u32>) -> Vec<u32> {
    // an application could have two windows own each other: there is an end to it either way
    let belongs = |id| std::iter::successors(Some(id), |id| owner(*id)).take(stacked.len()).any(|id| id == wid);
    stacked.iter().copied().filter(|id| belongs(*id)).collect()
}

// What the client needs to know of a window to show it.
pub fn metadata(x: &RustConnection, w: &Window, atoms: &Atoms) -> XResult<Value> {
    let id = w.id;
    let mut metadata = Map::new();
    metadata.insert("title".into(), title(x, id, atoms)?.into());
    if w.popup {
        metadata.insert("override-redirect".into(), true.into());
    }
    if let Some(owner) = w.owner {
        metadata.insert("transient-for".into(), owner.into());
    }
    // a dialog that has to be answered before its owner can be used again
    let states = states(x, id, atoms)?;
    if states.contains(&atoms._NET_WM_STATE_MODAL) {
        metadata.insert("modal".into(), true.into());
    }
    for (name, state) in sizes(atoms) {
        if has(&states, &state) {
            metadata.insert(name.into(), true.into());
        }
    }
    if let Some(decorations) = decorations(x, id, atoms)? {
        metadata.insert("decorations".into(), decorations.into());
    }
    if let Some(class) = WmClass::get(x, id)?.reply_unchecked()? {
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        metadata.insert("class-instance".into(), json!([text(class.instance()), text(class.class())]));
    }
    if let Some(hints) = WmSizeHints::get_normal_hints(x, id)?.reply_unchecked()? {
        let limits = [
            ("minimum-size", hints.min_size), ("maximum-size", hints.max_size),
            ("base-size", hints.base_size), ("increment", hints.size_increment),
        ];
        let limits: Map<String, Value> = limits.into_iter()
            .filter_map(|(name, size)| size.map(|(w, h)| (name.into(), json!([w, h]))))
            .collect();
        metadata.insert("size-constraints".into(), limits.into());
    }
    Ok(metadata.into())
}

pub fn title(x: &RustConnection, id: u32, atoms: &Atoms) -> XResult<String> {
    let modern = x.get_property(false, id, atoms._NET_WM_NAME, atoms.UTF8_STRING, 0, 1024)?.reply()?;
    if !modern.value.is_empty() {
        return Ok(String::from_utf8_lossy(&modern.value).into_owned());
    }
    // STRING is latin-1, whose bytes are the first unicode characters
    let legacy = x.get_property(false, id, AtomEnum::WM_NAME, AtomEnum::ANY, 0, 1024)?.reply()?;
    Ok(legacy.value.iter().map(|byte| *byte as char).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed(rects: &[(i16, i16, u16, u16)]) -> Vec<Rect> {
        let rects: Vec<Rectangle> = rects.iter()
            .map(|(x, y, width, height)| Rectangle { x: *x, y: *y, width: *width, height: *height })
            .collect();
        areas(&rects, 1000, 800)
    }

    fn rect(x: u16, y: u16, w: u16, h: u16) -> Rect {
        Rect { x, y, w, h }
    }

    #[test]
    fn distant_changes_are_sent_apart() {
        assert_eq!(changed(&[(10, 10, 10, 20), (900, 780, 60, 20)]), [rect(10, 10, 10, 20), rect(900, 780, 60, 20)]);
    }

    #[test]
    fn neighbours_are_sent_together() {
        assert_eq!(changed(&[(10, 10, 10, 20), (20, 10, 10, 20)]), [rect(10, 10, 20, 20)]);
    }

    #[test]
    fn many_pieces_are_sent_as_one() {
        let pieces: Vec<_> = (0..20).map(|i| (i * 20, i * 5, 4, 4)).collect();
        assert_eq!(changed(&pieces).len(), 1);
    }

    #[test]
    fn most_of_the_window_becomes_all_of_it() {
        assert_eq!(changed(&[(5, 5, 990, 780)]), [rect(0, 0, 1000, 800)]);
    }

    #[test]
    fn a_window_moves_after_several_large_changes_in_a_row() {
        let (start, mut moves) = (Instant::now(), VecDeque::new());
        let scene = [rect(100, 100, 600, 400)];
        let mut at = |ms, areas: &[Rect], video| motion(areas, video, &mut moves, start + Duration::from_millis(ms));
        for i in 0..5 {
            assert_eq!(at(i * 33, &scene, None), None);
        }
        assert_eq!(at(165, &scene, None), Some(scene[0]));
        // a small change neither moves it nor stops it
        assert_eq!(at(170, &[rect(0, 0, 10, 10)], Some(scene[0])), Some(scene[0]));
        // it grows to hold what moves, and does not shrink back
        assert_eq!(at(200, &[rect(50, 100, 600, 400)], Some(scene[0])), Some(rect(50, 100, 650, 400)));
        // too long ago to be the same movement
        assert_eq!(at(9000, &scene, Some(scene[0])), None);
    }

    #[test]
    fn dialogs_come_along_with_the_window_they_belong_to() {
        // 2 belongs to 1 and 3 to 2, 4 to nobody, and 5 and 6 to each other
        let owner = |id| [None, Some(1), Some(2), None, Some(6), Some(5)][id as usize - 1];
        assert_eq!(family(&[3, 4, 1, 5, 2, 6], 1, owner), [3, 1, 2]);
        assert_eq!(family(&[1, 2, 3, 4], 2, owner), [2, 3]);
        assert_eq!(family(&[1, 2, 3, 4, 5, 6], 4, owner), [4]);
    }

    #[test]
    fn a_video_has_an_even_size() {
        assert_eq!(even(rect(5, 6, 300, 200)), [rect(5, 6, 300, 200)]);
        assert_eq!(even(rect(5, 6, 301, 201)), [rect(5, 6, 300, 200), rect(305, 6, 1, 201), rect(5, 206, 300, 1)]);
    }

    #[test]
    fn what_is_outside_the_window_is_left_out() {
        assert_eq!(changed(&[(-10, -10, 20, 20)]), [rect(0, 0, 10, 10)]);
        assert_eq!(changed(&[(990, 0, 50, 10)]), [rect(990, 0, 10, 10)]);
        assert!(changed(&[(2000, 0, 50, 10)]).is_empty());
        assert!(changed(&[]).is_empty());
    }
}
