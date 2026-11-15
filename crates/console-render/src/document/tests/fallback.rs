//! `BlockInfo.fallback_text` (contract C-1.5, spec §8.2): plain text for a block whose kind
//! this build does not render. The model carries it beside the `BlockView`, within the
//! contract's bounds whatever the daemon sent.

use super::*;

/// A finished block `bid(n)` of a kind this build does not know, with a fallback text.
fn widget(n: u64, text: Option<&str>) -> pb::BlockInfo {
    pb::BlockInfo {
        kind: "vendor.widget".to_owned(),
        fallback_text: text.map(str::to_owned),
        ..info(n, 0)
    }
}

fn allowed(text: &str) -> bool {
    text.chars().all(|c| !c.is_control() || c == '\n' || c == '\t')
}

#[test]
fn the_fallback_text_comes_with_the_block_and_follows_the_wire() {
    let mut view = subscribed(0, vec![widget(1, Some("3 rows\n\tname\tsize")), info(2, 3)]);
    assert_eq!(view.fallback_text(bid(1)), Some("3 rows\n\tname\tsize"));
    assert_eq!(view.fallback_text(bid(2)), None, "a kind whose content is its rows");
    assert_eq!(view.fallback_text(bid(9)), None, "not a block");
    assert_eq!(view.block(bid(1)).unwrap().truncated, Truncated::default());

    // By a delta: opened with one, changed to another, changed to none (absent means none).
    view.apply_delta(&delta(1, vec![opened(widget(3, Some("a chart")), Some(2))])).unwrap();
    assert_eq!(view.fallback_text(bid(3)), Some("a chart"));
    let other = pb::BlockInfo { revision: 2, ..widget(3, Some("a chart of 4 series")) };
    view.apply_delta(&delta(2, vec![changed(other)])).unwrap();
    assert_eq!(view.fallback_text(bid(3)), Some("a chart of 4 series"));
    // The text can change while the revision stands, like the rest of the metadata.
    let same_revision = pb::BlockInfo { revision: 2, ..widget(3, Some("a chart of 5 series")) };
    view.apply_delta(&delta(3, vec![changed(same_revision)])).unwrap();
    assert_eq!(view.fallback_text(bid(3)), Some("a chart of 5 series"));
    let none = pb::BlockInfo { revision: 3, ..widget(3, None) };
    view.apply_delta(&delta(4, vec![changed(none)])).unwrap();
    assert_eq!(view.fallback_text(bid(3)), None);
    // Present and empty is not absent.
    let empty = pb::BlockInfo { revision: 4, ..widget(3, Some("")) };
    view.apply_delta(&delta(5, vec![changed(empty)])).unwrap();
    assert_eq!(view.fallback_text(bid(3)), Some(""));

    // A `rows` op does not touch it; a snapshot replaces it, in pages too.
    let grown =
        pb::BlockInfo { lifecycle: pb::BlockLifecycle::Active as i32, ..widget(4, Some("log")) };
    view.apply_delta(&delta(
        6,
        vec![opened(grown, Some(3)), rows_op(4, 2, 0, rows_of(4, 0..2), 2)],
    ))
    .unwrap();
    assert_eq!(view.fallback_text(bid(4)), Some("log"));
    view.apply_subscribe(&page(9, 0, 2, vec![widget(1, None)], true)).unwrap();
    assert_eq!(
        view.fallback_text(bid(1)),
        Some("3 rows\n\tname\tsize"),
        "not before the last page"
    );
    view.apply_subscribe(&page(9, 1, 2, vec![widget(4, Some("log, rotated"))], false)).unwrap();
    assert_eq!(view.fallback_text(bid(1)), None);
    assert_eq!(view.fallback_text(bid(4)), Some("log, rotated"));

    // The frame carries it for the blocks it shows; a block that is removed takes it along.
    view.set_default_chrome(|_, _| 10);
    let plan = view.frame(T0, 0);
    let texts: Vec<(BlockId, Option<&str>)> =
        plan.visible.iter().map(|shown| (shown.block.id, shown.fallback_text)).collect();
    assert_eq!(texts, vec![(bid(1), None), (bid(4), Some("log, rotated"))]);
    view.apply_delta(&delta(10, vec![removed(4)])).unwrap();
    assert_eq!(view.fallback_text(bid(4)), None);
    view.validate().unwrap();
}

