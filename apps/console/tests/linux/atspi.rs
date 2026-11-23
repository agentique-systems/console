//! A small AT-SPI client (spec §8.5: "AT-SPI on Linux … Orca"): the accessibility tree of an
//! application as a screen reader reads it, over the session's accessibility bus, with zbus's
//! blocking API.
//!
//! A reading of the whole tree is one `org.a11y.atspi.Cache.GetItems` call (name, role, states,
//! parent and index of every node) plus each node's `AccessibleId` (the element id Console
//! gives it, AccessKit's `author_id`), asked once per node and remembered. Text, extents and
//! actions are asked per node when a check needs them.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use anyhow::Context as _;
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

const REGISTRY: &str = "org.a11y.atspi.Registry";
const ROOT_PATH: &str = "/org/a11y/atspi/accessible/root";
const CACHE_PATH: &str = "/org/a11y/atspi/cache";
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

/// AT-SPI state numbers (`AtspiStateType`).
pub(crate) mod state {
    /// The object can be edited (a text field).
    pub(crate) const EDITABLE: u32 = 7;
    /// The object has the keyboard focus.
    pub(crate) const FOCUSED: u32 = 12;
    /// The object takes more than one line of text.
    pub(crate) const MULTI_LINE: u32 = 17;
}

/// An object reference: the application's bus name and the object's path.
type ObjectRef = (String, OwnedObjectPath);

/// One entry of `Cache.GetItems`: object, application, parent, index in the parent, child
/// count, interfaces, name, role, description, states.
type CacheItem =
    (ObjectRef, ObjectRef, ObjectRef, i32, i32, Vec<String>, String, u32, String, Vec<u32>);

/// A rectangle in window coordinates (AT-SPI `ATSPI_COORD_TYPE_WINDOW`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Rect {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

impl Rect {
    /// The right edge.
    pub(crate) fn right(&self) -> i32 {
        self.x + self.width
    }

    /// The bottom edge.
    pub(crate) fn bottom(&self) -> i32 {
        self.y + self.height
    }
}

impl std::fmt::Display for Rect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{},{} {}x{}", self.x, self.y, self.width, self.height)
    }
}

/// One accessible object of a reading.
#[derive(Debug, Clone)]
pub(crate) struct Node {
    /// Its object path in the application.
    pub(crate) path: String,
    /// Its parent's object path.
    pub(crate) parent: String,
    /// Its `AccessibleId`: the element id Console gave it (empty when it has none).
    pub(crate) id: String,
    /// Its accessible name.
    pub(crate) name: String,
    /// Its accessible description.
    pub(crate) description: String,
    /// Its AT-SPI role number.
    pub(crate) role: u32,
    /// Its AT-SPI states, as two words of bits.
    pub(crate) states: Vec<u32>,
    /// The interfaces it implements (`org.a11y.atspi.Text`, …).
    pub(crate) interfaces: Vec<String>,
}

impl Node {
    /// Whether the object is in AT-SPI state `state` ([`state`]).
    pub(crate) fn has(&self, state: u32) -> bool {
        let word = (state / 32) as usize;
        self.states.get(word).is_some_and(|bits| bits & (1 << (state % 32)) != 0)
    }

    /// Whether the object has the keyboard focus.
    pub(crate) fn focused(&self) -> bool {
        self.has(state::FOCUSED)
    }

    /// Whether the object implements the AT-SPI interface `name` (`Text`, `Action`, …).
    pub(crate) fn implements(&self, name: &str) -> bool {
        self.interfaces.iter().any(|iface| iface == &format!("org.a11y.atspi.{name}"))
    }
}

/// One reading of an application's tree, in document order.
pub(crate) struct Tree {
    /// Every object but the application, in document order.
    pub(crate) nodes: Vec<Node>,
    children: HashMap<String, Vec<usize>>,
}

impl Tree {
    /// The first object whose id is `id`.
    pub(crate) fn by_id(&self, id: &str) -> Option<&Node> {
        self.nodes.iter().find(|node| node.id == id)
    }

