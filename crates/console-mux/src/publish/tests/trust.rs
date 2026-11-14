//! Verification withdrawn from the whole document (contract C-1.3, ADR-021 amendment).

use console_domain::{BlockKind, Trust};
use console_protocol::pb;
use console_protocol::pb::document_op::Op;

use super::client::{Client, assert_converged};
use super::{PublisherLimits, Rig, Stage, SubscriberId, deltas_for, op_names, ops, pages_for, v};

/// Three verified closed blocks and an open verified one.
fn verified_stage() -> (Stage, Vec<console_domain::BlockId>) {
    let mut stage = Stage::new(40, 8, PublisherLimits::default());
    let mut blocks = Vec::new();
    for n in 0..3 {
        let block = stage.source.seed(BlockKind::GenericOutput, &[&format!("output {n}")], true);
        stage.source.verify(block);
        blocks.push(block);
    }
    let open = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.verify(open);
    stage.source.print(open, &["running"]);
    blocks.push(open);
    stage.publish();
    (stage, blocks)
}

fn subscribe_raw(stage: &mut Stage, id: u64, last_seq: u64, tail: u32) -> SubscriberId {
    let id = SubscriberId(id);
    let request = stage.subscribe_request(last_seq, 40, tail);
    stage
        .publisher
        .subscribe(&mut stage.source, id, 1, &request, stage.now, &mut stage.out)
        .unwrap();
    id
}

fn trusts(page: &pb::DocumentSubscribeResponse) -> Vec<i32> {
    page.blocks.iter().map(|info| info.trust).collect()
}

#[test]
fn one_op_tells_every_subscriber_whatever_its_window_or_backlog() {
    let (mut stage, blocks) = verified_stage();
    let inside = subscribe_raw(&mut stage, 1, 0, 8);
    let outside = subscribe_raw(&mut stage, 2, 0, 0);
    let slow = subscribe_raw(&mut stage, 3, 0, 8);
    for id in [inside, outside, slow] {
        assert_eq!(trusts(pages_for(&stage.out, id)[0]), [pb::Trust::Verified as i32; 4]);
    }
    stage.out.clear();
    stage.publisher.set_backlog(slow, usize::MAX / 2);
    let seq = stage.publisher.seq();

    // In one engine call: output, then the verifier gives up, then more output.
    stage.source.print(blocks[3], &["before"]);
    stage.source.lose_verification();
    stage.source.print(blocks[3], &["after"]);
    stage.publish();
    for (id, expected) in [
        (inside, vec!["rows", "lost"]),
        // Not one `block_changed` per block: the three closed blocks are not named at all.
        (outside, vec!["changed", "lost"]),
        (slow, vec!["changed", "lost"]),
    ] {
        let sent: Vec<pb::DocumentDelta> =
            deltas_for(&stage.out, id).into_iter().cloned().collect();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].seq, seq + 1, "it gets a sequence number like any other change");
        assert_eq!(op_names(&sent), expected, "{id:?}");
        let lost: Vec<_> = ops(&sent[0])
            .into_iter()
            .filter_map(|op| match op {
                Op::VerificationLost(lost) => Some(lost.reason),
                _ => None,
            })
            .collect();
        assert_eq!(lost, [pb::VerificationLostReason::ConflictingHello as i32]);
        // What the same delta says about a block is already downgraded.
        for op in ops(&sent[0]) {
            if let Op::BlockChanged(info) = op {
                assert_eq!(info.trust, pb::Trust::Unverified as i32);
            }
        }
    }
    stage.out.clear();

    // A second event does not produce a second op.
    stage.source.lose_verification();
    stage.publish();
    assert!(stage.out.is_empty());

    // Someone who joins later sees unverified blocks only, and no op.
    let late = subscribe_raw(&mut stage, 4, 0, 8);
    assert_eq!(trusts(pages_for(&stage.out, late)[0]), [pb::Trust::Unverified as i32; 4]);
    assert!(deltas_for(&stage.out, late).is_empty());
    stage.out.clear();

    // Someone who resumes from before it gets it at its place in the replay.
    let resumed = subscribe_raw(&mut stage, 5, seq, 8);
    let replayed: Vec<pb::DocumentDelta> =
        deltas_for(&stage.out, resumed).into_iter().cloned().collect();
    assert_eq!(replayed.len(), 1);
    assert_eq!(replayed[0].seq, seq + 1);
    assert!(op_names(&replayed).contains(&"lost"), "{:?}", op_names(&replayed));
}

