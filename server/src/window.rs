// server/src/window.rs
// One top-level window: its pixels, what has changed in them, and what the client is told of it.
use std::collections::VecDeque;
use std::time::Instant;

use serde_json::{Map, Value, json};
use x11rb::connection::Connection;
use x11rb::properties::{WmClass, WmSizeHints};
use x11rb::protocol::damage::{ConnectionExt as _, ReportLevel};
use x11rb::protocol::composite::ConnectionExt as _;
use x11rb::protocol::shm::ConnectionExt as _;
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt as _, ImageFormat, Rectangle};
use x11rb::rust_connection::{ReplyOrIdError, RustConnection};

use crate::Result;

type XResult<T> = std::result::Result<T, ReplyOrIdError>;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl Rect {
    fn size(&self) -> u32 {
        self.w as u32 * self.h as u32
    }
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

pub struct Window {
    pub id: u32,
    pub x: i16,
    pub y: i16,
    pub w: u16,
    pub h: u16,
    damage: u32,
    region: u32,
    // The window's own storage, which is complete even where the window is off the screen.
    pixmap: u32,
    // free ones only: the others are with the encoder
    slots: Vec<Slot>,
    // some of it has changed / all of it has to be sent / the client has a jpeg of it
    pub dirty: bool,
    pub full: bool,
    pub lossy: bool,
    pub last: Instant,
    // the last sequence number of each frame the client has not acknowledged yet
    pub frames: VecDeque<u64>,
    // the size the client last reported
    pub seen: (u16, u16),
    // counts the application's own resizes, see `is_stale` in server.rs
    pub resizes: u64,
}

impl Window {
    pub fn new(x: &RustConnection, id: u32) -> XResult<Window> {
        let geometry = x.get_geometry(id)?.reply()?;
        let (damage, region, pixmap) = (x.generate_id()?, x.generate_id()?, x.generate_id()?);
        x.composite_name_window_pixmap(id, pixmap)?.check()?;
        x.damage_create(damage, id, ReportLevel::NON_EMPTY)?;
        x.xfixes_create_region(region, &[])?;
        let (w, h) = (geometry.width, geometry.height);
        Ok(Window {
            id, x: geometry.x, y: geometry.y, w, h, damage, region, pixmap, slots: Vec::new(),
            dirty: false, full: true, lossy: false, last: Instant::now(), frames: VecDeque::new(),
            // the count starts at 1, since 0 means that we do not keep one
            seen: (w, h), resizes: 1,
        })
    }

    // The storage is replaced when the size changes, so get hold of the new one.
    pub fn resized(&mut self, x: &RustConnection) -> XResult<()> {
        x.free_pixmap(self.pixmap)?;
        self.pixmap = x.generate_id()?;
        x.composite_name_window_pixmap(self.id, self.pixmap)?;
        let geometry = x.get_geometry(self.pixmap)?.reply()?;
        (self.w, self.h) = (geometry.width, geometry.height);
        self.full = true;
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

    // Copy what has changed, or everything, out of the window.
    pub fn capture(&mut self, x: &RustConnection, all: bool) -> Result<Option<(Vec<Rect>, Slot)>> {
        x.damage_subtract(self.damage, x11rb::NONE, self.region)?;
        let changed = x.xfixes_fetch_region(self.region)?.reply()?.rectangles;
        let areas = match all || self.full {
            true => vec![Rect { x: 0, y: 0, w: self.w, h: self.h }],
            false => areas(&changed, self.w, self.h),
        };
        (self.dirty, self.full) = (false, false);
        if areas.is_empty() {
            return Ok(None);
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
        Ok(Some((areas, slot)))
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
    let Some(first) = rects.first() else {
        return rects;
    };
    let (mut left, mut top, mut right, mut bottom) = (first.x, first.y, 0, 0);
    for r in &rects {
        (left, top) = (left.min(r.x), top.min(r.y));
        (right, bottom) = (right.max(r.x + r.w), bottom.max(r.y + r.h));
    }
    let bounds = Rect { x: left, y: top, w: right - left, h: bottom - top };
    let total: u32 = rects.iter().map(Rect::size).sum();
    if rects.len() <= 8 && total * 2 <= bounds.size() {
        return rects;
    }
    // most of the window: all of it compresses better than an odd-shaped part
    if bounds.size() / 3 > w as u32 * h as u32 / 4 {
        return vec![Rect { x: 0, y: 0, w, h }];
    }
    vec![bounds]
}

// What the client needs to know of a window to show it.
pub fn metadata(x: &RustConnection, id: u32, net_wm_name: Atom, utf8: Atom) -> XResult<Value> {
    let mut metadata = Map::new();
    metadata.insert("title".into(), title(x, id, net_wm_name, utf8)?.into());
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

pub fn title(x: &RustConnection, id: u32, net_wm_name: Atom, utf8: Atom) -> XResult<String> {
    let modern = x.get_property(false, id, net_wm_name, utf8, 0, 1024)?.reply()?;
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
    fn what_is_outside_the_window_is_left_out() {
        assert_eq!(changed(&[(-10, -10, 20, 20)]), [rect(0, 0, 10, 10)]);
        assert_eq!(changed(&[(990, 0, 50, 10)]), [rect(990, 0, 10, 10)]);
        assert!(changed(&[(2000, 0, 50, 10)]).is_empty());
        assert!(changed(&[]).is_empty());
    }
}
