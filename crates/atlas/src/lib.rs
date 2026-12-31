use std::collections::HashMap;
use std::time::{Duration, Instant};

use wlcast_proto::AtlasSlot;

const SLOT_ALIGN: u16 = 64;
const SLOT_PADDING: u16 = 16;

#[derive(Debug, Clone)]
struct Entry {
    x: u16,
    y: u16,
    alloc_w: u16,
    alloc_h: u16,
    content_w: u16,
    content_h: u16,
    hidden_since: Option<Instant>,
}

#[derive(Debug, Clone)]
struct Shelf {
    y: u16,
    height: u16,
    cursor_x: u16,
}

#[derive(Debug, Clone)]
pub struct AtlasSnapshot {
    pub epoch: u32,
    pub atlas_w: u16,
    pub atlas_h: u16,
    pub slots: Vec<AtlasSlot>,
}

/// Slack-Shelf texture atlas allocator:
/// - Rounds allocated slot sizes up to 64px multiples so minor resizes never move the window.
/// - Retains hidden/removed window slots for `reclaim_ttl` before reclaiming.
/// - Only compacts/repacks when space runs out, incrementing `layout_epoch` on any layout change.
pub struct SlackShelfAtlas {
    max_w: u16,
    max_h: u16,
    reclaim_ttl: Duration,
    epoch: u32,
    shelves: Vec<Shelf>,
    entries: HashMap<u32, Entry>,
}

impl SlackShelfAtlas {
    pub fn new(max_w: u16, max_h: u16, reclaim_ttl: Duration) -> Self {
        assert!(max_w >= SLOT_ALIGN && max_h >= SLOT_ALIGN);
        Self {
            max_w,
            max_h,
            reclaim_ttl,
            epoch: 0,
            shelves: Vec::new(),
            entries: HashMap::new(),
        }
    }

    pub fn epoch(&self) -> u32 {
        self.epoch
    }

    pub fn dimensions(&self) -> (u16, u16) {
        (self.max_w, self.max_h)
    }

    /// Insert or update a visible window. Returns `true` if `layout_epoch` changed.
    pub fn upsert_window(&mut self, win_id: u32, w: u16, h: u16, now: Instant) -> Result<bool, AtlasError> {
        let w = w.max(1);
        let h = h.max(1);
        self.gc_expired(now);

        if let Some(entry) = self.entries.get_mut(&win_id) {
            let was_hidden = entry.hidden_since.take().is_some();
            if w <= entry.alloc_w && h <= entry.alloc_h {
                let changed = was_hidden || entry.content_w != w || entry.content_h != h;
                entry.content_w = w;
                entry.content_h = h;
                if changed {
                    self.epoch = self.epoch.wrapping_add(1).max(1);
                }
                return Ok(changed);
            }
        }

        let alloc_w = align_slot(w, self.max_w);
        let alloc_h = align_slot(h, self.max_h);

        if !self.entries.contains_key(&win_id) {
            if let Some((x, y)) = self.try_place(alloc_w, alloc_h) {
                self.entries.insert(
                    win_id,
                    Entry {
                        x,
                        y,
                        alloc_w,
                        alloc_h,
                        content_w: w,
                        content_h: h,
                        hidden_since: None,
                    },
                );
                self.epoch = self.epoch.wrapping_add(1).max(1);
                return Ok(true);
            }
        }

        // Transactional repack: old entries remain intact if repack fails with OutOfSpace.
        self.repack_with_extra(Some((win_id, w, h, alloc_w, alloc_h)))?;
        self.epoch = self.epoch.wrapping_add(1).max(1);
        Ok(true)
    }

    /// Mark a window hidden/closed. Its slot stays reserved until `reclaim_ttl` expires
    /// (unless a repack needs the space sooner). Returns `true` if layout changed.
    pub fn hide_window(&mut self, win_id: u32, now: Instant) -> bool {
        if let Some(entry) = self.entries.get_mut(&win_id) {
            if entry.hidden_since.is_none() {
                entry.hidden_since = Some(now);
                self.epoch = self.epoch.wrapping_add(1).max(1);
                return true;
            }
        }
        false
    }