#[test]
fn nothing_is_published_as_verified_afterwards_even_if_the_source_has_not_relabelled() {
    let (mut stage, blocks) = verified_stage();
    let early = subscribe_raw(&mut stage, 1, 0, 0);
    stage.out.clear();
    // The event alone: the source's blocks still say `Verified`.
    stage.source.events.push(console_blocks::engine::EngineEvent {
        revision: 0,
        kind: console_blocks::engine::EventKind::VerificationLost {
            reason: console_blocks::engine::VerificationLoss::InvalidHello,
        },
    });
    stage.publish();
    assert_eq!(stage.source.get(blocks[0]).facts.trust, Trust::Verified);
    stage.out.clear();

    stage.source.print(blocks[3], &["more"]);
    stage.source.close(blocks[3]);
    let next = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.verify(next);
    stage.publish();
    for op in deltas_for(&stage.out, early).into_iter().flat_map(ops) {
        match op {
            Op::BlockChanged(info) => assert_eq!(info.trust, pb::Trust::Unverified as i32),
            Op::BlockOpened(opened) => {
                assert_eq!(
                    opened.block.as_ref().map(|b| b.trust),
                    Some(pb::Trust::Unverified as i32)
                );
            }
            _ => {}
        }
    }
    let late = subscribe_raw(&mut stage, 2, 0, 8);
    assert_eq!(trusts(pages_for(&stage.out, late)[0]), [pb::Trust::Unverified as i32; 5]);
}

#[test]
fn a_snapshot_under_way_and_a_relayout_under_way_do_not_carry_the_old_label() {
    let limits = PublisherLimits { snapshot_page_blocks: 2, ..PublisherLimits::default() };
    let mut stage = Stage::new(40, 8, limits);
    let long = "0123456789".repeat(10);
    let mut blocks = Vec::new();
    for _ in 0..30 {
        let block = stage.source.seed(BlockKind::GenericOutput, &[&long], true);
        stage.source.verify(block);
        blocks.push(block);
    }
    let open = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.verify(open);
    stage.publish();
    // One subscriber in the middle of its snapshot, one in the middle of a re-layout.
    let paging = subscribe_raw(&mut stage, 1, 0, 8);
    // Its queue is full for now, so that its pages wait.
    stage.publisher.set_backlog(paging, usize::MAX / 2);
    let mut relaid = Client::new(2, stage.document(), 50);
    relaid.frame(&mut stage.publisher, &mut stage.source, stage.now, &mut stage.out);
    while !relaid.view.is_live() {
        stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
        relaid.take(&mut stage.publisher, &mut stage.out);
        relaid.deliver(&mut stage.publisher, usize::MAX);
    }
    relaid.set_cols(20);
    relaid.frame(&mut stage.publisher, &mut stage.source, stage.now, &mut stage.out);
    let due = stage.publisher.next_deadline().expect("the debounce");
    stage.now = console_domain::Timestamp(due.0 + 1_000);
    stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
    assert!(stage.publisher.subscriber(relaid.id).expect("subscribed").sweep.is_some());
    stage.out.retain(|message| message.subscriber() == paging);
    let before = pages_for(&stage.out, paging).len();
    assert!(before < 15, "the snapshot is not finished");
    stage.out.clear();

    stage.source.lose_verification();
    stage.publish();
    stage.publisher.set_backlog(paging, 0);
    // From here on nothing says `Verified`, whoever it is for.
    relaid.take(&mut stage.publisher, &mut stage.out);
    for _ in 0..40 {
        stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
        for page in pages_for(&stage.out, paging) {
            assert!(trusts(page).iter().all(|trust| *trust == pb::Trust::Unverified as i32));
        }
        stage.out.retain(|message| message.subscriber() != paging);
        relaid.take(&mut stage.publisher, &mut stage.out);
    }
    for message in &relaid.queue {
        let pb::server_frame::Body::DocumentDelta(delta) = message.body() else { continue };
        for op in ops(delta) {
            if let Op::BlockChanged(info) = op {
                assert_eq!(info.trust, pb::Trust::Unverified as i32);
            }
        }
    }
}

#[test]
fn the_view_applies_the_op_and_never_has_to_correct_a_label_afterwards() {
    let (mut stage, blocks) = verified_stage();
    let mut client = Client::new(1, stage.document(), 40);
    stage.settle(&mut [&mut client]);
    assert_eq!(client.view.block(blocks[0]).map(|b| b.trust), Some(Trust::Verified));
    let pages = client.pages;

    // The event alone: the source's blocks still say `Verified`, as the engine's do today.
    stage.source.events.push(console_blocks::engine::EngineEvent {
        revision: 0,
        kind: console_blocks::engine::EventKind::VerificationLost {
            reason: console_blocks::engine::VerificationLoss::InvalidHello,
        },
    });
    stage.source.print(blocks[3], &["and on it goes"]);
    stage.run(&mut [&mut client]);
    // The view applies the op in place: no refusal, no snapshot.
    assert_eq!(client.pages, pages);
    assert!(client.view.verification_lost().is_some());
    assert_converged(&client, &mut stage.source, true);
    for position in 0..client.view.block_count() {
        assert_eq!(client.view.block_at(position).map(|b| b.trust), Some(Trust::Unverified));
    }
    // Whatever follows (changes, new blocks, a re-layout, a new connection with a replay or
    // a snapshot) says `Unverified`: the view never has to correct a label.
    stage.source.close(blocks[3]);
    let next = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.verify(next);
    stage.source.print(next, &["more"]);
    stage.run(&mut [&mut client]);
    client.set_cols(17);
    stage.settle(&mut [&mut client]);
    client.reconnect(&mut stage.publisher, 2);
    stage.settle(&mut [&mut client]);
    let mut late = Client::new(3, stage.document(), 40);
    stage.settle(&mut [&mut client, &mut late]);
    for client in [&client, &late] {
        assert_eq!(client.view.stats().trust_clamped, 0);
        assert_converged(client, &mut stage.source, true);
    }
}

