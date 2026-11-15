//! The seam with the session runtime (spec §6.2): `AccessSource` over the runtime's
//! `EngineAccess`, and what the worker may leave out.

use console_domain::{BlockId, ExecEnv};

use super::client::Client;
use super::{PublisherLimits, Rig, o, v};
use crate::publish::{AccessSource, DocumentSource, EngineSource};
use crate::session::EngineAccess;

fn session() -> Rig {
    let mut rig = Rig::new(30, 5, PublisherLimits::default());
    rig.feed(
        [v("W;/home/me"), v("P"), "> ".into(), v("I"), "ls -l\r\n".into(), v("X;ls -l")].concat(),
    );
    rig.feed("a line that wraps at thirty columns for sure\r\n".repeat(12));
    rig.feed([v("E;0"), o("A"), "$ ".into(), o("B"), "vim\r\n".into(), o("C")].concat());
    rig.feed("half a line");
    rig
}

#[test]
fn the_runtime_s_engine_access_gives_the_publisher_everything_but_the_line_count() {
    let mut rig = session();
    let ids: Vec<BlockId> = rig.engine.document().blocks().map(|entry| entry.envelope.id).collect();
    assert!(ids.len() >= 5);
    let env = ExecEnv::Wsl { distro: "Ubuntu".into() };
    for alt in [false, true] {
        if alt {
            rig.feed("\x1b[?1049h\x1b[Hfull screen");
        }
        // What the engine says, read directly.
        let mut direct = EngineSource::new(&mut rig.engine, &env);
        let facts: Vec<_> = ids.iter().map(|id| direct.block(*id).expect("the block")).collect();
        let rows: Vec<_> = ids.iter().map(|id| direct.rows(*id, 17, 1, 9)).collect();
        let counts: Vec<_> = ids.iter().map(|id| direct.row_count(*id, 17)).collect();
        let (cursor, screen) = (direct.cursor(), direct.alt_screen());
        let (size, sync) = (direct.pty_size(), direct.synchronized_update());
        assert_eq!(screen.is_some(), alt);
        assert!(facts.iter().any(|facts| facts.line_count > 0));

        // The same through what the runtime hands its sink.
        let access: &mut dyn EngineAccess = &mut rig.engine;
        let mut source = AccessSource::new(access, &env);
        assert_eq!(source.block_count(), ids.len());
        for (at, id) in ids.iter().enumerate() {
            assert_eq!(source.block_id_at(at), Some(*id));
            assert_eq!(source.position_of(*id), Some(at));
            assert_eq!(source.block_lifecycle(*id), Some(facts[at].lifecycle));
            let mut expected = facts[at].clone();
            // The one fact `EngineAccess` cannot give.
            expected.line_count = 0;
            assert_eq!(source.block(*id), Some(expected));
            assert_eq!(source.rows(*id, 17, 1, 9), rows[at]);
            assert_eq!(source.row_count(*id, 17), counts[at]);
        }
        assert_eq!(source.block_id_at(ids.len()), None);
        assert_eq!(source.position_of(BlockId::new()), None);
        assert_eq!(source.block(BlockId::new()), None);
        assert_eq!(source.cursor(), cursor);
        assert_eq!(source.alt_screen(), screen);
        assert_eq!((source.pty_size(), source.synchronized_update()), (size, sync));
    }
}

#[test]
fn a_session_published_through_the_runtime_s_seam_converges() {
    // As the runtime's worker does it: through `EngineAccess`, and without a call to the
    // publisher after an engine call that produced no event.
    let mut rig = session();
    rig.through_access = true;
    rig.skip_empty = true;
    let mut client = Client::new(1, rig.document(), 30);
    rig.settle(&mut [&mut client]);
    rig.assert_converged(&mut client);
    // Bytes that change modes, hide the cursor, or start a synchronized update: whether or
    // not the engine reports an event for them, the view ends with the engine's state.
    for bytes in
        ["\x1b[?25l", "\x1b[?2004h", "\x1b[5 q", "\x1b[?2026h", "more", "\x1b[?2026l", "\x1b[?25h"]
    {
        rig.feed(bytes);
        rig.settle(&mut [&mut client]);
    }
    rig.engine_tick();
    rig.settle(&mut [&mut client]);
    rig.assert_converged(&mut client);
    rig.feed(["\r\n".into(), o("D;0")].concat());
    rig.settle(&mut [&mut client]);
    rig.assert_converged(&mut client);
    assert_eq!(rig.publisher.stats().resyncs, 0);
}
