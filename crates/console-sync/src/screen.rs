//! The relay of one live run's screen (spec §6.5, §7.4 kind 3).
//!
//! The relay holds the latest state of the screen, built from the session host's updates, and
//! for each watching client only what changed since that client's last update: whether it
//! needs the whole screen, the changed row indexes, and whether the title or working directory
//! changed. A client's update is built when the client can take it, from the latest state, so a
//! slow client gets one coalesced update with the latest rows instead of every intermediate one
//! (spec §6.5). Memory is one screen, plus per client at most one screen's row indexes and the
//! parts of the one update it is receiving.
//!
//! A host update may come in several parts (`more`). Each part is applied to the state at once,
//! but no client update is built while an update is incomplete, so a client never sees a screen
//! the program never showed (spec §5.3: a client renders once the last part has arrived).
//!
//! The state exists only while somebody watches: before the host's first reset after a watch
//! began, the relay has no screen and ignores updates without `reset` (the host starts every
//! watch with a reset, host.md "`watch_screen`").

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use console_domain::ids::RunId;
use console_domain::screen::{Screen, ScreenError, ScreenUpdate};
use console_protocol::common::pb as common_pb;
use prost::Message;

/// What changed on a screen since a client's last update.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Changes {
    /// The whole screen is needed (a new watch, or the screen was reset).
    reset: bool,
    /// Changed rows, by index.
    rows: BTreeSet<u16>,
    /// The title changed.
    title: bool,
    /// The working directory changed.
    cwd: bool,
    /// Something changed: cursor, modes, alternate screen, or anything above.
    any: bool,
}

impl Changes {
    fn whole() -> Self {
        Changes { reset: true, any: true, ..Changes::default() }
    }

    fn merge(&mut self, other: &Changes) {
        if other.reset {
            *self = Changes::whole();
        } else if !self.reset {
            self.rows.extend(other.rows.iter().copied());
            self.title |= other.title;
            self.cwd |= other.cwd;
        }
        self.any |= other.any;
    }

    fn record(&mut self, update: &ScreenUpdate) {
        self.rows.extend(update.rows.iter().map(|(index, _)| *index));
        self.title |= update.title.is_some();
        self.cwd |= update.cwd.is_some();
        self.any = true;
    }
}

/// One watching client.
#[derive(Debug)]
struct Watcher {
    changes: Changes,
    /// The remaining parts of the update the client is receiving.
    parts: VecDeque<common_pb::ScreenUpdate>,
}

/// The relay of one run. See the module documentation.
#[derive(Debug)]
pub(crate) struct LiveScreen<C> {
    run: RunId,
    /// `None` until the host's first reset since the watch began.
    screen: Option<Screen>,
    /// A host update with further parts is being received.
    assembling: bool,
    /// What the parts of the host update being received changed.
    staged: Changes,
    watchers: BTreeMap<C, Watcher>,
    part_target: usize,
}

impl<C: Copy + Ord> LiveScreen<C> {
    /// A relay with no state and no watcher.
    pub(crate) fn new(run: RunId, part_target: usize) -> Self {
        Self {
            run,
            screen: None,
            assembling: false,
            staged: Changes::default(),
            watchers: BTreeMap::new(),
            part_target,
        }
    }

    /// The latest complete state, if the host has sent one.
    pub(crate) fn screen(&self) -> Option<&Screen> {
        self.screen.as_ref().filter(|_| !self.assembling)
    }

    /// The watching clients.
    pub(crate) fn watchers(&self) -> impl Iterator<Item = C> + '_ {
        self.watchers.keys().copied()
    }

    /// True when nobody watches.
    pub(crate) fn is_unwatched(&self) -> bool {
        self.watchers.is_empty()
    }

    /// `client` starts watching (again): its next update is the whole screen.
    pub(crate) fn watch(&mut self, client: C) {
        self.watchers.insert(client, Watcher { changes: Changes::whole(), parts: VecDeque::new() });
    }

    /// `client` stops watching; false when it did not watch.
    pub(crate) fn unwatch(&mut self, client: C) -> bool {
        self.watchers.remove(&client).is_some()
    }

    /// Applies one part of a host update. Returns true when the update is complete: the
    /// watchers then have something new.
    ///
    /// On error the screen is forgotten until the host's next reset, and every watcher will
    /// get the whole screen after it.
    pub(crate) fn apply(&mut self, update: &ScreenUpdate) -> Result<bool, ScreenError> {
        let applied = if update.reset {
            let mut fresh = Screen::new(update.size);
            fresh.apply(update).map(|()| {
                self.screen = Some(fresh);
                self.staged = Changes::whole();
            })
        } else if let Some(screen) = &mut self.screen {
            screen.apply(update).map(|()| self.staged.record(update))
        } else {
            // A change to a screen this relay never had: it waits for the reset.
            return Ok(false);
        };
        if let Err(error) = applied {
            self.screen = None;
            self.assembling = false;
            self.staged = Changes::default();
            for watcher in self.watchers.values_mut() {
                watcher.changes = Changes::whole();
            }
            return Err(error);
        }
        self.assembling = update.more;
        if update.more {
            return Ok(false);
        }
        let staged = std::mem::take(&mut self.staged);
        for watcher in self.watchers.values_mut() {
            watcher.changes.merge(&staged);
        }
        Ok(true)
    }

    /// The next part of a screen update for `client`, if it has one coming: the rest of the
    /// update it is receiving, or else a new update built from the latest complete state.
    pub(crate) fn pull(&mut self, client: C) -> Option<common_pb::ScreenUpdate> {
        let watcher = self.watchers.get_mut(&client)?;
        if let Some(part) = watcher.parts.pop_front() {
            return Some(part);
        }
        if self.assembling || !watcher.changes.any {
            return None;
        }
        let screen = self.screen.as_ref()?;
        let changes = std::mem::take(&mut watcher.changes);
        let update = if changes.reset {
            screen.reset_update(self.run)
        } else {
            ScreenUpdate {
                run: self.run,
                reset: false,
                size: screen.size(),
                alternate: screen.alternate(),
                cursor: screen.cursor(),
                modes: screen.modes(),
                title: changes.title.then(|| screen.title().to_owned()),
                cwd: if changes.cwd { screen.cwd().cloned() } else { None },
                rows: changes
                    .rows
                    .iter()
                    .filter_map(|&index| {
                        screen.rows().get(usize::from(index)).map(|row| (index, row.clone()))
                    })
                    .collect(),
                more: false,
            }
        };
        watcher.parts = parts(&update, self.part_target);
        watcher.parts.pop_front()
    }
}