    /// Every object whose id satisfies `matches`, in document order.
    pub(crate) fn matching(&self, matches: impl Fn(&str) -> bool) -> Vec<&Node> {
        self.nodes.iter().filter(|node| matches(&node.id)).collect()
    }

    /// Every object below `root`, in document order.
    pub(crate) fn descendants(&self, root: &Node) -> Vec<&Node> {
        let mut out = Vec::new();
        self.collect(&root.path, &mut out);
        out
    }

    fn collect<'a>(&'a self, path: &str, out: &mut Vec<&'a Node>) {
        for &child in self.children.get(path).map(Vec::as_slice).unwrap_or_default() {
            let node = &self.nodes[child];
            out.push(node);
            self.collect(&node.path, out);
        }
    }

    /// The first object below `root` whose id is `id`.
    pub(crate) fn within(&self, root: &Node, id: &str) -> Option<&Node> {
        self.descendants(root).into_iter().find(|node| node.id == id)
    }

    /// Every object below `root` whose id satisfies `matches`.
    pub(crate) fn matching_within(
        &self,
        root: &Node,
        matches: impl Fn(&str) -> bool,
    ) -> Vec<&Node> {
        self.descendants(root).into_iter().filter(|node| matches(&node.id)).collect()
    }

    /// The object with the keyboard focus, if any.
    pub(crate) fn focused(&self) -> Option<&Node> {
        self.nodes.iter().find(|node| node.focused())
    }

    /// The part of the reading that is the window named `name` (an application with several
    /// windows has a frame for each, under its root): that frame and everything below it, in
    /// document order. `None` when there is no such window.
    pub(crate) fn window(&self, name: &str) -> Option<Tree> {
        let frame = self
            .nodes
            .iter()
            .find(|node| node.parent == ROOT_PATH && node.name == name)
            .or_else(|| self.nodes.iter().find(|node| node.name == name))?;
        let mut nodes = vec![frame.clone()];
        nodes.extend(self.descendants(frame).into_iter().cloned());
        let mut children: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, node) in nodes.iter().enumerate().skip(1) {
            children.entry(node.parent.clone()).or_default().push(index);
        }
        Some(Tree { nodes, children })
    }
}

/// The session's accessibility bus.
pub(crate) struct Atspi {
    bus: Connection,
    /// `AccessibleId` by application and object path: an object's id does not change.
    ids: RefCell<HashMap<(String, String), String>>,
}

impl Atspi {
    /// Connects to the accessibility bus of the session's D-Bus (`org.a11y.Bus.GetAddress`).
    pub(crate) fn connect() -> anyhow::Result<Atspi> {
        let session = Connection::session().context("the D-Bus session bus")?;
        let reply = session
            .call_method(
                Some("org.a11y.Bus"),
                "/org/a11y/bus",
                Some("org.a11y.Bus"),
                "GetAddress",
                &(),
            )
            .context("org.a11y.Bus.GetAddress")?;
        let address: String = reply.body().deserialize()?;
        let bus = zbus::blocking::connection::Builder::address(address.as_str())?
            .build()
            .with_context(|| format!("the accessibility bus at {address}"))?;
        Ok(Atspi { bus, ids: RefCell::new(HashMap::new()) })
    }

    /// The bus names of the applications in the registry, with their process IDs.
    pub(crate) fn applications(&self) -> Vec<(String, u32)> {
        let Ok(reply) =
            self.bus.call_method(Some(REGISTRY), ROOT_PATH, Some(ACCESSIBLE), "GetChildren", &())
        else {
            return Vec::new();
        };
        let Ok(children) = reply.body().deserialize::<Vec<ObjectRef>>() else {
            return Vec::new();
        };
        children
            .into_iter()
            .filter_map(|(bus, _)| {
                let reply = self
                    .bus
                    .call_method(
                        Some("org.freedesktop.DBus"),
                        "/org/freedesktop/DBus",
                        Some("org.freedesktop.DBus"),
                        "GetConnectionUnixProcessID",
                        &(bus.as_str(),),
                    )
                    .ok()?;
                let pid: u32 = reply.body().deserialize().ok()?;
                Some((bus, pid))
            })
            .collect()
    }

