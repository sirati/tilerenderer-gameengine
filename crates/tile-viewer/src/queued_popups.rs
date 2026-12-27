//! Reports the driver accepted at once and left to the viewer to show
//! (`scene::Interface::queued`, docs/modal-input.md "Reports the game does
//! not wait for"). They are no modal: the driver's game went on. The viewer
//! shows strictly one queued report at a time at the window's top-right
//! (`scaling::queued_places`: clear of a modal popup, the world's middle,
//! and any FPS overlay); a second report in `scene::Interface::queued` stays
//! prefetched off-screen so confirming the current report advances in 0 ms.
//! Left-click press and release inside its confirm button (or Enter/Esc with
//! the pointer on it and no modal dialog open) closes the current report;
//! all pointer moves, wheels, scrolls, and clicks on the popup are swallowed
//! so nothing leaks to the world beneath. The active report's confirm button
//! is a target of the Alt mode (`Layout::queued_targets`).

use super::{button_index, inside, Button, Input, Layout};
use crate::scaling::QueuedShown;

const VK_RETURN: u32 = 0x0D;
const VK_ESCAPE: u32 = 0x1B;

/// The interactive confirm rectangle of a shown queued report: its OK button
/// if the driver named one, otherwise the whole card.
pub(super) fn confirm_rect(q: QueuedShown) -> [i32; 4] {
    q.button.unwrap_or(q.rect)
}

/// The queued reports as shown, and what the driver is to hear of them.
#[derive(Clone, Debug, Default)]
pub(super) struct Queued {
    /// As arranged in the last frame (`scaling::Arranged::queued`), at most
    /// the single active card shown.
    shown: Vec<QueuedShown>,
    /// Read here, until the driver stops sending them (not drawn).
    closing: Vec<u64>,
    /// All queued serials present in the last scene passed to `queued_frame`.
    scene_serials: Vec<u64>,
    /// Whether `scene_serials` came from `queued_frame` (false only when a
    /// unit test populates `set_queued_shown` directly).
    scene_serials_known: bool,
    /// Driver-reported count of additional queued reports beyond `scene.interface.queued`.
    queued_more: u32,
    /// Unread reports remaining (visible/prefetched + `queued_more`).
    remaining: usize,
    /// Monotonic total reports in the current sequential batch (reset when `remaining == 0`).
    batch_total: usize,
    /// Reports read so far in the current sequential batch.
    batch_read: usize,
    /// `Input::CloseQueued` not sent yet.
    outbox: Vec<Input>,
    /// Buttons whose press landed on the popup: their release is swallowed too.
    swallowed: [bool; 3],
    /// Keys whose press closed one: their release does nothing either.
    keys: Vec<u32>,
    /// Active report serial currently armed by a Left button press inside its confirm rect.
    pressed: Option<u64>,
    /// Whether the pointer was inside the active report's confirm rect on last check.
    hovered: bool,
    /// Alt-snap pointer position while resting on the active queued report.
    snap_pointer: Option<(i32, i32)>,
    /// Local visual state changed (hover, press, release, or dismiss) and needs a redraw.
    redraw: bool,
}

impl Queued {
    /// The driver's inputs this asks for (`Layout::route`).
    pub(super) fn take_inputs(&mut self) -> Vec<Input> {
        std::mem::take(&mut self.outbox)
    }

    /// The single active (non-closing) queued report currently shown.
    fn active(&self) -> Option<QueuedShown> {
        self.shown.iter().find(|q| !self.closing.contains(&q.serial)).copied()
    }

    /// Updates sequential batch counters for `remaining` unread reports.
    fn update_batch(&mut self, remaining: usize) {
        self.remaining = remaining;
        if remaining == 0 {
            self.batch_total = 0;
            self.batch_read = 0;
        } else {
            self.batch_total = self.batch_total.max(self.batch_read.saturating_add(remaining));
        }
    }

