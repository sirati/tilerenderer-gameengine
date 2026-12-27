//! Pieces on their walks (`scene::Walk`), evaluated on the GPU by
//! `tile_motion_cs` on the viewer's unified `ShowClock` timeline.
//!
//! The driver pushes each walk step the moment its tile starts (`Update::Walk`),
//! independent of scene publishes. `PieceMotions` compiles active walks and
//! `scene.motions` (plus any `scene.focus_motion` marker sprites) into
//! [`tile_render::MotionGroup`] schedules uploaded via `TileRenderer::set_motions`
//! only when walks, scenes, or focus markers change. Steady interpolation frames
//! advance solely by updating `TileRenderer::set_host_time(show_now)` with zero
//! CPU `TileWorld` cell or free-sprite mutations.
//!
//! Each tile plays from when the game started it (mapped onto the host clock
//! through the earliest arrival seen so the piece is never ahead of the game).
//! Chained moves finish smoothly near the walk's steady tile cadence rather than
//! braking early and surging at `SPRINT`, escalating toward `SPRINT` only when
//! a multi-tile backlog builds. Anchor deltas wrap by shortest period modulo
//! `world_period` so pieces crossing horizontal or vertical map seams slide
//! seamlessly without jumping or stalling.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use tile_render::{LayerId, MotionCurve, MotionGroup, MotionSchedule, MotionSegment, MotionTarget};

/// How much faster than its slide a tile may be played to catch up.
pub(crate) const SPRINT: f64 = 1.3;
/// A tile is never shorter than the game's own slide: its last step comes
/// at 8/9 of the slide's length (as the driver plays slides).
const SLIDE_PART: f64 = 8.0 / 9.0;
/// A tile whose next start is not known yet is aimed at this much more
/// than the walk's tiles have been taking.
const SAFETY: f64 = 1.05;
/// A walk's tile before any walk was seen: this many times its slide.
const FIRST_TILE: f64 = 1.25;
/// The part of an open tile played evenly before easing in towards its end,
/// while the next tile's start is not known.
const EVEN_PART: f64 = 0.85;
/// Gentle catch-up multiplier relative to `typical` when only one next tile
/// is waiting (smooth A -> B -> C continuity without 1.3x surge).
const STEADY_FINISH_FACTOR: f64 = 0.92;
/// How long a walk's last tile waits for a late next tile before it ends,
/// in the walk's tiles.
const GIVE_UP: f64 = 4.0;
/// How many recent arrivals the clock is measured from.
const RECENT: usize = 64;
/// A walk whose last tile began this long before (ms) is not begun.
const STALE_MS: f64 = 1500.0;

/// Shortest signed displacement `delta` modulo `period` (0 = non-wrapping).
pub(crate) fn wrap_delta(delta: i32, period: i32) -> i32 {
    if period <= 0 {
        return delta;
    }
    let d = delta.rem_euclid(period);
    if d > period / 2 { d - period } else { d }
}

/// A tile's progress from `p0` at `t0` to 1 at `end` (driver ms): linear,
/// or, `open` (the next tile not known yet), linear up to [`EVEN_PART`] and
/// then exponential ease-in toward 1 without clamping early.
#[derive(Copy, Clone, Debug, PartialEq)]
struct Seg {
    t0: f64,
    p0: f64,
    end: f64,
    open: bool,
}

impl Seg {
    fn at(&self, t: f64) -> f64 {
        if t <= self.t0 {
            return self.p0;
        }
        let x = if self.end > self.t0 { (t - self.t0) / (self.end - self.t0) } else { 1.0 };
        let f = if !self.open || x <= EVEN_PART {
            x.min(1.0)
        } else {
            let tail = 1.0 - EVEN_PART;
            1.0 - tail * (-(x - EVEN_PART) / tail).exp()
        };
        self.p0 + (1.0 - self.p0) * f
    }

    fn to_motion_segment(self, way: (i32, i32), clock_offset: f64) -> MotionSegment {
        let mut start_host_ms = self.t0 + clock_offset;
        let mut p0 = self.p0;
        let mut dur_ms = (self.end - self.t0).max(0.0);
        if start_host_ms < 0.0 {
            p0 = self.at(-clock_offset);
            dur_ms = (self.end + clock_offset).max(0.0);
            start_host_ms = 0.0;
        }
        let start = Duration::from_secs_f64(start_host_ms / 1000.0);
        let (start_ms, start_us) = MotionSegment::split_time(start);
        let duration_us = (dur_ms * 1000.0).round().clamp(0.0, u32::MAX as f64) as u32;
        let curve = if self.open {
            MotionCurve::OpenEaseIn { even_part: EVEN_PART as f32 }
        } else {
            MotionCurve::Linear
        };
        MotionSegment {
            start_ms,
            start_us,
            duration_us,
            curve,
            p0: p0.clamp(0.0, 1.0) as f32,
            delta: way,
        }
    }
}