/// The wire parts of one screen update, each about `target` bytes or less (spec §7.2), unless
/// a single row is larger. The first part carries `reset`, the title, and the working
/// directory; every part but the last has `more`.
pub(crate) fn parts(update: &ScreenUpdate, target: usize) -> VecDeque<common_pb::ScreenUpdate> {
    let whole = common_pb::ScreenUpdate::from(update);
    if whole.encoded_len() <= target {
        return VecDeque::from([whole]);
    }
    let mut template = whole.clone();
    template.rows.clear();
    let mut parts = VecDeque::new();
    let mut current = template.clone();
    let mut size = current.encoded_len();
    for row in whole.rows {
        let len = row.encoded_len();
        // The field's tag and the row's length prefix.
        let len = len + 1 + prost::length_delimiter_len(len);
        if size + len > target && !current.rows.is_empty() {
            parts.push_back(std::mem::replace(&mut current, template.clone()));
            current.reset = false;
            current.title = None;
            current.cwd = None;
            size = current.encoded_len();
        }
        size += len;
        current.rows.push(row);
    }
    parts.push_back(current);
    let last = parts.len() - 1;
    for (index, part) in parts.iter_mut().enumerate() {
        part.more = index < last;
    }
    parts
}

#[cfg(test)]
mod tests {
    use console_domain::env::EnvPath;
    use console_domain::kernel::TerminalSize;
    use console_domain::output::StyledText;
    use console_domain::screen::{Cursor, ScreenModes, ScreenRow};

    use super::*;

    fn size(cols: u16, rows: u16) -> TerminalSize {
        TerminalSize::new(cols, rows).unwrap()
    }

    fn row(text: &str) -> ScreenRow {
        ScreenRow { text: StyledText::plain(text).unwrap(), wrapped: false }
    }

    fn update(run: RunId, reset: bool, rows: &[(u16, &str)]) -> ScreenUpdate {
        ScreenUpdate {
            run,
            reset,
            size: size(80, 24),
            alternate: false,
            cursor: Cursor { visible: true, ..Cursor::default() },
            modes: ScreenModes::default(),
            title: None,
            cwd: None,
            rows: rows.iter().map(|(i, t)| (*i, row(t))).collect(),
            more: false,
        }
    }

    /// Applies every part `client` receives now to `screen`; returns how many updates were
    /// complete.
    fn receive(relay: &mut LiveScreen<u32>, client: u32, screen: &mut Option<Screen>) -> usize {
        let mut complete = 0;
        while let Some(part) = relay.pull(client) {
            let part = ScreenUpdate::try_from(part).unwrap();
            let target = screen.get_or_insert_with(|| Screen::new(part.size));
            target.apply(&part).unwrap();
            complete += usize::from(!part.more);
        }
        complete
    }

    #[test]
    fn a_watcher_gets_the_whole_screen_then_only_changed_rows() {
        let run = RunId::new();
        let mut relay = LiveScreen::new(run, 64 * 1024);
        relay.watch(1);
        assert!(relay.pull(1).is_none(), "no state before the host's reset");
        assert!(!relay.apply(&update(run, false, &[(0, "lost")])).unwrap());
        assert!(relay.apply(&update(run, true, &[(0, "$ top"), (5, "load")])).unwrap());
        let first = relay.pull(1).unwrap();
        assert!(first.reset);
        assert_eq!(first.rows.len(), 2);
        assert!(relay.pull(1).is_none());

        let mut next = update(run, false, &[(5, "load 2")]);
        next.title = Some("top".into());
        relay.apply(&next).unwrap();
        let second = relay.pull(1).unwrap();
        assert!(!second.reset);
        assert_eq!(second.rows.iter().map(|r| r.index).collect::<Vec<_>>(), [5]);
        assert_eq!(second.title.as_deref(), Some("top"));
    }