    /// Adopts geometry and scene metadata from a presented frame while
    /// preserving live in-flight interaction state (`closing`, `outbox`,
    /// `swallowed`, `keys`, `pressed`, `snap_pointer`, and batch reads).
    pub(super) fn adopt_presented(&mut self, frame: Queued, pointer: Option<(i32, i32)>) {
        if frame.scene_serials_known {
            self.closing.retain(|s| frame.scene_serials.contains(s));
            self.scene_serials = frame.scene_serials;
            self.scene_serials_known = true;
            self.queued_more = frame.queued_more;
        } else {
            self.closing.retain(|s| frame.shown.iter().any(|q| q.serial == *s));
        }
        self.shown = frame.shown.into_iter().filter(|q| !self.closing.contains(&q.serial)).collect();
        if self.scene_serials_known {
            let live_remaining = self
                .scene_serials
                .iter()
                .filter(|s| !self.closing.contains(s))
                .count()
                + self.queued_more as usize;
            self.remaining = live_remaining;
            if live_remaining == 0 {
                self.batch_total = 0;
                self.batch_read = 0;
            } else {
                self.batch_total = self
                    .batch_total
                    .max(frame.batch_total)
                    .max(self.batch_read.saturating_add(live_remaining));
            }
        } else if self.shown.is_empty() {
            self.remaining = 0;
            self.batch_total = 0;
            self.batch_read = 0;
        }
        if self.pressed.is_some() && self.active().map(|q| q.serial) != self.pressed {
            self.pressed = None;
            self.redraw = true;
        }
        let eff = self.snap_pointer.or(pointer);
        let over = self
            .active()
            .is_some_and(|q| eff.is_some_and(|p| inside(confirm_rect(q), p)));
        if over != self.hovered {
            self.hovered = over;
            self.redraw = true;
        }
    }

    /// The first one shown is read: it goes, the driver hears of it.
    fn read_first(&mut self) -> bool {
        let Some(first) = self.active() else { return false };
        self.closing.push(first.serial);
        self.outbox.push(Input::CloseQueued { serial: first.serial });
        self.shown.retain(|q| q.serial != first.serial);
        self.pressed = None;
        self.hovered = false;
        self.redraw = true;
        self.batch_read = self.batch_read.saturating_add(1);
        self.remaining = self.remaining.saturating_sub(1);
        if self.remaining == 0 {
            self.batch_total = 0;
            self.batch_read = 0;
        }
        log::info!("viewer: queued report {} read", first.serial);
        true
    }
}

impl Layout {
    /// The active (non-closing) queued report currently shown, if any.
    fn active_queued(&self) -> Option<QueuedShown> {
        self.queued.active()
    }

    /// The queued reports as `scaling::arrange` showed them.
    pub fn set_queued_shown(&mut self, shown: Vec<QueuedShown>) {
        self.queued.shown = shown.into_iter().filter(|q| !self.queued.closing.contains(&q.serial)).collect();
        if self.queued.pressed.is_some() && self.active_queued().map(|q| q.serial) != self.queued.pressed {
            self.queued.pressed = None;
        }
        let pointer = self
            .queued
            .snap_pointer
            .or_else(|| (!self.locked && self.pointer_inside).then_some(self.pointer));
        self.queued.hovered = self
            .active_queued()
            .is_some_and(|q| pointer.is_some_and(|p| inside(confirm_rect(q), p)));
    }

    /// The queued reports as shown now (canvas pixels), at most the single active card.
    pub fn queued_shown(&self) -> &[QueuedShown] {
        &self.queued.shown
    }