/// A piece's walk as the viewer plays it.
#[derive(Clone, Debug)]
struct Play {
    serial: u64,
    /// The tile played and its progress.
    k: usize,
    seg: Seg,
    /// When tile `k`'s playing began (driver ms).
    tile_t0: f64,
    /// What `seg` was aimed with: tile `k + 1` known, more planned, backlog >= 2.
    aimed: (bool, bool, bool),
    /// How far along the walk it was shown last, in tiles (never back).
    along: f64,
    /// Monotonically non-increasing host-minus-driver offset for this walk so
    /// ring-buffer eviction never shifts an active GPU curve backwards.
    clock_offset: f64,
    /// Played to its end, and since when (driver ms).
    finished: Option<f64>,
    /// No longer applied (the scene has the piece at its end, or long after).
    done: bool,
}

#[derive(Default)]
pub(crate) struct PieceMotions {
    /// Recent `arrival_host_ms - start_ms` (host ms minus driver ms).
    samples: VecDeque<f64>,
    /// Recent times from one walk tile's start to the next's, by slide
    /// length (driver ms).
    tile_ms: HashMap<u32, f64>,
    plays: HashMap<u32, Play>,
    /// The tiles' arrivals counted into `samples`, per walk: (serial, count).
    counted: HashMap<u32, (u64, usize)>,
    /// Compiled GPU motion groups from the latest `compile`.
    groups: Vec<MotionGroup>,
    /// Compiled GPU schedule per piece key (for focus visibility, motion trace, and tests).
    schedules: HashMap<u32, MotionSchedule>,
}

fn host_ms(at: Instant, host_epoch: Instant) -> f64 {
    if at >= host_epoch {
        at.duration_since(host_epoch).as_secs_f64() * 1000.0
    } else {
        -(host_epoch.duration_since(at).as_secs_f64() * 1000.0)
    }
}

/// Cumulative pixel position after completing tiles `0..count`.
fn completed_position(walk: &scene::Walk, count: usize) -> (i32, i32) {
    let (mut x, mut y) = walk.origin;
    for tile in walk.tiles.iter().take(count) {
        x = x.wrapping_add(tile.way.0);
        y = y.wrapping_add(tile.way.1);
    }
    (x, y)
}

impl PieceMotions {
    /// The time a walk's tile of slide length `ms` has been taking.
    fn typical(&self, ms: u32) -> f64 {
        self.tile_ms.get(&ms).copied().unwrap_or(f64::from(ms) * FIRST_TILE)
    }

    /// Where tile `k` of `walk` ends, aimed at driver time `t` with the tile
    /// at `p` (begun at `tile_t0`): `(end, open)`.
    fn aim(&self, walk: &scene::Walk, k: usize, tile_t0: f64, t: f64, p: f64) -> (f64, bool) {
        let tile = walk.tiles[k];
        let ms = f64::from(tile.ms);
        let soonest = (tile.start_ms as f64 + ms * SLIDE_PART).max(t + (1.0 - p) * ms / SPRINT);
        match walk.tiles.get(k + 1) {
            Some(next) => {
                let backlog = walk.tiles.len() - 1 - k;
                let finish_pace = if backlog >= 2 {
                    ms / SPRINT
                } else {
                    let typ = self.typical(tile.ms);
                    (typ * STEADY_FINISH_FACTOR).clamp(ms / SPRINT, typ)
                };
                let smooth_end = t + (1.0 - p) * finish_pace;
                ((next.start_ms as f64).max(soonest).max(smooth_end), false)
            }
            None if walk.planned > 0 => ((tile_t0 + self.typical(tile.ms) * SAFETY).max(soonest), true),
            None => ((tile_t0 + ms).max(soonest), false),
        }
    }