    /// Remove expired hidden entries.
    pub fn gc_expired(&mut self, now: Instant) {
        let ttl = self.reclaim_ttl;
        self.entries.retain(|_, e| match e.hidden_since {
            Some(t) => now.saturating_duration_since(t) < ttl,
            None => true,
        });
    }

    pub fn snapshot(&self) -> AtlasSnapshot {
        let mut slots: Vec<AtlasSlot> = self
            .entries
            .iter()
            .filter(|(_, e)| e.hidden_since.is_none())
            .map(|(&win_id, e)| AtlasSlot {
                win_id,
                x: e.x,
                y: e.y,
                w: e.content_w,
                h: e.content_h,
            })
            .collect();
        slots.sort_by_key(|s| s.win_id);
        AtlasSnapshot {
            epoch: self.epoch,
            atlas_w: self.max_w,
            atlas_h: self.max_h,
            slots,
        }
    }

    fn try_place(&mut self, alloc_w: u16, alloc_h: u16) -> Option<(u16, u16)> {
        // Fit on an existing shelf whose height is compatible (avoid wasting huge vertical slack).
        for shelf in &mut self.shelves {
            if alloc_h <= shelf.height
                && shelf.height <= alloc_h.saturating_add(SLOT_ALIGN * 2)
                && shelf.cursor_x.saturating_add(alloc_w) <= self.max_w
            {
                let x = shelf.cursor_x;
                shelf.cursor_x = shelf.cursor_x.saturating_add(alloc_w);
                return Some((x, shelf.y));
            }
        }
        let next_y = self
            .shelves
            .last()
            .map(|s| s.y.saturating_add(s.height))
            .unwrap_or(0);
        if next_y.saturating_add(alloc_h) <= self.max_h && alloc_w <= self.max_w {
            self.shelves.push(Shelf {
                y: next_y,
                height: alloc_h,
                cursor_x: alloc_w,
            });
            return Some((0, next_y));
        }
        None
    }

    fn repack_with_extra(
        &mut self,
        extra: Option<(u32, u16, u16, u16, u16)>,
    ) -> Result<(), AtlasError> {
        let extra_id = extra.map(|e| e.0);
        let mut active: Vec<(u32, u16, u16, u16, u16)> = self
            .entries
            .iter()
            .filter(|(id, e)| e.hidden_since.is_none() && Some(**id) != extra_id)
            .map(|(&id, e)| (id, e.content_w, e.content_h, e.alloc_w, e.alloc_h))
            .collect();
        if let Some(ex) = extra {
            active.push(ex);
        }
        // Place tallest windows first for better shelf density.
        active.sort_by(|a, b| b.4.cmp(&a.4).then_with(|| a.0.cmp(&b.0)));

        let mut new_shelves = Vec::new();
        let mut new_entries = HashMap::with_capacity(active.len());

        for (id, cw, ch, aw, ah) in active {
            let mut placed = None;
            for shelf in &mut new_shelves {
                let s: &mut Shelf = shelf;
                if ah <= s.height && s.cursor_x.saturating_add(aw) <= self.max_w {
                    let x = s.cursor_x;
                    s.cursor_x = s.cursor_x.saturating_add(aw);
                    placed = Some((x, s.y));
                    break;
                }
            }
            if placed.is_none() {
                let next_y = new_shelves
                    .last()
                    .map(|s: &Shelf| s.y.saturating_add(s.height))
                    .unwrap_or(0);
                if next_y.saturating_add(ah) <= self.max_h && aw <= self.max_w {
                    new_shelves.push(Shelf {
                        y: next_y,
                        height: ah,
                        cursor_x: aw,
                    });
                    placed = Some((0, next_y));
                }
            }
            let Some((x, y)) = placed else {
                return Err(AtlasError::OutOfSpace {
                    win_id: id,
                    w: cw,
                    h: ch,
                });
            };
            new_entries.insert(
                id,
                Entry {
                    x,
                    y,
                    alloc_w: aw,
                    alloc_h: ah,
                    content_w: cw,
                    content_h: ch,
                    hidden_since: None,
                },
            );
        }

        self.shelves = new_shelves;
        self.entries = new_entries;
        Ok(())
    }
}

fn align_slot(dim: u16, max: u16) -> u16 {
    let padded = dim.saturating_add(SLOT_PADDING);
    let aligned = ((padded.saturating_add(SLOT_ALIGN - 1)) / SLOT_ALIGN) * SLOT_ALIGN;
    aligned.min(max)
}