#[test]
fn a_hostile_fallback_text_is_cut_and_cleaned() {
    // A megabyte, with every kind of control character in it, and a multi-byte character
    // across the 4,096-byte limit.
    let unit = "ok\u{0}\u{7}\u{1b}[31mred\u{9b}\r\n\t\u{7f}\u{85}é";
    let long = format!("{}{}", "é".repeat(2047), "漢").repeat(4) + &unit.repeat(50_000);
    assert!(long.len() > 1_000_000);
    let mut view = subscribed(0, vec![widget(1, Some(&long)), widget(2, Some(unit))]);

    let text = view.fallback_text(bid(1)).unwrap();
    assert!(text.len() <= MAX_FALLBACK_TEXT_BYTES, "{} bytes", text.len());
    // 2,047 two-byte characters, and the three-byte one does not fit whole: cut before it.
    assert_eq!(text, "é".repeat(2047));
    assert!(view.block(bid(1)).unwrap().truncated.fallback_text);
    assert!(view.block(bid(1)).unwrap().truncated.any());

    // Control characters are taken out, all but newline and tab; the rest is as sent.
    let text = view.fallback_text(bid(2)).unwrap();
    assert_eq!(text, "ok[31mred\n\té");
    assert!(allowed(text));
    assert!(view.block(bid(2)).unwrap().truncated.fallback_text);

    // By a delta as well, in the middle of a long text.
    let dirty = format!("{}\u{1b}{}", "a".repeat(4_000), "b".repeat(4_000));
    let block = pb::BlockInfo { revision: 2, ..widget(2, Some(&dirty)) };
    view.apply_delta(&delta(1, vec![changed(block)])).unwrap();
    let text = view.fallback_text(bid(2)).unwrap();
    assert_eq!(text.len(), MAX_FALLBACK_TEXT_BYTES - 1);
    assert!(allowed(text) && text.ends_with('b'));
    view.validate().unwrap();
}

#[test]
fn fallback_texts_are_part_of_the_strings_budget() {
    // Room for two texts of 4,096 bytes and a bit; ten blocks bring one each.
    let budget = 2 * MAX_FALLBACK_TEXT_BYTES + 200;
    let mut view = view_with(ViewLimits { block_string_bytes: budget, ..limits() });
    let text = "x".repeat(MAX_FALLBACK_TEXT_BYTES);
    let blocks: Vec<pb::BlockInfo> = (0..10).map(|n| widget(n, Some(&text))).collect();
    view.apply_subscribe(&page(0, 0, 10, blocks[..5].to_vec(), true)).unwrap();
    let fixed = size_of::<BlockView>() + 64;
    assert!(view.memory().pending_snapshot_bytes <= budget + 5 * fixed);
    view.apply_subscribe(&page(0, 1, 10, blocks[5..].to_vec(), false)).unwrap();

    let kept = (0..10).filter(|n| view.fallback_text(bid(*n)).is_some()).count();
    assert_eq!(kept, 2);
    for n in 0..10 {
        let block = view.block(bid(n)).unwrap();
        // A block that lost its text says so, and is still there.
        assert_eq!(block.truncated.fallback_text, view.fallback_text(bid(n)).is_none());
    }
    let strings = view.memory().block_string_bytes;
    assert!(strings <= budget + 10 * MAX_KIND_ID_BYTES, "{strings} bytes of strings");

    // A change is held to the budget too, and frees what it replaces.
    let short = pb::BlockInfo { revision: 2, ..widget(0, Some("short")) };
    view.apply_delta(&delta(1, vec![changed(short)])).unwrap();
    assert_eq!(view.fallback_text(bid(0)), Some("short"));
    let again = pb::BlockInfo { revision: 2, ..widget(9, Some(&text)) };
    view.apply_delta(&delta(2, vec![changed(again)])).unwrap();
    assert_eq!(view.fallback_text(bid(9)).map(str::len), Some(MAX_FALLBACK_TEXT_BYTES));
    assert!(view.memory().block_string_bytes <= budget + 10 * MAX_KIND_ID_BYTES);
    view.validate().unwrap();
}