    /// The application of process `pid` on the bus, if it registered.
    pub(crate) fn application_of(&self, pid: u32) -> Option<String> {
        self.applications().into_iter().find(|(_, p)| *p == pid).map(|(bus, _)| bus)
    }

    /// A reading of `app`'s whole tree.
    pub(crate) fn tree(&self, app: &str) -> anyhow::Result<Tree> {
        let reply = self
            .bus
            .call_method(Some(app), CACHE_PATH, Some("org.a11y.atspi.Cache"), "GetItems", &())
            .context("Cache.GetItems")?;
        let items: Vec<CacheItem> = reply.body().deserialize().context("the cache items")?;
        let mut nodes = Vec::with_capacity(items.len());
        let mut order: HashMap<String, Vec<(i32, usize)>> = HashMap::new();
        for (object, _app, parent, index, _count, interfaces, name, role, description, states) in
            items
        {
            let path = object.1.as_str().to_owned();
            if path == ROOT_PATH {
                continue;
            }
            let id = self.accessible_id(app, &path);
            let parent = parent.1.as_str().to_owned();
            order.entry(parent.clone()).or_default().push((index, nodes.len()));
            nodes.push(Node { path, parent, id, name, description, role, states, interfaces });
        }
        let mut children: HashMap<String, Vec<usize>> = HashMap::new();
        for (parent, mut list) in order {
            list.sort_unstable();
            children.insert(parent, list.into_iter().map(|(_, index)| index).collect());
        }
        // Document order: depth first from the application's root.
        let unordered = Tree { nodes, children };
        let mut ordered = Vec::with_capacity(unordered.nodes.len());
        let mut stack: Vec<usize> = unordered
            .children
            .get(ROOT_PATH)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .rev()
            .collect();
        let mut seen = vec![false; unordered.nodes.len()];
        while let Some(index) = stack.pop() {
            if std::mem::replace(&mut seen[index], true) {
                continue;
            }
            ordered.push(index);
            let path = &unordered.nodes[index].path;
            if let Some(kids) = unordered.children.get(path) {
                stack.extend(kids.iter().rev());
            }
        }
        // Nodes not reached from the root (a parent outside the reading) keep their place last.
        ordered.extend((0..unordered.nodes.len()).filter(|index| !seen[*index]));
        let mut remap = vec![0; unordered.nodes.len()];
        for (new, old) in ordered.iter().enumerate() {
            remap[*old] = new;
        }
        let mut nodes: Vec<Option<Node>> = unordered.nodes.into_iter().map(Some).collect();
        let nodes: Vec<Node> = ordered.iter().filter_map(|old| nodes[*old].take()).collect();
        let children = unordered
            .children
            .into_iter()
            .map(|(parent, kids)| (parent, kids.into_iter().map(|old| remap[old]).collect()))
            .collect();
        Ok(Tree { nodes, children })
    }

    fn accessible_id(&self, app: &str, path: &str) -> String {
        let key = (app.to_owned(), path.to_owned());
        if let Some(id) = self.ids.borrow().get(&key) {
            return id.clone();
        }
        let id = self
            .property(app, path, ACCESSIBLE, "AccessibleId")
            .and_then(|value| String::try_from(value).ok());
        // An object that could not be asked (it went away) is asked again next time.
        if let Some(id) = &id {
            self.ids.borrow_mut().insert(key, id.clone());
        }
        id.unwrap_or_default()
    }

    fn property(&self, app: &str, path: &str, iface: &str, name: &str) -> Option<OwnedValue> {
        let reply =
            self.bus.call_method(Some(app), path, Some(PROPERTIES), "Get", &(iface, name)).ok()?;
        reply.body().deserialize::<OwnedValue>().ok()
    }

