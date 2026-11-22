//! What the driver asks the X server itself (x11rb, the pure-Rust connection): a window's
//! close request as a window manager sends it, the X selections (CLIPBOARD and PRIMARY, spec
//! §8.4) read and owned as another application would, copies of a part of the screen for
//! the typing probe of Scenario H, and keys pressed by key code (XTEST).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use x11rb::connection::Connection as _;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask,
    ImageFormat, PropMode, SelectionNotifyEvent, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{COPY_DEPTH_FROM_PARENT, CURRENT_TIME, NONE};

/// A connection to the desktop's X server.
pub(crate) struct X11 {
    conn: RustConnection,
    root: Window,
    /// A window of our own: the requestor of selection conversions.
    own: Window,
}

impl X11 {
    /// Connects to `$DISPLAY`.
    pub(crate) fn connect() -> anyhow::Result<X11> {
        let (conn, screen) = RustConnection::connect(None).context("the X server")?;
        let root = conn.setup().roots[screen].root;
        let own = conn.generate_id()?;
        conn.create_window(
            COPY_DEPTH_FROM_PARENT,
            own,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )?;
        conn.flush()?;
        Ok(X11 { conn, root, own })
    }

    fn atom(&self, name: &str) -> anyhow::Result<Atom> {
        Ok(self.conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
    }

    /// The first key code whose unmodified symbol is `keysym` in the server's keymap now.
    pub(crate) fn keycode(&self, keysym: u32) -> anyhow::Result<Option<u8>> {
        let setup = self.conn.setup();
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        let map = self.conn.get_keyboard_mapping(min, max - min + 1)?.reply()?;
        let per = usize::from(map.keysyms_per_keycode).max(1);
        let index = map.keysyms.chunks(per).position(|syms| syms.first() == Some(&keysym));
        Ok(index.and_then(|index| u8::try_from(index).ok()).map(|index| min + index))
    }

    /// Presses the keys of `keycodes` one after another, then releases them in reverse,
    /// through XTEST: exactly those keys. (`xdotool`, given a modifier key, also presses the
    /// first key of that modifier: `Control_R` comes with `Control_L`.)
    pub(crate) fn hold_keycodes(&self, keycodes: &[u8]) -> anyhow::Result<()> {
        let presses = keycodes.iter().map(|code| (true, *code));
        let releases = keycodes.iter().rev().map(|code| (false, *code));
        self.fake_keys(&presses.chain(releases).collect::<Vec<_>>())
    }

    /// Sends `events` (pressed or released, key code) through XTEST, in this order.
    pub(crate) fn fake_keys(&self, events: &[(bool, u8)]) -> anyhow::Result<()> {
        use x11rb::protocol::xproto::{KEY_PRESS_EVENT, KEY_RELEASE_EVENT};
        use x11rb::protocol::xtest::ConnectionExt as _;
        for (pressed, code) in events {
            let kind = if *pressed { KEY_PRESS_EVENT } else { KEY_RELEASE_EVENT };
            self.conn.xtest_fake_input(kind, *code, CURRENT_TIME, self.root, 0, 0, 0)?;
            self.conn.sync()?;
            std::thread::sleep(Duration::from_millis(40));
        }
        std::thread::sleep(Duration::from_millis(250));
        Ok(())
    }

    /// Asks `window` to close, as a window manager does when its close button is pressed
    /// (`WM_DELETE_WINDOW`): the application decides what closing means.
    pub(crate) fn close(&self, window: u32) -> anyhow::Result<()> {
        let protocols = self.atom("WM_PROTOCOLS")?;
        let delete = self.atom("WM_DELETE_WINDOW")?;
        let event = ClientMessageEvent::new(32, window, protocols, [delete, CURRENT_TIME, 0, 0, 0]);
        self.conn.send_event(false, window, EventMask::NO_EVENT, event)?;
        self.conn.flush()?;
        Ok(())
    }

    /// The text of the selection `name` (`CLIPBOARD` or `PRIMARY`) as another application
    /// reads it (`UTF8_STRING`); `None` when nobody owns it or the owner gave none in 3 s.
    pub(crate) fn selection(&self, name: &str) -> anyhow::Result<Option<String>> {
        let selection = self.atom(name)?;
        let utf8 = self.atom("UTF8_STRING")?;
        let property = self.atom("CK_SELECTION")?;
        if self.conn.get_selection_owner(selection)?.reply()?.owner == NONE {
            return Ok(None);
        }
        self.conn.convert_selection(self.own, selection, utf8, property, CURRENT_TIME)?;
        self.conn.flush()?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match self.conn.poll_for_event()? {
                Some(Event::SelectionNotify(notify)) if notify.selection == selection => {
                    if notify.property == NONE {
                        return Ok(None);
                    }
                    let reply = self
                        .conn
                        .get_property(true, self.own, property, AtomEnum::ANY, 0, u32::MAX / 4)?
                        .reply()?;
                    return Ok(Some(String::from_utf8_lossy(&reply.value).into_owned()));
                }
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        Ok(None)
    }

    /// The XIM servers registered on the display (the names in the root window's
    /// `XIM_SERVERS`, such as `@server=ibus`): an X client finds its input method there when it
    /// starts.
    pub(crate) fn xim_servers(&self) -> anyhow::Result<Vec<String>> {
        let property = self.atom("XIM_SERVERS")?;
        let reply =
            self.conn.get_property(false, self.root, property, AtomEnum::ATOM, 0, 1024)?.reply()?;
        let mut names = Vec::new();
        for atom in reply.value32().into_iter().flatten() {
            let name = self.conn.get_atom_name(atom)?.reply()?.name;
            names.push(String::from_utf8_lossy(&name).into_owned());
        }
        Ok(names)
    }

    /// A copy of a box of the screen, 4 bytes a pixel.
    pub(crate) fn grab(&self, x: i16, y: i16, width: u16, height: u16) -> anyhow::Result<Vec<u8>> {
        Ok(self
            .conn
            .get_image(ImageFormat::Z_PIXMAP, self.root, x, y, width, height, !0)?
            .reply()?
            .data)
    }
}

/// Pixels that differ between two copies of the same box.
pub(crate) fn differing(a: &[u8], b: &[u8]) -> usize {
    a.chunks(4).zip(b.chunks(4)).filter(|(p, q)| p[..3] != q[..3]).count()
}

/// The bounding box `(x0, y0, x1, y1)` of the pixels that differ, in a box `width` wide.
pub(crate) fn differing_box(
    a: &[u8],
    b: &[u8],
    width: usize,
) -> Option<(usize, usize, usize, usize)> {
    let mut found: Option<(usize, usize, usize, usize)> = None;
    for (index, (p, q)) in a.chunks(4).zip(b.chunks(4)).enumerate() {
        if p[..3] != q[..3] {
            let (x, y) = (index % width, index / width);
            found = Some(match found {
                None => (x, y, x, y),
                Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
            });
        }
    }
    found
}

/// Owns an X selection with a text, as another application that copied it does, until
/// dropped: answers `TARGETS`, `UTF8_STRING`, `STRING` and `TEXT` requests.
pub(crate) struct SelectionOwner {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl SelectionOwner {
    /// Takes the selection `name` with `text`.
    pub(crate) fn new(name: &str, text: &str) -> anyhow::Result<SelectionOwner> {
        let x = X11::connect()?;
        let selection = x.atom(name)?;
        let targets = x.atom("TARGETS")?;
        let utf8 = x.atom("UTF8_STRING")?;
        let text_atom = x.atom("TEXT")?;
        let string: Atom = AtomEnum::STRING.into();
        x.conn.set_selection_owner(x.own, selection, CURRENT_TIME)?;
        x.conn.flush()?;
        anyhow::ensure!(
            x.conn.get_selection_owner(selection)?.reply()?.owner == x.own,
            "the selection {name} could not be taken"
        );
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let bytes = text.as_bytes().to_vec();
        let thread = std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                let event = match x.conn.poll_for_event() {
                    Ok(Some(event)) => event,
                    Ok(None) => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => return,
                };
                let Event::SelectionRequest(request) = event else {
                    if let Event::SelectionClear(_) = event {
                        return;
                    }
                    continue;
                };
                let property =
                    if request.property == NONE { request.target } else { request.property };
                let answered = if request.target == targets {
                    let list = [targets, utf8, string, text_atom];
                    x.conn
                        .change_property32(
                            PropMode::REPLACE,
                            request.requestor,
                            property,
                            AtomEnum::ATOM,
                            &list,
                        )
                        .is_ok()
                } else if [utf8, string, text_atom].contains(&request.target) {
                    let kind = if request.target == text_atom { utf8 } else { request.target };
                    x.conn
                        .change_property8(
                            PropMode::REPLACE,
                            request.requestor,
                            property,
                            kind,
                            &bytes,
                        )
                        .is_ok()
                } else {
                    false
                };
                let notify = SelectionNotifyEvent {
                    response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
                    sequence: 0,
                    time: request.time,
                    requestor: request.requestor,
                    selection: request.selection,
                    target: request.target,
                    property: if answered { property } else { NONE },
                };
                let _ = x.conn.send_event(false, request.requestor, EventMask::NO_EVENT, notify);
                let _ = x.conn.flush();
            }
        });
        Ok(SelectionOwner { stop, thread: Some(thread) })
    }
}

impl Drop for SelectionOwner {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
