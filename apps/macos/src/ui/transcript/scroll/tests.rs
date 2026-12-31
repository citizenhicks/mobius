use super::{TranscriptScroll, history_destination, splice_chat_rows};
#[cfg(feature = "snapshot")]
use gpui::{AppContext as _, Render, point, size};
use gpui::{FollowMode, ListAlignment, ListOffset, ListState, px};
use std::sync::Arc;

#[test]
fn history_and_tail_changes_preserve_the_current_row_and_pixel_offset() {
    let old = ["history", "a", "b", "c", "working"].map(Arc::from);
    let new = ["history", "older", "a", "b", "c", "answer", "waiting"].map(Arc::from);
    let list = ListState::new(old.len(), ListAlignment::Top, px(0.));
    list.set_follow_mode(FollowMode::Tail);
    list.scroll_to(ListOffset {
        item_ix: 2,
        offset_in_item: px(37.),
    });
    // The reader moves again while the older turn is on its way.
    list.scroll_to(ListOffset {
        item_ix: 3,
        offset_in_item: px(91.),
    });
    splice_chat_rows(&list, &old, &new);
    let top = list.logical_scroll_top();
    assert_eq!(&*new[top.item_ix], "c");
    assert_eq!(top.offset_in_item, px(91.));
    assert!(!list.is_following_tail());
}

#[test]
fn history_insertion_keeps_tail_following_and_an_unchanged_top() {
    let old = ["history", "a", "b", "c"].map(Arc::from);
    let new = ["older", "a", "b", "c"].map(Arc::from);
    let list = ListState::new(old.len(), ListAlignment::Top, px(0.));
    list.set_follow_mode(FollowMode::Tail);
    splice_chat_rows(&list, &old, &new);
    assert!(list.is_following_tail());
    list.scroll_to(ListOffset {
        item_ix: 2,
        offset_in_item: px(22.),
    });
    splice_chat_rows(&list, &new, &new);
    assert_eq!(list.logical_scroll_top().item_ix, 2);
    assert_eq!(list.logical_scroll_top().offset_in_item, px(22.));
    assert!(!list.is_following_tail());
}

#[test]
fn a_deferred_history_restore_yields_to_a_newer_scroll() {
    let placed = ListOffset {
        item_ix: 2,
        offset_in_item: px(30.),
    };
    let pending = || {
        let list = ListState::new(4, ListAlignment::Top, px(1000.));
        list.scroll_to(placed);
        TranscriptScroll {
            settling: Some((placed, px(40.))),
            list: Some(list),
            ..TranscriptScroll::default()
        }
    };
    let offset = |state: &TranscriptScroll| {
        state
            .list
            .as_ref()
            .unwrap()
            .logical_scroll_top()
            .offset_in_item
    };

    let mut untouched = pending();
    untouched.settle_history_restore();
    assert_ne!(
        offset(&untouched),
        px(30.),
        "nothing cancelled it, so it applies"
    );
    assert!(untouched.settling.is_none());

    // Return to latest waits before its first move, so the position has not changed yet.
    let mut gliding = pending();
    gliding.cancel_history_restore();
    gliding.settle_history_restore();
    assert_eq!(offset(&gliding), px(30.));

    // A move that bypasses the scroll handler, such as a rail jump, also wins.
    let mut moved = pending();
    let jump = ListOffset {
        item_ix: 1,
        offset_in_item: px(30.),
    };
    moved.list.as_ref().unwrap().scroll_to(jump);
    moved.settle_history_restore();
    assert_eq!(moved.list.as_ref().unwrap().logical_scroll_top().item_ix, 1);
    assert_eq!(offset(&moved), px(30.));
}

#[cfg(feature = "snapshot")]
fn draw_list(cx: &mut gpui::VisualTestContext, list: &ListState, heights: &[gpui::Pixels]) {
    use gpui::{Context, IntoElement, ListState, Styled as _, Window, div};
    use std::rc::Rc;

    struct Rows {
        list: ListState,
        heights: Rc<[gpui::Pixels]>,
    }
    impl Render for Rows {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let heights = Rc::clone(&self.heights);
            gpui::list(ListState::clone(&self.list), move |index, _, _| {
                div().h(heights[index]).w_full().into_any_element()
            })
            .size_full()
        }
    }
    cx.draw(point(px(0.), px(0.)), size(px(400.), px(300.)), |_, cx| {
        cx.new(|_| Rows {
            list: ListState::clone(list),
            heights: Rc::from(heights),
        })
        .into_any_element()
    });
}