    /// The whole text of an object with the Text interface.
    pub(crate) fn text(&self, app: &str, path: &str) -> Option<String> {
        let reply = self
            .bus
            .call_method(Some(app), path, Some("org.a11y.atspi.Text"), "GetText", &(0i32, -1i32))
            .ok()?;
        reply.body().deserialize::<String>().ok()
    }

    /// The caret offset of an object with the Text interface, in characters.
    pub(crate) fn caret(&self, app: &str, path: &str) -> Option<i32> {
        self.property(app, path, "org.a11y.atspi.Text", "CaretOffset")
            .and_then(|value| i32::try_from(value).ok())
    }

    /// The first selection of an object with the Text interface: start and end offsets.
    pub(crate) fn selection(&self, app: &str, path: &str) -> Option<(i32, i32)> {
        let reply = self
            .bus
            .call_method(Some(app), path, Some("org.a11y.atspi.Text"), "GetSelection", &(0i32,))
            .ok()?;
        reply.body().deserialize::<(i32, i32)>().ok()
    }

    /// The object's rectangle in window coordinates.
    pub(crate) fn extents(&self, app: &str, path: &str) -> Option<Rect> {
        let reply = self
            .bus
            .call_method(Some(app), path, Some("org.a11y.atspi.Component"), "GetExtents", &(1u32,))
            .ok()?;
        let (x, y, width, height) = reply.body().deserialize::<(i32, i32, i32, i32)>().ok()?;
        Some(Rect { x, y, width, height })
    }

    /// Performs the object's action `index` (0: its default action, UI Automation's Invoke).
    pub(crate) fn do_action(&self, app: &str, path: &str, index: i32) -> Option<bool> {
        let reply = self
            .bus
            .call_method(Some(app), path, Some("org.a11y.atspi.Action"), "DoAction", &(index,))
            .ok()?;
        reply.body().deserialize::<bool>().ok()
    }

    /// Listens for `org.a11y.atspi.Event.Object` signals named `member` (for example
    /// `Announcement`) on a connection of its own; each arrives as `(sender, detail1, text)`:
    /// for an announcement, its politeness (1 polite, 2 assertive) and its message.
    pub(crate) fn listen(
        &self,
        member: &'static str,
    ) -> anyhow::Result<Receiver<(String, i32, String)>> {
        let session = Connection::session()?;
        let reply = session.call_method(
            Some("org.a11y.Bus"),
            "/org/a11y/bus",
            Some("org.a11y.Bus"),
            "GetAddress",
            &(),
        )?;
        let address: String = reply.body().deserialize()?;
        let bus = zbus::blocking::connection::Builder::address(address.as_str())?.build()?;
        let rule =
            format!("type='signal',interface='org.a11y.atspi.Event.Object',member='{member}'");
        bus.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "AddMatch",
            &(rule.as_str(),),
        )?;
        let (send, receive) = channel();
        std::thread::spawn(move || {
            for message in zbus::blocking::MessageIterator::from(&bus) {
                let Ok(message) = message else { continue };
                let header = message.header();
                if header.member().is_none_or(|m| m.as_str() != member) {
                    continue;
                }
                let sender = header.sender().map(|s| s.to_string()).unwrap_or_default();
                // (detail string, detail1, detail2, any data, properties)
                let detail = message
                    .body()
                    .deserialize::<(String, i32, i32, OwnedValue, HashMap<String, OwnedValue>)>()
                    .ok();
                let (level, text) = match detail {
                    Some((_, level, _, data, _)) => {
                        (level, String::try_from(data).unwrap_or_default())
                    }
                    None => (-1, String::new()),
                };
                if send.send((sender, level, text)).is_err() {
                    break;
                }
            }
        });
        // Let the match rule take effect before the caller acts.
        std::thread::sleep(Duration::from_millis(200));
        Ok(receive)
    }
}