    /// Advances the walk state of `key` at host time `now_ms` and global clock
    /// offset `global_offset`, returning the active GPU [`MotionSchedule`] if
    /// the piece is still driven by its walk.
    fn advance_schedule(
        &mut self,
        key: u32,
        walk: &scene::Walk,
        now_ms: f64,
        global_offset: f64,
        anchor: (i32, i32),
        world_period: (i32, i32),
    ) -> Option<MotionSchedule> {
        if walk.tiles.is_empty() {
            return None;
        }
        let clock_offset = self
            .plays
            .get(&key)
            .filter(|p| p.serial == walk.serial)
            .map_or(global_offset, |p| p.clock_offset.min(global_offset));
        let t = now_ms - clock_offset;

        if self.plays.get(&key).is_none_or(|p| p.serial != walk.serial) {
            let last = walk.tiles[walk.tiles.len() - 1];
            if t > last.start_ms as f64 + f64::from(last.ms) + STALE_MS {
                return None;
            }
            let first = walk.tiles[0].start_ms as f64;
            let t0 = first.max(t - 17.0);
            let (end, open) = self.aim(walk, 0, t0, t0, 0.0);
            let aimed = (walk.tiles.len() > 1, walk.planned > 0, walk.tiles.len() > 2);
            self.plays.insert(
                key,
                Play {
                    serial: walk.serial,
                    k: 0,
                    seg: Seg { t0, p0: 0.0, end, open },
                    tile_t0: t0,
                    aimed,
                    along: 0.0,
                    clock_offset,
                    finished: None,
                    done: false,
                },
            );
        }

        let mut play = self.plays.remove(&key)?;
        play.clock_offset = clock_offset;
        loop {
            let k = play.k;
            let knows = (walk.tiles.len() > k + 1, walk.planned > 0, walk.tiles.len() > k + 2);
            if knows != play.aimed {
                let now = t.max(play.seg.t0);
                let p = play.seg.at(now).max((play.along - k as f64).clamp(0.0, 1.0));
                let (end, open) = self.aim(walk, k, play.tile_t0, now, p);
                play.seg = Seg { t0: now, p0: p, end, open };
                play.aimed = knows;
            }
            if !play.seg.open && t >= play.seg.end && walk.tiles.len() > k + 1 {
                let t0 = play.seg.end.max(walk.tiles[k + 1].start_ms as f64);
                play.k += 1;
                play.tile_t0 = t0;
                play.aimed = (
                    walk.tiles.len() > play.k + 1,
                    walk.planned > 0,
                    walk.tiles.len() > play.k + 2,
                );
                let (end, open) = self.aim(walk, play.k, t0, t0, 0.0);
                play.seg = Seg { t0, p0: 0.0, end, open };
                continue;
            }
            if play.seg.open && t > play.tile_t0 + GIVE_UP * self.typical(walk.tiles[k].ms) {
                let p = play.seg.at(t).max((play.along - k as f64).clamp(0.0, 1.0));
                play.seg = Seg {
                    t0: t,
                    p0: p,
                    end: t + (1.0 - p) * f64::from(walk.tiles[k].ms),
                    open: false,
                };
                play.aimed = (false, false, false);
            }
            break;
        }
        play.along = play.along.max(play.k as f64 + play.seg.at(t));
        let at_end = !play.seg.open && t >= play.seg.end && walk.tiles.len() == play.k + 1;
        if at_end && play.finished.is_none() {
            play.finished = Some(t);
        }
        if let Some(f) = play.finished {
            let final_pos = completed_position(walk, walk.tiles.len());
            let end_delta = (
                wrap_delta(final_pos.0.wrapping_sub(anchor.0), world_period.0),
                wrap_delta(final_pos.1.wrapping_sub(anchor.1), world_period.1),
            );
            if end_delta == (0, 0) || t > f + 2000.0 {
                play.done = true;
            }
        }

        let schedule = (!play.done).then(|| {
            let completed = completed_position(walk, play.k);
            let origin = (
                wrap_delta(completed.0.wrapping_sub(anchor.0), world_period.0),
                wrap_delta(completed.1.wrapping_sub(anchor.1), world_period.1),
            );
            let mut segments = Vec::with_capacity(walk.tiles.len() - play.k);
            segments.push(play.seg.to_motion_segment(walk.tiles[play.k].way, play.clock_offset));
            // Chain any already-known subsequent tiles so the GPU evaluates across
            // tile boundaries seamlessly even between CPU schedule refreshes.
            let mut prev_end = play.seg.end;
            let mut prev_open = play.seg.open;
            for j in (play.k + 1)..walk.tiles.len() {
                if prev_open {
                    break;
                }
                let t0 = prev_end.max(walk.tiles[j].start_ms as f64);
                let (end, open) = self.aim(walk, j, t0, t0, 0.0);
                let seg = Seg { t0, p0: 0.0, end, open };
                segments.push(seg.to_motion_segment(walk.tiles[j].way, play.clock_offset));
                prev_end = end;
                prev_open = open;
            }
            MotionSchedule { origin, segments }
        });

        self.plays.insert(key, play);
        schedule
    }