#[derive(Debug, PartialEq, Eq)]
pub enum AtlasError {
    OutOfSpace { win_id: u32, w: u16, h: u16 },
}

impl std::fmt::Display for AtlasError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AtlasError::OutOfSpace { win_id, w, h } => {
                write!(f, "atlas out of space for window {win_id} ({w}x{h})")
            }
        }
    }
}

impl std::error::Error for AtlasError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minor_resize_keeps_origin_stable() {
        let now = Instant::now();
        let mut atlas = SlackShelfAtlas::new(1280, 720, Duration::from_secs(5));
        assert!(atlas.upsert_window(1, 300, 200, now).unwrap());
        let s1 = atlas.snapshot();
        assert_eq!(s1.epoch, 1);
        let origin = (s1.slots[0].x, s1.slots[0].y);

        // Grow slightly within 64px slack (300+16 -> 320, 200+16 -> 256)
        assert!(atlas.upsert_window(1, 315, 220, now).unwrap());
        let s2 = atlas.snapshot();
        assert_eq!(s2.epoch, 2);
        assert_eq!((s2.slots[0].x, s2.slots[0].y), origin);
        assert_eq!((s2.slots[0].w, s2.slots[0].h), (315, 220));

        // Same size again does not bump epoch
        assert!(!atlas.upsert_window(1, 315, 220, now).unwrap());
        assert_eq!(atlas.epoch(), 2);
    }

    #[test]
    fn hidden_window_reuses_slot_within_ttl() {
        let t0 = Instant::now();
        let mut atlas = SlackShelfAtlas::new(1280, 720, Duration::from_secs(5));
        atlas.upsert_window(1, 300, 200, t0).unwrap();
        atlas.upsert_window(2, 300, 200, t0).unwrap();
        let orig_slot_1 = atlas.snapshot().slots[0];

        assert!(atlas.hide_window(1, t0 + Duration::from_secs(1)));
        assert_eq!(atlas.snapshot().slots.len(), 1);

        // Show again before 5s TTL -> exact same origin
        assert!(atlas.upsert_window(1, 300, 200, t0 + Duration::from_secs(3)).unwrap());
        let restored = atlas.snapshot().slots[0];
        assert_eq!((restored.x, restored.y), (orig_slot_1.x, orig_slot_1.y));
    }

    #[test]
    fn repack_reclaims_space_and_bumps_epoch() {
        let t0 = Instant::now();
        let mut atlas = SlackShelfAtlas::new(512, 512, Duration::from_secs(5));
        atlas.upsert_window(1, 200, 200, t0).unwrap();
        atlas.upsert_window(2, 200, 200, t0).unwrap();
        atlas.upsert_window(3, 200, 200, t0).unwrap();
        atlas.upsert_window(4, 200, 200, t0).unwrap();
        // Atlas is now full (4 x 256x256 slots). Hide window 2 and insert window 5 -> triggers repack.
        atlas.hide_window(2, t0);
        let before_epoch = atlas.epoch();
        atlas.upsert_window(5, 200, 200, t0).unwrap();
        assert!(atlas.epoch() > before_epoch);
        let snap = atlas.snapshot();
        assert_eq!(snap.slots.len(), 4);
        assert!(snap.slots.iter().any(|s| s.win_id == 5));
    }

    #[test]
    fn failed_grow_preserves_existing_window() {
        let t0 = Instant::now();
        let mut atlas = SlackShelfAtlas::new(512, 512, Duration::from_secs(5));
        atlas.upsert_window(1, 200, 200, t0).unwrap();
        atlas.upsert_window(2, 200, 200, t0).unwrap();
        atlas.upsert_window(3, 200, 200, t0).unwrap();
        atlas.upsert_window(4, 200, 200, t0).unwrap();
        // Growing window 1 beyond remaining space must fail without dropping window 1.
        assert!(atlas.upsert_window(1, 400, 400, t0).is_err());
        let snap = atlas.snapshot();
        assert_eq!(snap.slots.len(), 4);
        let s1 = snap.slots.iter().find(|s| s.win_id == 1).unwrap();
        assert_eq!((s1.w, s1.h), (200, 200));
    }
}