#[test]
fn the_reason_of_the_engine_is_the_reason_on_the_wire() {
    let (mut stage, _blocks) = verified_stage();
    let id = subscribe_raw(&mut stage, 1, 0, 8);
    stage.out.clear();
    stage.source.events.push(console_blocks::engine::EngineEvent {
        revision: 0,
        kind: console_blocks::engine::EventKind::VerificationLost {
            reason: console_blocks::engine::VerificationLoss::InvalidHello,
        },
    });
    stage.publish();
    let reasons: Vec<i32> = deltas_for(&stage.out, id)
        .into_iter()
        .flat_map(ops)
        .filter_map(|op| match op {
            Op::VerificationLost(lost) => Some(lost.reason),
            _ => None,
        })
        .collect();
    assert_eq!(reasons, [pb::VerificationLostReason::InvalidHello as i32]);
}

#[test]
fn a_revoked_verifier_sends_no_op_and_withdraws_no_label() {
    let (mut stage, blocks) = verified_stage();
    let mut client = Client::new(1, stage.document(), 40);
    stage.settle(&mut [&mut client]);
    let raw = subscribe_raw(&mut stage, 2, 0, 0);
    stage.out.clear();

    // The shell exited and the authenticator is revoked: nothing that was verified is in
    // doubt.
    stage.source.revoke_verification();
    stage.source.print(blocks[3], &["last words"]);
    stage.source.close(blocks[3]);
    // Later blocks arrive unverified, as the engine labels them.
    let later = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.print(later, &["unverified output"]);
    stage.publish();
    let sent: Vec<pb::DocumentDelta> = deltas_for(&stage.out, raw).into_iter().cloned().collect();
    assert!(!op_names(&sent).contains(&"lost"), "{:?}", op_names(&sent));
    for op in sent.iter().flat_map(ops) {
        if let Op::BlockChanged(info) = op {
            assert_eq!(info.trust, pb::Trust::Verified as i32, "the label of a block stays");
        }
    }
    stage.settle(&mut [&mut client]);
    assert_eq!(client.view.verification_lost(), None);
    assert_converged(&client, &mut stage.source, false);
    for block in &blocks {
        assert_eq!(client.view.block(*block).map(|b| b.trust), Some(Trust::Verified));
        assert_eq!(stage.source.get(*block).facts.trust, Trust::Verified);
    }
    assert_eq!(client.view.block(later).map(|b| b.trust), Some(Trust::Unverified));
    // Someone who joins later sees the same labels.
    let late = subscribe_raw(&mut stage, 3, 0, 8);
    let page = pages_for(&stage.out, late)[0].clone();
    assert_eq!(trusts(&page)[..4], [pb::Trust::Verified as i32; 4]);
    assert_eq!(trusts(&page)[4], pb::Trust::Unverified as i32);
}

#[test]
fn the_real_engine_and_the_view_agree_after_a_conflict_and_after_a_revocation() {
    let cycle =
        [v("P"), "> ".into(), v("I"), "ls\r\n".into(), v("X;ls"), "a.txt\r\n".into(), v("E;0")]
            .concat();
    let verified = |client: &Client| {
        (0..client.view.block_count())
            .filter(|at| client.view.block_at(*at).map(|b| b.trust) == Some(Trust::Verified))
            .count()
    };
    for (poison, withdraws) in [("!", true), ("!;invalid", true), ("!;revoked", false)] {
        let mut rig = Rig::new(40, 6, PublisherLimits::default());
        let mut client = Client::new(1, rig.document(), 40);
        rig.feed(&cycle);
        rig.feed([v("P"), "> ".into()].concat());
        rig.settle(&mut [&mut client]);
        rig.assert_converged(&mut client);
        let before = verified(&client);
        assert!(before >= 3, "{before} verified blocks");

        rig.feed(v(poison));
        rig.feed("plain output afterwards\r\n");
        rig.settle(&mut [&mut client]);
        assert_eq!(rig.lost, withdraws, "{poison}");
        // The view holds what the engine's document says, label by label.
        rig.assert_converged(&mut client);
        assert_eq!(client.view.verification_lost().is_some(), withdraws, "{poison}");
        assert_eq!(verified(&client), if withdraws { 0 } else { before }, "{poison}");
        assert_eq!(client.view.stats().trust_clamped, 0);

        // A client that joins now, and one that comes back, hold the same.
        let mut late = Client::new(2, rig.document(), 31);
        client.reconnect(&mut rig.publisher, 3);
        rig.settle(&mut [&mut client, &mut late]);
        rig.assert_converged(&mut client);
        rig.assert_converged(&mut late);
        assert_eq!(verified(&late), if withdraws { 0 } else { before }, "{poison}");
        assert_eq!(late.view.stats().trust_clamped, 0);
    }
}