    /// Rectangles of active queued popups covering the canvas (for `interface_cover`).
    pub(super) fn queued_cover_rects(&self) -> impl Iterator<Item = [i32; 4]> + '_ {
        self.active_queued().map(|q| q.rect).into_iter()
    }

    /// Only the single first non-closing queued report receives a camera;
    /// closing reports and prefetched waiting reports behind it get `None` so
    /// cards never visually stack while still advancing in 0 ms on dismiss.
    pub(super) fn queued_frame(&mut self, scene: &scene::Scene, frame: &mut super::Frame) {
        let queued = &scene.interface.queued;
        self.queued.scene_serials = queued.iter().map(|q| q.serial).collect();
        self.queued.scene_serials_known = true;
        self.queued.queued_more = scene.interface.queued_more;
        self.queued.closing.retain(|s| queued.iter().any(|q| q.serial == *s));
        self.queued.shown.retain(|s| queued.iter().any(|q| q.serial == s.serial));
        let active_serial = queued
            .iter()
            .find(|q| !self.queued.closing.contains(&q.serial))
            .map(|q| q.serial);
        for (i, v) in scene.views.iter().enumerate() {
            if let Some(q) = queued.iter().find(|q| q.view == v.id) {
                if Some(q.serial) != active_serial {
                    if let Some(camera) = frame.view_cameras.get_mut(i) {
                        *camera = None;
                    }
                }
            }
        }
        let remaining = queued
            .iter()
            .filter(|q| !self.queued.closing.contains(&q.serial))
            .count()
            + scene.interface.queued_more as usize;
        self.queued.update_batch(remaining);
    }

    /// Local pointer state for the active queued report's confirm button,
    /// driving viewer-local `Feedback::replacements_with_local`.
    pub fn queued_pointer_state(&self) -> Option<(u32, scene::PointerState)> {
        let active = self.active_queued()?;
        let pointer = self
            .queued
            .snap_pointer
            .or_else(|| (!self.locked && self.pointer_inside).then_some(self.pointer));
        let over_confirm = pointer.is_some_and(|p| inside(confirm_rect(active), p));
        let state = if self.queued.pressed == Some(active.serial) {
            if over_confirm {
                scene::PointerState::Pressed
            } else {
                scene::PointerState::Hover
            }
        } else if over_confirm {
            scene::PointerState::Hover
        } else {
            scene::PointerState::Normal
        };
        Some((active.view, state))
    }

    /// Progress badge `(popup_rect, shown_index, batch_total)` for sequential
    /// queued reports; hidden (`None`) when at most 1 report waits.
    pub fn queued_badge(&self) -> Option<([i32; 4], usize, usize)> {
        let active = self.active_queued()?;
        if self.queued.batch_total <= 1 {
            return None;
        }
        let shown = (self.queued.batch_read + 1).min(self.queued.batch_total);
        Some((active.rect, shown, self.queued.batch_total))
    }

    /// Whether local queued popup visual state changed since the last check.
    pub fn take_queued_redraw(&mut self) -> bool {
        std::mem::take(&mut self.queued.redraw)
    }

    /// Updates the Alt-snap pointer position over queued popups (or clears it).
    pub(crate) fn set_queued_snap_pointer(&mut self, at: Option<(i32, i32)>) {
        if self.queued.snap_pointer == at {
            return;
        }
        let before = self.queued_pointer_state();
        self.queued.snap_pointer = at;
        let after = self.queued_pointer_state();
        let over = self
            .active_queued()
            .is_some_and(|q| at.is_some_and(|p| inside(confirm_rect(q), p)));
        self.queued.hovered = over;
        if before != after {
            self.queued.redraw = true;
        }
    }

    /// Clears transient queued popup interaction state on focus loss / pointer leave.
    pub(super) fn queued_clear_interaction(&mut self) {
        let visual_changed = self.queued.pressed.take().is_some()
            || std::mem::take(&mut self.queued.hovered)
            || self.queued.snap_pointer.take().is_some();
        self.queued.swallowed = [false; 3];
        self.queued.keys.clear();
        if visual_changed {
            self.queued.redraw = true;
        }
    }

    /// Whether canvas pixel `p` is on the active queued report.
    pub(crate) fn on_queued(&self, p: (i32, i32)) -> bool {
        self.active_queued().is_some_and(|q| inside(q.rect, p))
    }

    /// Tracks pointer motion for queued popup hover/press feedback. Returns
    /// `true` when the motion must be swallowed (over the active popup or
    /// while dragging an armed confirm button press).
    pub(super) fn queued_motion(&mut self, p: (i32, i32)) -> bool {
        let over_confirm = self.active_queued().is_some_and(|q| inside(confirm_rect(q), p));
        if over_confirm != self.queued.hovered {
            self.queued.hovered = over_confirm;
            self.queued.redraw = true;
        }
        self.on_queued(p) || self.queued.pressed.is_some()
    }

    /// A mouse button at `p`: `Some` (what goes to the driver: the report
    /// it read, or empty when swallowed) if it was on the active queued
    /// report (not with the mouse captured: it plays the world then).
    pub(super) fn queued_button(&mut self, button: Button, down: bool, p: (i32, i32)) -> Option<Vec<Input>> {
        if down && self.locked {
            return None;
        }
        self.queued_click(button, down, p)
    }

    /// A click of the regular or Alt-mode pointer at `p`:
    /// - Left press inside `confirm_rect` arms confirmation (`PointerState::Pressed`).
    /// - Left release inside `confirm_rect` confirms (`CloseQueued`); releasing
    ///   outside cancels without closing.
    /// - Body clicks and right/middle clicks on the popup rect are swallowed.
    pub fn queued_click(&mut self, button: Button, down: bool, p: (i32, i32)) -> Option<Vec<Input>> {
        let b = button_index(button);
        if !down {
            if !std::mem::take(&mut self.queued.swallowed[b]) {
                return None;
            }
            if button == Button::Left {
                let armed = self.queued.pressed.take();
                if armed.is_some() {
                    self.queued.redraw = true;
                    if self
                        .active_queued()
                        .is_some_and(|a| Some(a.serial) == armed && inside(confirm_rect(a), p))
                    {
                        self.queued.read_first();
                        return Some(self.queued.take_inputs());
                    }
                }
            }
            return Some(Vec::new());
        }
        let active = self.active_queued()?;
        if !inside(active.rect, p) {
            return None;
        }
        self.queued.swallowed[b] = true;
        if button == Button::Left && inside(confirm_rect(active), p) {
            self.queued.pressed = Some(active.serial);
            self.queued.hovered = true;
            self.queued.redraw = true;
        }
        Some(Vec::new())
    }

    /// Enter or Esc with the pointer on the active queued report (and no modal
    /// dialog open) reads it (`true`: the key and its release go no further).
    pub(super) fn queued_key(&mut self, vk: u32, down: bool) -> bool {
        if !down {
            let held = self.queued.keys.contains(&vk);
            self.queued.keys.retain(|&k| k != vk);
            return held;
        }
        if self.queued.keys.contains(&vk) {
            // (A key held repeats its press.)
            return true;
        }
        if !matches!(vk, VK_RETURN | VK_ESCAPE) || self.locked || self.popup_shown || !self.on_queued(self.pointer) {
            return false;
        }
        self.queued.keys.push(vk);
        self.queued.read_first();
        true
    }

    /// The Alt mode's targets on the queued reports (canvas pixels): the
    /// active report's confirm button, else all of it.
    pub fn queued_targets(&self) -> Vec<[i32; 4]> {
        self.active_queued().map(confirm_rect).into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scaling::QueuedShown;
    use scene::{PointerState, QueuedPopup, Scene, View, ViewState};

    fn layout(shown: &[(u64, [i32; 4])]) -> Layout {
        let mut l = Layout::default();
        l.set_queued_shown(
            shown
                .iter()
                .map(|&(serial, rect)| QueuedShown {
                    serial,
                    view: 0x1100 + serial as u32,
                    rect,
                    button: Some([rect[0] + 10, rect[1] + rect[3] - 30, 24, 24]),
                })
                .collect(),
        );
        l
    }

    #[test]
    fn confirm_button_press_release_drag_off_cancel_and_body_swallow() {
        let rect = [600, 16, 300, 200];
        let btn = (620, 196);
        let body = (750, 100);
        let mut l = layout(&[(1, rect)]);

        // Beside popup: passes through to driver.
        assert_eq!(l.queued_button(Button::Left, true, (100, 100)), None);
        assert_eq!(l.queued_button(Button::Left, false, (100, 100)), None);

        // Hover over body: Normal; hover over button: Hover + redraw.
        assert!(l.queued_motion(body));
        assert_eq!(l.queued_pointer_state(), Some((0x1101, PointerState::Normal)));
        assert!(!l.take_queued_redraw());
        l.pointer = btn;
        assert!(l.queued_motion(btn));
        assert_eq!(l.queued_pointer_state(), Some((0x1101, PointerState::Hover)));
        assert!(l.take_queued_redraw());

        // Left press on body (outside button): swallowed, does not arm or close.
        assert_eq!(l.queued_button(Button::Left, true, body), Some(vec![]));
        assert_eq!(l.queued_button(Button::Left, false, body), Some(vec![]));
        assert_eq!(l.queued_shown().len(), 1);

        // Right and middle clicks on button/body: swallowed, do not close.
        for b in [Button::Right, Button::Middle] {
            assert_eq!(l.queued_button(b, true, btn), Some(vec![]));
            assert_eq!(l.queued_button(b, false, btn), Some(vec![]));
            assert_eq!(l.queued_shown().len(), 1);
        }

        // Left press inside confirm button arms Pressed, does not close yet.
        assert_eq!(l.queued_button(Button::Left, true, btn), Some(vec![]));
        assert_eq!(l.queued_pointer_state(), Some((0x1101, PointerState::Pressed)));
        assert!(l.take_queued_redraw());
        assert_eq!(l.queued_shown().len(), 1);

        // Dragging outside confirm button while held switches to Hover and cancels on release.
        l.pointer = (100, 100);
        assert!(l.queued_motion((100, 100)), "armed drag stays swallowed");
        assert_eq!(l.queued_pointer_state(), Some((0x1101, PointerState::Hover)));
        assert!(l.take_queued_redraw());
        assert_eq!(l.queued_button(Button::Left, false, (100, 100)), Some(vec![]));
        assert_eq!(l.queued_shown().len(), 1, "drag-off release must not close");
        assert_eq!(l.queued_pointer_state(), Some((0x1101, PointerState::Normal)));

        // Left press + release inside confirm button confirms and emits CloseQueued once.
        l.pointer = btn;
        assert_eq!(l.queued_button(Button::Left, true, btn), Some(vec![]));
        assert_eq!(l.queued_button(Button::Left, false, btn), Some(vec![Input::CloseQueued { serial: 1 }]));
        assert!(l.queued_shown().is_empty());

        // Driver still sends serial 1 for one more frame: stays filtered out.
        l.set_queued_shown(vec![QueuedShown { serial: 1, view: 0x1101, rect, button: None }]);
        assert!(l.queued_shown().is_empty());

        // Captured mouse: plays the world instead of queued popups.
        let mut l = layout(&[(2, rect)]);
        l.locked = true;
        assert_eq!(l.queued_button(Button::Left, true, btn), None);
    }

    #[test]
    fn pointer_move_wheel_scroll_and_edge_cover_never_leak_through_popup() {
        let rect = [600, 16, 300, 200];
        let mut l = layout(&[(1, rect)]);
        assert!(l.interface_cover().contains(&rect), "interface_cover must include queued popup to block edge scrolling");
        assert_eq!(l.route(Input::MouseMove { x: 700, y: 100 }), vec![]);
        assert_eq!(l.route(Input::Wheel { delta: 120, x: 700, y: 100 }), vec![]);
        assert_eq!(l.route(Input::Scroll { dx: 0, dy: 500, pixels: true, x: 700, y: 100 }), vec![]);
    }

    #[test]
    fn enter_and_escape_read_the_first_only_with_pointer_on_queue_and_no_modal_popup() {
        let mut l = layout(&[(5, [600, 16, 300, 200])]);
        l.pointer = (10, 10);
        assert!(!l.queued_key(VK_RETURN, true), "elsewhere Enter is the game's");
        assert!(!l.queued_key(VK_RETURN, false));
        l.pointer = (700, 100);
        l.popup_shown = true;
        assert!(!l.queued_key(VK_RETURN, true), "modal dialog keeps Enter priority");
        assert!(!l.queued_key(VK_ESCAPE, true), "modal dialog keeps Escape priority");
        l.popup_shown = false;
        assert!(!l.queued_key(0x41, true), "other keys are the game's");
        assert!(l.queued_key(VK_ESCAPE, true));
        assert!(l.queued_key(VK_ESCAPE, true), "repeats swallowed");
        assert_eq!(l.queued.take_inputs(), vec![Input::CloseQueued { serial: 5 }]);
        assert!(l.queued_key(VK_ESCAPE, false), "its release swallowed");
        assert!(!l.queued_key(VK_RETURN, true), "nothing left to read");
        assert!(l.queued_targets().is_empty());
    }

    #[test]
    fn single_card_prefetch_hides_second_camera_and_advances_in_zero_ms() {
        let mut scene = Scene::default();
        scene.views = vec![
            ViewState { id: 0x1100, view: View { interface_only: true, origin: (0, 0), viewport: (300, 200), ..Default::default() }, overlay: vec![] },
            ViewState { id: 0x1101, view: View { interface_only: true, origin: (0, 0), viewport: (300, 200), ..Default::default() }, overlay: vec![] },
        ];
        scene.interface.queued = vec![
            QueuedPopup { view: 0x1100, serial: 10, button: Some([250, 160, 30, 30]) },
            QueuedPopup { view: 0x1101, serial: 11, button: Some([250, 160, 30, 30]) },
        ];
        scene.interface.queued_more = 3; // 5 total remaining

        let mut l = Layout::default();
        let mut frame = crate::layout::Frame { view_cameras: vec![Some(0), Some(1)], ..Default::default() };
        l.queued_frame(&scene, &mut frame);
        assert_eq!(frame.view_cameras, vec![Some(0), None], "only the first unread report gets a camera");
        l.set_queued_shown(vec![QueuedShown { serial: 10, view: 0x1100, rect: [600, 16, 300, 200], button: Some([850, 176, 30, 30]) }]);
        assert_eq!(l.queued_badge(), Some(([600, 16, 300, 200], 1, 5)));

        // Dismiss serial 10: next queued_frame immediately assigns camera to prefetched serial 11!
        assert_eq!(l.queued_button(Button::Left, true, (860, 185)), Some(vec![]));
        assert_eq!(l.queued_button(Button::Left, false, (860, 185)), Some(vec![Input::CloseQueued { serial: 10 }]));
        let mut frame2 = crate::layout::Frame { view_cameras: vec![Some(0), Some(1)], ..Default::default() };
        l.queued_frame(&scene, &mut frame2);
        assert_eq!(frame2.view_cameras, vec![None, Some(1)], "prefetched report 11 shows immediately");
        l.set_queued_shown(vec![QueuedShown { serial: 11, view: 0x1101, rect: [600, 16, 300, 200], button: Some([850, 176, 30, 30]) }]);
        assert_eq!(l.queued_badge(), Some(([600, 16, 300, 200], 2, 5)));

        // Single remaining report hides the progress badge.
        let mut single = Scene::default();
        single.views = vec![scene.views[0].clone()];
        single.interface.queued = vec![QueuedPopup { view: 0x1100, serial: 99, button: None }];
        let mut l_single = Layout::default();
        let mut frame_s = crate::layout::Frame { view_cameras: vec![Some(0)], ..Default::default() };
        l_single.queued_frame(&single, &mut frame_s);
        l_single.set_queued_shown(vec![QueuedShown { serial: 99, view: 0x1100, rect: [600, 16, 300, 200], button: None }]);
        assert_eq!(l_single.queued_badge(), None);
    }

    #[test]
    fn routed_input_reaches_the_driver_beside_the_queue_and_reads_it_on_confirm_release() {
        let mut l = layout(&[(7, [600, 16, 300, 200])]);
        l.pointer = (700, 100);
        assert_eq!(l.route(Input::Key { vk: VK_RETURN, down: true, text: None }), vec![Input::CloseQueued { serial: 7 }]);
        assert_eq!(l.route(Input::Key { vk: VK_RETURN, down: false, text: None }), vec![]);
        let mut l = layout(&[(8, [600, 16, 300, 200])]);
        // Press + release inside confirm button ([610, 186, 24, 24]).
        assert_eq!(l.route(Input::MouseButton { button: Button::Left, down: true, x: 620, y: 196 }), vec![]);
        assert_eq!(l.route(Input::MouseButton { button: Button::Left, down: false, x: 620, y: 196 }), vec![Input::CloseQueued { serial: 8 }]);
        let mut l = layout(&[(9, [600, 16, 300, 200])]);
        l.pointer = (5, 5);
        assert!(!l.route(Input::Key { vk: VK_RETURN, down: true, text: None }).contains(&Input::CloseQueued { serial: 9 }));
    }
}