#[cfg(feature = "snapshot")]
#[gpui::test]
fn opening_turn_fits_unused_room_and_stays_anchored_across_prepend(cx: &mut gpui::TestAppContext) {
    use super::{RoomKind, TurnRoom};

    let cx = cx.add_empty_window();
    let short = ["previous", "latest", "reply"].map(Arc::from);
    let list = ListState::new(short.len(), ListAlignment::Top, px(1000.));
    list.set_follow_mode(FollowMode::Tail);
    list.scroll_to(ListOffset {
        item_ix: 1,
        offset_in_item: px(0.),
    });
    let mut state = TranscriptScroll {
        rows: short.to_vec(),
        room: Some(TurnRoom {
            row: "latest".into(),
            height: px(300.),
            kind: RoomKind::Opening { fitted: None },
        }),
        ..TranscriptScroll::default()
    };
    draw_list(cx, &list, &[px(100.), px(40.), px(360.)]);
    assert!(state.needs_opening_fit(&list, px(0.)));
    assert!(state.fit_opening_turn(&list, px(0.)));
    let room = state.room.as_ref().unwrap().height;
    assert_eq!(room, px(200.));
    // Sub-pixel jitter within tolerance settles the opening fit and avoids redraw loops.
    draw_list(cx, &list, &[px(100.), px(40.), px(60.25) + room]);
    assert!(!state.fit_opening_turn(&list, px(0.)));
    assert!(!state.needs_opening_fit(&list, px(0.)));
    assert!(state.needs_opening_fit(&list, px(40.)));
    assert_eq!(list.bounds_for_item(1).unwrap().top(), px(0.));

    let older = ["older", "previous", "latest", "reply"].map(Arc::from);
    splice_chat_rows(&list, &short, &older);
    draw_list(cx, &list, &[px(400.), px(100.), px(40.), px(60.) + room]);
    assert_eq!(list.bounds_for_item(2).unwrap().top(), px(0.));

    // Once the answer grows past the viewport while following tail, opening room is released.
    state.rows = older.to_vec();
    list.remeasure_items(3..4);
    draw_list(cx, &list, &[px(400.), px(100.), px(40.), px(320.) + room]);
    assert!(state.fit_opening_turn(&list, px(0.)));
    assert!(state.room.is_none());

    // An opening turn already taller than the viewport releases its initial room on first fit.
    let tall_list = ListState::new(short.len(), ListAlignment::Top, px(1000.));
    tall_list.set_follow_mode(FollowMode::Tail);
    tall_list.scroll_to(ListOffset {
        item_ix: 1,
        offset_in_item: px(0.),
    });
    let mut tall = TranscriptScroll {
        rows: short.to_vec(),
        room: Some(TurnRoom {
            row: "latest".into(),
            height: px(300.),
            kind: RoomKind::Opening { fitted: None },
        }),
        ..TranscriptScroll::default()
    };
    draw_list(cx, &tall_list, &[px(100.), px(40.), px(320.) + px(300.)]);
    assert!(tall.fit_opening_turn(&tall_list, px(0.)));
    assert!(tall.room.is_none());
}

#[cfg(feature = "snapshot")]
#[gpui::test]
fn late_history_heights_preserve_the_readers_latest_position(cx: &mut gpui::TestAppContext) {
    let cx = cx.add_empty_window();
    let old = ["history", "a", "b", "c", "d", "working"].map(Arc::from);
    let new = ["history", "older", "a", "b", "c", "d", "answer"].map(Arc::from);
    let list = ListState::new(old.len(), ListAlignment::Top, px(1000.));
    list.set_follow_mode(FollowMode::Tail);
    list.scroll_to(ListOffset {
        item_ix: 2,
        offset_in_item: px(70.),
    });
    draw_list(cx, &list, &vec![px(400.); old.len()]);
    // A pending Markdown/image remeasure must not undo scrolling while history loads.
    list.remeasure_items(1..4);
    list.scroll_to(ListOffset {
        item_ix: 3,
        offset_in_item: px(95.),
    });
    splice_chat_rows(&list, &old, &new);
    let mut heights = vec![px(400.); new.len()];
    draw_list(cx, &list, &heights);
    let top = list.logical_scroll_top();
    assert_eq!(&*new[top.item_ix], "c");
    assert_eq!(top.offset_in_item, px(95.));
    let before = list.bounds_for_item(top.item_ix).unwrap().top();
    heights[1] = px(900.);
    heights[top.item_ix] = px(800.);
    list.remeasure_items(1..top.item_ix + 1);
    draw_list(cx, &list, &heights);
    assert_eq!(list.bounds_for_item(top.item_ix).unwrap().top(), before);
    assert_eq!(list.logical_scroll_top().offset_in_item, px(95.));
    assert!(!list.is_following_tail());
}

#[test]
fn incoming_output_does_not_consume_a_pending_history_restore() {
    let appended = ["history", "first", "new"].map(Arc::from);
    assert_eq!(history_destination(&appended, "first", 1), None);
    let prepended = ["history", "older", "first", "new"].map(Arc::from);
    assert_eq!(history_destination(&prepended, "first", 1), Some(2));
    let exhausted = ["first", "new"].map(Arc::from);
    assert_eq!(history_destination(&exhausted, "first", 1), Some(0));
}

#[cfg(feature = "snapshot")]
#[gpui::test]
fn detaching_to_normal_keeps_disclosure_opening_downwards(cx: &mut gpui::TestAppContext) {
    let cx = cx.add_empty_window();
    let list = ListState::new(6, ListAlignment::Top, px(1000.));
    list.set_follow_mode(FollowMode::Tail);
    let mut heights = vec![px(100.); 6];
    draw_list(cx, &list, &heights);
    assert!(list.is_following_tail());
    let header_top = list.bounds_for_item(4).unwrap().top();

    // Detach as a disclosure click does: frame 1 still has the pre-growth height (0 px spring start).
    list.set_follow_mode(FollowMode::Normal);
    draw_list(cx, &list, &heights);
    assert!(!list.is_following_tail());

    // Frame 2+: the disclosure grows; the header stays put and content pushes downwards.
    heights[4] = px(320.);
    list.remeasure_items(4..5);
    draw_list(cx, &list, &heights);
    assert!(!list.is_following_tail());
    assert_eq!(list.bounds_for_item(4).unwrap().top(), header_top);
}
