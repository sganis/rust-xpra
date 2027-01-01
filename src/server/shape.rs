// src/server/shape.rs
// Menus that are not rectangles, most often for their round corners. The client only knows
// rectangles, so around the shape it gets what is behind the menu.
use x11rb::connection::Connection;
use x11rb::protocol::shape::SK;
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::*;

use crate::server::Result;
use crate::server::server::Server;

impl Server {
    // Nothing else draws there, so once is enough, until the menu has another size or shape.
    pub fn surround(&self, id: u32) -> Result<()> {
        let Some(menu) = self.windows.get(&id) else {
            return Ok(());
        };
        let (around, shape, gc) = (self.x.generate_id()?, self.x.generate_id()?, self.x.generate_id()?);
        self.x.xfixes_create_region(around, &[Rectangle { x: 0, y: 0, width: menu.w, height: menu.h }])?;
        self.x.xfixes_create_region_from_window(shape, id, SK::BOUNDING)?;
        self.x.xfixes_subtract_region(around, shape, around)?;
        if !self.x.xfixes_fetch_region(around)?.reply()?.rectangles.is_empty() {
            self.x.create_gc(gc, menu.pixmap, &CreateGCAux::new().graphics_exposures(0))?;
            self.x.xfixes_set_gc_clip_region(gc, around, 0, 0)?;
            let stacked = self.x.query_tree(self.root)?.reply()?.children;
            for below in stacked.iter().take_while(|below| **below != id).filter_map(|below| self.windows.get(below)) {
                self.x.copy_area(below.pixmap, menu.pixmap, gc, menu.x - below.x, menu.y - below.y, 0, 0, menu.w, menu.h)?;
            }
            self.x.free_gc(gc)?;
        }
        self.x.xfixes_destroy_region(shape)?;
        self.x.xfixes_destroy_region(around)?;
        Ok(())
    }
}