    #[test]
    fn a_slow_watcher_gets_one_update_with_the_latest_rows() {
        let run = RunId::new();
        let mut relay = LiveScreen::new(run, 64 * 1024);
        relay.watch(1);
        relay.watch(2);
        relay.apply(&update(run, true, &[])).unwrap();
        let mut fast = None;
        let mut slow = None;
        receive(&mut relay, 1, &mut fast);
        receive(&mut relay, 2, &mut slow);
        for i in 0..100u16 {
            relay.apply(&update(run, false, &[(i % 3, &format!("tick {i}"))])).unwrap();
            assert_eq!(receive(&mut relay, 1, &mut fast), 1);
        }
        let part = relay.pull(2).unwrap();
        assert_eq!(part.rows.len(), 3, "rows 0, 1, 2 coalesced");
        assert!(relay.pull(2).is_none());
        slow.as_mut().unwrap().apply(&ScreenUpdate::try_from(part).unwrap()).unwrap();
        assert_eq!(slow.as_ref(), relay.screen());
        assert_eq!(fast.as_ref(), relay.screen());
    }

    #[test]
    fn nothing_is_sent_while_a_host_update_is_incomplete() {
        let run = RunId::new();
        let mut relay = LiveScreen::new(run, 64 * 1024);
        relay.watch(1);
        relay.apply(&update(run, true, &[])).unwrap();
        let mut client = None;
        receive(&mut relay, 1, &mut client);
        let mut first = update(run, false, &[(0, "half")]);
        first.more = true;
        assert!(!relay.apply(&first).unwrap());
        assert!(relay.pull(1).is_none(), "the update is incomplete");
        assert!(relay.screen().is_none());
        assert!(relay.apply(&update(run, false, &[(1, "whole")])).unwrap());
        let part = relay.pull(1).unwrap();
        assert_eq!(part.rows.iter().map(|r| r.index).collect::<Vec<_>>(), [0, 1]);
    }

    #[test]
    fn a_large_update_is_sent_in_parts_that_rebuild_the_screen() {
        let run = RunId::new();
        let mut relay = LiveScreen::new(run, 1_500);
        relay.watch(1);
        let text = "x".repeat(78);
        let rows: Vec<(u16, &str)> = (0..24).map(|i| (i, text.as_str())).collect();
        let mut reset = update(run, true, &rows);
        reset.title = Some("vim".into());
        reset.cwd = Some(EnvPath::Wsl { distro: "Ubuntu".into(), path: "/home/u".into() });
        relay.apply(&reset).unwrap();
        let mut client = None;
        let mut parts = Vec::new();
        while let Some(part) = relay.pull(1) {
            parts.push(part.clone());
            let part = ScreenUpdate::try_from(part).unwrap();
            client.get_or_insert_with(|| Screen::new(part.size)).apply(&part).unwrap();
        }
        assert!(parts.len() > 1);
        assert!(parts[0].reset && parts[0].title.is_some() && parts[0].cwd.is_some());
        for part in &parts[1..] {
            assert!(!part.reset && part.title.is_none() && part.cwd.is_none());
        }
        let last = parts.len() - 1;
        assert!(parts.iter().enumerate().all(|(i, p)| p.more == (i < last)));
        assert!(parts.iter().all(|p| p.encoded_len() <= 1_500));
        assert_eq!(client.as_ref(), relay.screen());
    }

    #[test]
    fn a_reset_supersedes_pending_rows_and_an_invalid_update_forgets_the_screen() {
        let run = RunId::new();
        let mut relay = LiveScreen::new(run, 64 * 1024);
        relay.watch(1);
        relay.apply(&update(run, true, &[(0, "a")])).unwrap();
        relay.apply(&update(run, false, &[(1, "b")])).unwrap();
        let mut bigger = update(run, true, &[(30, "c")]);
        bigger.size = size(100, 40);
        relay.apply(&bigger).unwrap();
        let part = relay.pull(1).unwrap();
        assert!(part.reset);
        assert_eq!(part.rows.iter().map(|r| r.index).collect::<Vec<_>>(), [30]);

        let mut bad = update(run, false, &[(99, "out of range")]);
        bad.size = size(100, 40);
        assert_eq!(relay.apply(&bad), Err(ScreenError::RowOutOfRange(99)));
        assert!(relay.screen().is_none());
        assert!(relay.pull(1).is_none());
        relay.apply(&update(run, true, &[])).unwrap();
        assert!(relay.pull(1).unwrap().reset);
    }

    #[test]
    fn rewatching_starts_over_with_the_whole_screen() {
        let run = RunId::new();
        let mut relay = LiveScreen::new(run, 64 * 1024);
        relay.watch(1);
        relay.apply(&update(run, true, &[(0, "a")])).unwrap();
        relay.pull(1).unwrap();
        relay.watch(1);
        assert!(relay.pull(1).unwrap().reset);
        assert!(relay.unwatch(1));
        assert!(!relay.unwatch(1));
        assert!(relay.is_unwatched());
    }
}
