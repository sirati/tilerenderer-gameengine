use super::*;
use scene::{PointerState, Scene};

/// The active queued report's confirm button is a target of the Alt mode;
/// moving onto it updates local Hover state without leaking a MouseMove to
/// the driver, pressing arms Pressed, and releasing emits CloseQueued once.
#[test]
fn the_first_queued_reports_button_is_an_alt_target_and_its_click_reads_it() {
    let scene = Scene::default();
    let mut layout = Layout::default();
    layout.set_queued_shown(vec![crate::scaling::QueuedShown {
        serial: 4,
        view: 0x1101,
        rect: [1200, 16, 376, 297],
        button: Some([1530, 279, 24, 24]),
    }]);
    let targets = SnapInput::targets(&scene, &layout);
    let target = targets.iter().find(|t| t.id == QUEUED_ID).expect("the queued report's target");
    assert_eq!(target.rect, [1530.0, 279.0, 24.0, 24.0], "the active report's confirm button");
    assert_eq!(targets.iter().filter(|t| t.id == QUEUED_ID - 1).count(), 0);
    let at = target.center();
    let mut snap = SnapInput::default();

    // Alt-snap move onto QUEUED_ID updates Hover without leaking MouseMove to the game.
    let moved = snap.perform(vec![Action::Move(at)], &mut layout);
    assert!(
        !moved.iter().any(|i| matches!(i, Input::MouseMove { .. } | Input::WorldMove { .. })),
        "Alt-snap move onto queued report must not leak pointer move: {moved:?}"
    );
    assert_eq!(layout.queued_pointer_state(), Some((0x1101, PointerState::Hover)));
    assert!(layout.take_queued_redraw());

    // Down arms Pressed without closing yet.
    let down_out = snap.perform(vec![Action::Button { button: Button::Left, down: true, at }], &mut layout);
    assert!(down_out.is_empty(), "down alone must not close: {down_out:?}");
    assert_eq!(layout.queued_pointer_state(), Some((0x1101, PointerState::Pressed)));

    // Up inside button emits CloseQueued and clears the active card.
    let up_out = snap.perform(vec![Action::Button { button: Button::Left, down: false, at }], &mut layout);
    assert_eq!(
        up_out
            .iter()
            .filter(|i| matches!(i, Input::CloseQueued { .. } | Input::MouseButton { .. }))
            .cloned()
            .collect::<Vec<_>>(),
        vec![Input::CloseQueued { serial: 4 }],
        "{up_out:?}"
    );
    assert!(layout.queued_shown().is_empty());
}