    /// Compiles active walks and `scene.motions` into GPU [`MotionGroup`]s on
    /// the unified host clock (`now` relative to `host_epoch`).
    ///
    /// Calling this on steady mid-tile frames returns the identical `MotionGroup`
    /// slice so the caller skips `TileRenderer::set_motions` and performs zero
    /// CPU or GPU world mutations while `tile_motion_cs` animates the pieces.
    pub(crate) fn compile<'w>(
        &mut self,
        scene: &scene::Scene,
        now: Instant,
        host_epoch: Instant,
        world_period: (i32, i32),
        focus_markers: &[usize],
        walk: impl Fn(u32) -> Option<(&'w scene::Walk, &'w [Instant])>,
    ) -> &[MotionGroup] {
        // Count every newly arrived tile into the host-minus-driver clock offset.
        for m in &scene.motions {
            let Some((w, arrived)) = walk(m.key) else { continue };
            let counted = self.counted.get(&m.key).filter(|c| c.0 == w.serial).map_or(0, |c| c.1);
            for (i, at) in arrived
                .iter()
                .enumerate()
                .skip(counted)
                .take(w.tiles.len().saturating_sub(counted))
            {
                let at_ms = host_ms(*at, host_epoch);
                if self.samples.len() == RECENT {
                    self.samples.pop_front();
                }
                self.samples.push_back(at_ms - w.tiles[i].start_ms as f64);
                if i > 0 {
                    let gap = (w.tiles[i].start_ms - w.tiles[i - 1].start_ms) as f64;
                    let seen = self.tile_ms.entry(w.tiles[i].ms).or_insert(gap);
                    *seen = 0.7 * *seen + 0.3 * gap;
                }
            }
            self.counted.insert(m.key, (w.serial, arrived.len().min(w.tiles.len())));
        }

        self.groups.clear();
        self.schedules.clear();

        let Some(global_offset) = self.samples.iter().copied().reduce(f64::min) else {
            return &self.groups;
        };
        let now_ms = host_ms(now, host_epoch);
        self.plays.retain(|key, _| scene.motions.iter().any(|m| m.key == *key));

        let n = scene.sprites.len() as u32;
        for m in &scene.motions {
            let Some((w, _)) = walk(m.key) else { continue };
            let Some(schedule) =
                self.advance_schedule(m.key, w, now_ms, global_offset, m.anchor, world_period)
            else {
                continue;
            };
            let range = (m.sprites.0.min(n), m.sprites.1.min(n));
            let focus_match = scene.focus_motion.is_some_and(|fm| fm.key != 0 && fm.key == m.key);
            let mut targets = Vec::with_capacity(
                (range.1 - range.0) as usize
                    + m.cells.len()
                    + if focus_match { focus_markers.len() } else { 0 },
            );
            for i in range.0..range.1 {
                targets.push(MotionTarget::FreeSprite { index: i as usize });
            }
            for &(layer, col, row) in &m.cells {
                targets.push(MotionTarget::Cell {
                    layer: LayerId(layer as usize),
                    slot: None,
                    col,
                    row,
                });
            }
            if focus_match {
                for &index in focus_markers {
                    targets.push(MotionTarget::MarkerSprite { index });
                }
            }
            self.schedules.insert(m.key, schedule.clone());
            if !targets.is_empty() {
                self.groups.push(MotionGroup { schedule, targets });
            }
        }
        &self.groups
    }

    /// Whether any compiled GPU motion schedule is still unsettled at `now`
    /// (relative to `host_epoch`) and requires smooth vsync redraws.
    pub(crate) fn has_active(&self, now: Instant, host_epoch: Instant) -> bool {
        let time = now.saturating_duration_since(host_epoch);
        let (ms, us) = MotionSegment::split_time(time);
        self.groups.iter().any(|g| !g.schedule.is_settled_at(ms, us))
    }

    /// Evaluates piece `key`'s displacement at host time `time`, if non-zero.
    pub(crate) fn moved_at(&self, key: u32, time: Duration) -> Option<(i32, i32)> {
        self.schedules
            .get(&key)
            .map(|s| s.evaluate_at(time))
            .filter(|&o| o != (0, 0))
    }

    /// Approximate focus position at `time` (in downscaled world pixels) for
    /// visibility checks such as arrow bobbing culling.
    pub(crate) fn focus_at(&self, scene: &scene::Scene, time: Duration, downscale: u32) -> Option<(i32, i32)> {
        let Some(m) = scene.focus_motion else { return scene.focus };
        let n = downscale.max(1) as i32;
        let (dx, dy) = self.moved_at(m.key, time).filter(|_| m.key != 0).unwrap_or((0, 0));
        Some((m.from.0 + dx / n, m.from.1 + dy / n))
    }
}

#[cfg(test)]
mod tests;
