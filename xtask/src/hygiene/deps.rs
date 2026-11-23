//! Rule 7: the dependency direction of spec §12, checked on the resolved crate graph from
//! `cargo metadata` ("enforced in CI … a crate-graph check").

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;

use anyhow::Context;
use serde_json::Value;

use super::{Rule, Violation};

/// What a rule forbids its subjects to depend on, directly or transitively.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Forbid {
    /// A crate with exactly this name.
    Crate(&'static str),
    /// Every crate whose name starts with this prefix.
    Prefix(&'static str),
    /// Every workspace member except the named ones.
    WorkspaceExcept(&'static [&'static str]),
}

/// Whether a rule also looks at the subject's own dev-dependencies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DevDeps {
    /// The subject's dev-dependencies count: its tests must respect the rule too. A crate
    /// whose tests pull in GPUI or an I/O runtime is no longer cheap or headless to test.
    Count,
    /// Only what is linked into the crate counts. Tests may use the forbidden crates.
    Ignore,
}

/// Which workspace members a rule applies to.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Subjects {
    /// Exactly these packages. Packages that do not exist yet are skipped.
    Named(&'static [&'static str]),
    /// Every workspace member except these.
    AllExcept(&'static [&'static str]),
}

impl Subjects {
    fn contains(self, node: &Node) -> bool {
        if !node.workspace_member {
            return false;
        }
        let name = normalized(&node.name);
        match self {
            Subjects::Named(names) => names.iter().any(|n| normalized(n) == name),
            Subjects::AllExcept(names) => !names.iter().any(|n| normalized(n) == name),
        }
    }
}

/// How far a rule looks along the dependency edges.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reach {
    /// Direct and transitive dependencies.
    Transitive,
    /// Only the subject's own dependency declarations: for rules about who may name a library,
    /// not about what the library's users pull in.
    Direct,
}

/// One row of the dependency-direction table.
pub(crate) struct DepRule {
    /// The workspace members the rule applies to.
    pub subjects: Subjects,
    /// Whether only direct dependencies are checked.
    pub reach: Reach,
    /// What the subjects must not reach.
    pub forbidden: &'static [Forbid],
    /// Whether the subject's dev-dependencies are followed.
    pub dev_deps: DevDeps,
    /// The reason, quoted in the violation.
    pub why: &'static str,
}

/// Every GPUI crate of the pinned Zed revision starts with this (`gpui`, `gpui_platform`,
/// `gpui_windows`, …; ADR-016).
const GPUI: Forbid = Forbid::Prefix("gpui");

/// The dependency direction of spec §12 as a table. Crate names compare with `-` and `_`
/// treated as equal. Optional dependencies count: the graph is resolved with `--all-features`.
///
/// Dev-dependencies: only the subject's own can matter (cargo never builds the
/// dev-dependencies of a dependency). The "no GPUI" and "no I/O runtime" rules count them;
/// the GUI rule ignores them, because the GUI may be tested against real daemon-side crates
/// without linking them. No crate needs an exception today; if one does, give it its own row
/// with [`DevDeps::Ignore`] and say why in `why`.
pub(crate) const RULES: &[DepRule] = &[
    DepRule {
        subjects: Subjects::Named(&["console-domain", "console-protocol"]),
        reach: Reach::Transitive,
        forbidden: &[
            GPUI,
            Forbid::Crate("tokio"),
            Forbid::Crate("mio"),
            Forbid::Crate("smol"),
            Forbid::Crate("async-std"),
            Forbid::Crate("async-io"),
            Forbid::Crate("socket2"),
            Forbid::Crate("rusqlite"),
            Forbid::WorkspaceExcept(&["console-domain"]),
        ],
        dev_deps: DevDeps::Count,
        why: "domain and protocol crates have no GPUI, no I/O dependency, and no workspace crate above them (spec §14.2)",
    },
    DepRule {
        subjects: Subjects::Named(&[
            "console-platform",
            "console-pty",
            "console-wsl",
            "console-terminal",
            "console-store",
            "console-kernel",
            "console-session",
            "console-client",
            "consoled",
            "console-wsl-agent",
        ]),
        reach: Reach::Transitive,
        forbidden: &[GPUI],
        dev_deps: DevDeps::Count,
        why: "daemon-side crates never depend on GPUI",
    },
    DepRule {
        // Pure crates: the text and document models, tested without a window, a daemon, or a
        // runtime. `console-ui` may depend on them (spec §14.2: only `console-ui` and the app
        // depend on GPUI).
        subjects: Subjects::Named(&["console-text", "console-document-view"]),
        reach: Reach::Transitive,
        forbidden: &[GPUI, Forbid::Crate("tokio")],
        dev_deps: DevDeps::Count,
        why: "pure crates have no GPUI and no I/O runtime",
    },
    DepRule {
        // The command-line program runs where no display libraries are: in any terminal and
        // inside a WSL2 distribution (spec §9.2, §13.3; ADR-117). Its tests start the window as
        // a program and link no GPUI either.
        subjects: Subjects::Named(&["console"]),
        reach: Reach::Transitive,
        forbidden: &[GPUI, Forbid::Crate("console-ui")],
        dev_deps: DevDeps::Count,
        why: "the CLI has no GPUI on any platform, so it runs without display libraries, inside WSL2 too (spec §9.2, §13.3; ADR-117)",
    },
    DepRule {
        subjects: Subjects::Named(&[
            "console-ui",
            "console-document-view",
            "console-gui",
            "console",
        ]),
        reach: Reach::Transitive,
        forbidden: &[
            Forbid::Crate("console-pty"),
            Forbid::Crate("console-terminal"),
            Forbid::Crate("console-store"),
            Forbid::Crate("console-session"),
            Forbid::Crate("console-kernel"),
            Forbid::Crate("vte"),
            Forbid::Prefix("ghostty-vt"),
            Forbid::Prefix("libghostty-vt"),
        ],
        dev_deps: DevDeps::Ignore,
        why: "GUI crates never touch PTYs, the store, sessions, kernels, or VT-library internals (spec §14.2)",
    },
    DepRule {
        subjects: Subjects::Named(&["consoled"]),
        reach: Reach::Transitive,
        forbidden: &[
            Forbid::Crate("console-terminal"),
            Forbid::Crate("console-pty"),
            Forbid::Crate("console-session"),
            Forbid::Crate("console-kernel"),
        ],
        dev_deps: DevDeps::Count,
        why: "the daemon never parses terminal output and never owns a PTY, a session, or a kernel (spec §14.2, §5)",
    },
    DepRule {
        // `console-terminal` is the only crate that names the emulator library (§5.7). Crates
        // that depend on `console-terminal` do not name it, so only direct edges count.
        subjects: Subjects::AllExcept(&["console-terminal"]),
        reach: Reach::Direct,
        forbidden: &[
            Forbid::Crate("vte"),
            Forbid::Prefix("ghostty-vt"),
            Forbid::Prefix("libghostty-vt"),
        ],
        dev_deps: DevDeps::Count,
        why: "only console-terminal may depend on the emulator libraries (spec §5.7, §14.2)",
    },
    DepRule {
        // Markdown is parsed in one crate, with one parser: the GUI's renderer serves Markdown
        // cells and Markdown output items alike, and its rules (no raw HTML, no images, links
        // only on a click; spec §12.2) hold everywhere Markdown is shown.
        subjects: Subjects::AllExcept(&["console-ui"]),
        reach: Reach::Direct,
        forbidden: &[Forbid::Crate("pulldown-cmark")],
        dev_deps: DevDeps::Count,
        why: "only console-ui parses Markdown (spec §3.7, §12.2; M3 plan addition 8)",
    },
    DepRule {
        // The CROP library is pure (spec §14.2; M3 plan decision 8): the session host, the
        // daemon, `console show`, and the GUI's rich views (`console-ui` → `console-crop`) use
        // one set of readers and limits, and the GUI takes nothing of the daemon's side with it.
        subjects: Subjects::Named(&["console-crop"]),
        reach: Reach::Transitive,
        forbidden: &[
            GPUI,
            Forbid::Crate("tokio"),
            Forbid::Crate("mio"),
            Forbid::Crate("smol"),
            Forbid::Crate("async-std"),
            Forbid::Crate("async-io"),
            Forbid::Crate("socket2"),
            Forbid::Crate("rusqlite"),
            Forbid::WorkspaceExcept(&["console-domain"]),
        ],
        dev_deps: DevDeps::Count,
        why: "console-crop is pure: no GPUI, no I/O, nothing of the workspace but the domain (spec §14.2; M3 plan decision 8)",
    },
];

/// One package of the resolved graph.
#[derive(Debug, Default)]
struct Node {
    name: String,
    workspace_member: bool,
    /// Repository-relative path of the manifest (workspace members only).
    manifest: String,
    /// Dependencies on every platform and with every feature enabled.
    deps: Vec<Edge>,
}

/// One dependency edge.
#[derive(Debug)]
struct Edge {
    /// Package id of the dependency.
    to: String,
    /// True when the edge exists only as a dev-dependency (not normal, not build).
    dev_only: bool,
}

/// The resolved package graph, keyed by cargo package id.
#[derive(Debug, Default)]
pub(crate) struct Graph {
    nodes: BTreeMap<String, Node>,
}

impl Graph {
    /// Builds the graph from `cargo metadata --format-version 1` output. Manifest paths are
    /// made relative to the `workspace_root` that the metadata reports.
    pub(crate) fn from_metadata(metadata: &Value) -> anyhow::Result<Self> {
        let mut graph = Graph::default();
        let root =
            metadata["workspace_root"].as_str().context("cargo metadata: no `workspace_root`")?;
        let root = Path::new(root);
        let packages =
            metadata["packages"].as_array().context("cargo metadata: no `packages` array")?;
        for package in packages {
            let id = package["id"].as_str().context("cargo metadata: package without `id`")?;
            let name =
                package["name"].as_str().context("cargo metadata: package without `name`")?;
            let manifest = package["manifest_path"].as_str().unwrap_or_default();
            let manifest = Path::new(manifest).strip_prefix(root).map_or_else(
                |_| manifest.to_string(),
                |relative| relative.to_string_lossy().replace('\\', "/"),
            );
            let node = Node { name: name.to_string(), manifest, ..Node::default() };
            graph.nodes.insert(id.to_string(), node);
        }
        let members = metadata["workspace_members"]
            .as_array()
            .context("cargo metadata: no `workspace_members` array")?;
        for id in members.iter().filter_map(Value::as_str) {
            if let Some(node) = graph.nodes.get_mut(id) {
                node.workspace_member = true;
            }
        }
        let resolved = metadata["resolve"]["nodes"]
            .as_array()
            .context("cargo metadata: no `resolve.nodes` array")?;
        for entry in resolved {
            let id = entry["id"].as_str().context("cargo metadata: resolve node without `id`")?;
            let deps =
                entry["deps"].as_array().context("cargo metadata: resolve node without `deps`")?;
            let edges: Vec<Edge> = deps
                .iter()
                .filter_map(|dep| {
                    let to = dep["pkg"].as_str()?.to_string();
                    Some(Edge { to, dev_only: is_dev_only(dep) })
                })
                .collect();
            if let Some(node) = graph.nodes.get_mut(id) {
                node.deps = edges;
            }
        }
        Ok(graph)
    }

    /// Test helper: builds a graph from `(name, [dependency names])` rows. A package is a
    /// workspace member when it is listed in `members`. A dependency written as `dev:name`
    /// is a dev-dependency.
    #[cfg(test)]
    fn from_edges(members: &[&str], edges: &[(&str, &[&str])]) -> Self {
        let mut graph = Graph::default();
        for (name, deps) in edges {
            let deps: Vec<(&str, bool)> = deps
                .iter()
                .map(|dep| dep.strip_prefix("dev:").map_or((*dep, false), |d| (d, true)))
                .collect();
            for package in std::iter::once(*name).chain(deps.iter().map(|(dep, _)| *dep)) {
                graph.nodes.entry(package.to_string()).or_insert_with(|| Node {
                    name: package.to_string(),
                    workspace_member: members.contains(&package),
                    manifest: format!("crates/{package}/Cargo.toml"),
                    deps: Vec::new(),
                });
            }
            if let Some(node) = graph.nodes.get_mut(*name) {
                node.deps.extend(
                    deps.iter().map(|&(dep, dev_only)| Edge { to: dep.to_string(), dev_only }),
                );
            }
        }
        graph
    }

    /// Shortest dependency path (package ids, subject first) from `start` to each reachable
    /// package, found breadth-first. Dev-dependency edges are followed only out of `start`
    /// itself, and only when `dev_deps` is [`DevDeps::Count`]: cargo never builds the
    /// dev-dependencies of a dependency.
    fn paths_from(&self, start: &str, dev_deps: DevDeps) -> BTreeMap<&str, Vec<&str>> {
        let mut parent: BTreeMap<&str, &str> = BTreeMap::new();
        let mut queue = VecDeque::new();
        if let Some((id, _)) = self.nodes.get_key_value(start) {
            queue.push_back(id.as_str());
        }
        while let Some(id) = queue.pop_front() {
            let Some(node) = self.nodes.get(id) else { continue };
            let follow_dev = id == start && dev_deps == DevDeps::Count;
            for edge in node.deps.iter().filter(|edge| follow_dev || !edge.dev_only) {
                let dep = edge.to.as_str();
                if dep != start && !parent.contains_key(dep) && self.nodes.contains_key(dep) {
                    parent.insert(dep, id);
                    queue.push_back(dep);
                }
            }
        }
        parent
            .keys()
            .map(|&target| {
                let mut path = vec![target];
                let mut at = target;
                while let Some(&up) = parent.get(at) {
                    path.push(up);
                    at = up;
                }
                path.reverse();
                (target, path)
            })
            .collect()
    }
}

/// True when a `resolve.nodes[].deps[]` entry is only a dev-dependency.
fn is_dev_only(dep: &Value) -> bool {
    dep["dep_kinds"].as_array().is_some_and(|kinds| {
        !kinds.is_empty() && kinds.iter().all(|kind| kind["kind"].as_str() == Some("dev"))
    })
}

/// Crate names compare with `-` and `_` treated as equal, as cargo does.
fn normalized(name: &str) -> String {
    name.replace('-', "_")
}

impl Forbid {
    fn matches(self, node: &Node) -> bool {
        let name = normalized(&node.name);
        match self {
            Forbid::Crate(exact) => name == normalized(exact),
            Forbid::Prefix(prefix) => name.starts_with(&normalized(prefix)),
            Forbid::WorkspaceExcept(allowed) => {
                node.workspace_member && !allowed.iter().any(|a| normalized(a) == name)
            }
        }
    }
}

/// Applies `rules` to the graph. `manifest_text` returns the text of a manifest by its
/// repository-relative path; it is used only to point the violation at the right line.
pub(crate) fn check(
    graph: &Graph,
    rules: &[DepRule],
    manifest_text: &dyn Fn(&str) -> Option<String>,
) -> Vec<Violation> {
    let mut found = Vec::new();
    for rule in rules {
        for (subject_id, subject_node) in
            graph.nodes.iter().filter(|(_, node)| rule.subjects.contains(node))
        {
            for path in graph.paths_from(subject_id, rule.dev_deps).values() {
                if rule.reach == Reach::Direct && path.len() != 2 {
                    continue;
                }
                let names: Vec<&str> = path
                    .iter()
                    .filter_map(|id| graph.nodes.get(*id))
                    .map(|node| node.name.as_str())
                    .collect();
                let Some(target) = path.last().and_then(|id| graph.nodes.get(*id)) else {
                    continue;
                };
                if !rule.forbidden.iter().any(|forbid| forbid.matches(target)) {
                    continue;
                }
                let line = names
                    .get(1)
                    .and_then(|first_hop| {
                        manifest_text(&subject_node.manifest)
                            .and_then(|text| dependency_line(&text, first_hop))
                    })
                    .unwrap_or(1);
                // Say so when the path starts with a dev-dependency: the fix is in
                // `[dev-dependencies]`, not in `[dependencies]`.
                let via_dev = path.get(1).is_some_and(|first_hop| {
                    subject_node.deps.iter().any(|edge| edge.dev_only && edge.to == *first_hop)
                });
                let detail = format!(
                    "{} must not depend on {} ({}{}): {}",
                    subject_node.name,
                    target.name,
                    names.join(" -> "),
                    if via_dev { ", a dev-dependency" } else { "" },
                    rule.why
                );
                found.push(Violation::error(
                    Rule::DepDirection,
                    &subject_node.manifest,
                    line,
                    detail,
                ));
            }
        }
    }
    found
}

/// The 1-based line of a manifest on which the dependency `name` is declared, if it can be
/// found (`name = …`, `name.workspace = true`, or `[dependencies.name]`).
fn dependency_line(manifest: &str, name: &str) -> Option<usize> {
    let wanted = normalized(name);
    manifest
        .lines()
        .position(|line| {
            let line = line.trim();
            // `[dependencies.name]` declares `name`; any other line is `name = …` or `name.key = …`.
            let key = if line.starts_with('[') {
                line.trim_end_matches(']').rsplit('.').next().unwrap_or_default()
            } else {
                line
            };
            let key: String = key
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                .collect();
            !key.is_empty() && normalized(&key) == wanted
        })
        .map(|index| index + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(graph: &Graph) -> Vec<String> {
        check(graph, RULES, &|_| None).iter().map(ToString::to_string).collect()
    }

    const MEMBERS: &[&str] = &[
        "console-domain",
        "console-protocol",
        "console-platform",
        "console-pty",
        "console-terminal",
        "console-store",
        "console-client",
        "console-ui",
        "console",
        "consoled",
        "console-document-view",
        "console-text",
        "console-kernel",
        "console-session",
        "benchmarks",
        "console-gui",
    ];

    /// The intended shape of the workspace (spec §12).
    fn healthy() -> Vec<(&'static str, &'static [&'static str])> {
        vec![
            ("console-domain", &["uuid", "thiserror"]),
            ("console-protocol", &["console-domain", "prost", "bytes"]),
            ("console-platform", &["console-protocol", "tokio", "windows"]),
            ("console-pty", &["console-domain", "windows", "rustix"]),
            ("console-terminal", &["console-domain", "libghostty-vt-sys"]),
            ("libghostty-vt-sys", &[]),
            ("console-store", &["console-domain", "rusqlite"]),
            ("console-client", &["console-domain", "console-protocol", "console-platform"]),
            ("consoled", &["console-platform", "console-protocol", "console-store", "tokio"]),
            (
                "console-ui",
                &[
                    "console-protocol",
                    "console-client",
                    "console-text",
                    "console-document-view",
                    "gpui",
                    "gpui_platform",
                ],
            ),
            ("gpui", &["gpui_macros", "smol"]),
            ("console", &["console-client"]),
            ("console-text", &["console-domain", "unicode-width"]),
            (
                "console-document-view",
                &["console-domain", "console-protocol", "console-text", "thiserror"],
            ),
            ("console-kernel", &["console-domain", "thiserror"]),
            (
                "console-session",
                &["console-domain", "console-pty", "console-terminal", "console-kernel"],
            ),
            ("benchmarks", &["console-terminal", "console-document-view"]),
            ("console-gui", &["console-ui", "console-client", "gpui"]),
        ]
    }

    #[test]
    fn the_intended_workspace_shape_passes() {
        assert_eq!(run(&Graph::from_edges(MEMBERS, &healthy())), Vec::<String>::new());
    }

    #[test]
    fn domain_must_not_depend_on_tokio_even_transitively() {
        let mut edges = healthy();
        edges[0] = ("console-domain", &["uuid", "some-helper"]);
        edges.push(("some-helper", &["tokio"]));
        let found = run(&Graph::from_edges(MEMBERS, &edges));
        // The pure crates above console-domain are affected as well.
        let expected = "console-document-view must not depend on tokio (console-document-view -> console-domain";
        assert!(found.iter().any(|v| v.contains(expected)), "missing {expected:?} in {found:#?}");
        // console-protocol depends on console-domain, so it reaches tokio as well.
        let contract: Vec<&String> =
            found.iter().filter(|v| v.contains("domain and protocol crates")).collect();
        assert_eq!(
            contract,
            [
                "crates/console-domain/Cargo.toml:1: dep-direction: console-domain must not depend on tokio \
                 (console-domain -> some-helper -> tokio): domain and protocol crates have no GPUI, no I/O \
                 dependency, and no workspace crate above them (spec §14.2)",
                "crates/console-protocol/Cargo.toml:1: dep-direction: console-protocol must not depend on tokio \
                 (console-protocol -> console-domain -> some-helper -> tokio): domain and protocol crates have \
                 no GPUI, no I/O dependency, and no workspace crate above them (spec §14.2)",
            ]
        );
    }

    #[test]
    fn protocol_must_not_depend_on_other_workspace_crates() {
        let mut edges = healthy();
        edges[1] = ("console-protocol", &["console-domain", "console-platform"]);
        let all = run(&Graph::from_edges(MEMBERS, &edges));
        // The pure crate above console-protocol reaches tokio through it as well.
        assert!(
            all.iter().any(|v| v.contains(
                "console-document-view must not depend on tokio (console-document-view -> console-protocol"
            )),
            "{all:#?}"
        );
        let found: Vec<&String> =
            all.iter().filter(|v| v.starts_with("crates/console-protocol/")).collect();
        // console-platform itself, and tokio through it.
        assert_eq!(found.len(), 2, "{found:#?}");
        assert!(found[0].contains("console-protocol must not depend on console-platform"));
        assert!(found[1].contains("(console-protocol -> console-platform -> tokio)"));
    }

    #[test]
    fn domain_must_not_depend_on_protocol() {
        let mut edges = healthy();
        edges[0] = ("console-domain", &["uuid", "console-protocol"]);
        let found = run(&Graph::from_edges(MEMBERS, &edges));
        assert!(
            found.iter().any(|v| v.contains("console-domain must not depend on console-protocol")),
            "{found:#?}"
        );
    }

    #[test]
    fn domain_and_protocol_must_not_depend_on_gpui() {
        let mut edges = healthy();
        edges[1] = ("console-protocol", &["console-domain", "gpui"]);
        // Crates above console-protocol are affected too; look at the protocol crate only.
        let found: Vec<String> = run(&Graph::from_edges(MEMBERS, &edges))
            .into_iter()
            .filter(|v| v.starts_with("crates/console-protocol/"))
            .collect();
        // GPUI itself, its macros, and the smol runtime it pulls in.
        assert_eq!(found.len(), 3, "{found:#?}");
        assert!(found[0].contains("console-protocol must not depend on gpui "));
        assert!(found[1].contains("console-protocol must not depend on gpui_macros "));
        assert!(found[2].contains("console-protocol must not depend on smol "));
    }

    #[test]
    fn daemon_side_crates_must_not_depend_on_gpui() {
        let mut edges = healthy();
        edges[8] = ("consoled", &["console-platform", "console-ui"]);
        let found = run(&Graph::from_edges(MEMBERS, &edges));
        assert!(found.iter().any(|v| {
            v.contains("consoled must not depend on gpui (consoled -> console-ui -> gpui)")
        }));
        assert!(
            found.iter().all(|v| v.contains("daemon-side crates never depend on GPUI")),
            "{found:#?}"
        );
    }

    #[test]
    fn gui_crates_must_not_reach_pty_store_or_vt_libraries() {
        let mut edges = healthy();
        edges[9] = ("console-ui", &["console-protocol", "gpui", "console-terminal"]);
        let found = run(&Graph::from_edges(MEMBERS, &edges));
        for expected in [
            "console-ui must not depend on console-terminal (console-ui -> console-terminal)",
            "console-ui must not depend on libghostty-vt-sys (console-ui -> console-terminal -> libghostty-vt-sys)",
            // The window's program depends on console-ui, so it is affected too.
            "console-gui must not depend on console-terminal (console-gui -> console-ui -> console-terminal)",
        ] {
            assert!(
                found.iter().any(|v| v.contains(expected)),
                "missing {expected:?} in {found:#?}"
            );
        }

        let mut edges = healthy();
        edges[11] = ("console", &["console-client", "console-pty", "console-store"]);
        let found = run(&Graph::from_edges(MEMBERS, &edges));
        assert_eq!(found.len(), 2, "{found:#?}");
        assert!(found[0].contains("console must not depend on console-pty"));
        assert!(found[1].contains("console must not depend on console-store"));
    }

    /// ADR-117: the CLI never reaches GPUI, through the GUI library or otherwise, tests included.
    #[test]
    fn the_cli_has_no_gpui() {
        let mut edges = healthy();
        edges[11] = ("console", &["console-client", "console-ui"]);
        let found = run(&Graph::from_edges(MEMBERS, &edges));
        for expected in [
            "console must not depend on console-ui (console -> console-ui)",
            "console must not depend on gpui (console -> console-ui -> gpui)",
        ] {
            assert!(
                found.iter().any(|v| v.contains(expected) && v.contains("the CLI has no GPUI")),
                "missing {expected:?} in {found:#?}"
            );
        }
        let mut edges = healthy();
        edges[11] = ("console", &["console-client", "dev:gpui"]);
        let found = run(&Graph::from_edges(MEMBERS, &edges));
        assert!(
            found.iter().any(|v| v
                .contains("console must not depend on gpui (console -> gpui, a dev-dependency)")),
            "{found:#?}"
        );
        // The window's program may: it is the GPUI application.
        assert!(
            !run(&Graph::from_edges(MEMBERS, &healthy())).iter().any(|v| v.contains("console-gui"))
        );
    }

    #[test]
    fn pure_crates_must_not_depend_on_gpui_or_tokio() {
        let mut edges = healthy();
        edges[13] = ("console-document-view", &["console-domain", "gpui"]);
        edges[12] = ("console-text", &["console-domain", "tokio"]);
        let found = run(&Graph::from_edges(MEMBERS, &edges));
        for expected in [
            "console-document-view must not depend on gpui (console-document-view -> gpui): pure crates",
            "console-text must not depend on tokio (console-text -> tokio): pure crates",
        ] {
            assert!(
                found.iter().any(|v| v.contains(expected)),
                "missing {expected:?} in {found:#?}"
            );
        }
        // console-ui may use the pure crates, and GPUI itself.
        assert!(!found.iter().any(|v| v.starts_with("crates/console-ui/")), "{found:#?}");
    }

    #[test]
    fn domain_and_protocol_must_not_depend_on_io_libraries() {
        for library in ["mio", "smol", "async-std", "async-io", "socket2", "rusqlite"] {
            let mut edges = healthy();
            let deps = ["console-domain", "prost", "bytes", library];
            edges[1] = ("console-protocol", &deps);
            let found: Vec<String> = run(&Graph::from_edges(MEMBERS, &edges))
                .into_iter()
                .filter(|v| v.starts_with("crates/console-protocol/"))
                .collect();
            assert_eq!(found.len(), 1, "{library}: {found:#?}");
            assert!(
                found[0].contains(&format!("console-protocol must not depend on {library} ")),
                "{found:#?}"
            );
            assert!(found[0].contains("no I/O dependency"), "{found:#?}");
        }
    }

    #[test]
    fn the_daemon_must_not_reach_terminal_pty_session_or_kernel() {
        for crate_name in ["console-terminal", "console-pty", "console-session", "console-kernel"] {
            let mut edges = healthy();
            let deps = ["console-platform", crate_name];
            edges[8] = ("consoled", &deps);
            let found: Vec<String> = run(&Graph::from_edges(MEMBERS, &edges))
                .into_iter()
                .filter(|v| v.contains("the daemon never parses terminal output"))
                .collect();
            assert!(
                found.iter().any(|v| {
                    v.starts_with("crates/consoled/")
                        && v.contains(&format!("consoled must not depend on {crate_name} "))
                }),
                "{crate_name}: {found:#?}"
            );
        }
        // Transitively and through a dev-dependency as well.
        let mut edges = healthy();
        edges[8] = ("consoled", &["console-platform", "console-store", "dev:console-session"]);
        let found = run(&Graph::from_edges(MEMBERS, &edges));
        assert!(
            found.iter().any(|v| v.contains(
                "consoled must not depend on console-pty (consoled -> console-session -> console-pty, a dev-dependency)"
            )),
            "{found:#?}"
        );
    }

    #[test]
    fn only_the_terminal_crate_may_name_the_emulator_libraries() {
        for library in ["vte", "ghostty-vt", "libghostty-vt-sys"] {
            let mut edges = healthy();
            let deps = ["console-domain", library];
            edges[13] = ("console-document-view", &deps);
            let found = run(&Graph::from_edges(MEMBERS, &edges));
            assert!(
                found.iter().any(|v| v.starts_with("crates/console-document-view/")
                    && v.contains(&format!("console-document-view must not depend on {library} "))
                    && v.contains("only console-terminal may depend on the emulator libraries")),
                "{library}: {found:#?}"
            );
        }
        // A crate outside the product tables is covered too, through a dev-dependency.
        let mut edges = healthy();
        edges.push(("integration-tests", &["dev:vte"]));
        let mut members = MEMBERS.to_vec();
        members.push("integration-tests");
        let found = run(&Graph::from_edges(&members, &edges));
        assert_eq!(found.len(), 1, "{found:#?}");
        assert!(found[0].contains("integration-tests must not depend on vte"), "{found:#?}");
    }

    #[test]
    fn depending_on_the_terminal_crate_is_not_naming_the_emulator() {
        // `benchmarks` and `console-session` reach the emulator library only through
        // console-terminal, which is the intended shape.
        assert_eq!(run(&Graph::from_edges(MEMBERS, &healthy())), Vec::<String>::new());
    }

    #[test]
    fn names_compare_with_dashes_and_underscores_equal() {
        let edges: Vec<(&str, &[&str])> =
            vec![("console-ui", &["libghostty_vt_sys", "ghostty-vt"])];
        let found = run(&Graph::from_edges(&["console-ui"], &edges));
        // Once for the GUI rule and once for the emulator-library rule.
        assert_eq!(found.len(), 4, "{found:#?}");
    }

    #[test]
    fn only_the_gui_parses_markdown() {
        let edges: Vec<(&str, &[&str])> =
            vec![("console-ui", &["pulldown-cmark"]), ("consoled", &["pulldown-cmark"])];
        let found = run(&Graph::from_edges(&["console-ui", "consoled"], &edges));
        assert_eq!(found.len(), 1, "{found:#?}");
        assert!(found[0].contains("consoled must not depend on pulldown-cmark"), "{found:#?}");
    }

    /// M3 plan decision 8: the GUI may use the CROP library, which stays pure.
    #[test]
    fn the_crop_library_is_pure_and_the_gui_may_use_it() {
        let members = &["console-ui", "console-crop", "console-domain", "console-protocol"];
        let healthy: Vec<(&str, &[&str])> = vec![
            ("console-ui", &["console-crop", "gpui"]),
            ("console-crop", &["console-domain", "serde_json"]),
            ("console-domain", &["uuid"]),
        ];
        assert_eq!(run(&Graph::from_edges(members, &healthy)), Vec::<String>::new());
        let edges: Vec<(&str, &[&str])> = vec![
            ("console-ui", &["console-crop"]),
            ("console-crop", &["console-domain", "console-protocol", "tokio"]),
            ("console-protocol", &["console-domain"]),
        ];
        let found = run(&Graph::from_edges(members, &edges));
        assert!(
            found.iter().any(|v| v.contains("console-crop must not depend on tokio")),
            "{found:#?}"
        );
        assert!(
            found.iter().any(|v| v.contains("console-crop must not depend on console-protocol")),
            "{found:#?}"
        );
    }

    #[test]
    fn rules_for_crates_that_do_not_exist_yet_are_skipped() {
        let edges: Vec<(&str, &[&str])> = vec![("console-domain", &["uuid"])];
        assert!(run(&Graph::from_edges(&["console-domain"], &edges)).is_empty());
        // A registry crate that happens to share a subject's name is not a subject.
        let edges: Vec<(&str, &[&str])> = vec![("console", &["console-pty"])];
        assert!(run(&Graph::from_edges(&[], &edges)).is_empty());
    }

    fn metadata(dep_kinds: Value) -> Value {
        serde_json::json!({
            "workspace_root": "/w",
            "packages": [
                { "id": "path+file:///w/crates/console-domain#0.1.0", "name": "console-domain",
                  "manifest_path": "/w/crates/console-domain/Cargo.toml" },
                { "id": "registry+tokio@1.54.1", "name": "tokio", "manifest_path": "/reg/tokio/Cargo.toml" },
                { "id": "registry+uuid@1.29.0", "name": "uuid", "manifest_path": "/reg/uuid/Cargo.toml" },
            ],
            "workspace_members": ["path+file:///w/crates/console-domain#0.1.0"],
            "resolve": { "nodes": [
                { "id": "path+file:///w/crates/console-domain#0.1.0", "deps": [
                    { "name": "tokio", "pkg": "registry+tokio@1.54.1", "dep_kinds": dep_kinds },
                    { "name": "uuid", "pkg": "registry+uuid@1.29.0", "dep_kinds": [{ "kind": null, "target": null }] },
                ]},
                { "id": "registry+tokio@1.54.1", "deps": [] },
                { "id": "registry+uuid@1.29.0", "deps": [] },
            ]},
        })
    }

    #[test]
    fn cargo_metadata_is_parsed_and_checked() {
        let normal = metadata(serde_json::json!([{ "kind": null, "target": "cfg(unix)" }]));
        let graph = Graph::from_metadata(&normal).expect("valid metadata");
        let manifest = "[package]\nname = \"console-domain\"\n\n[dependencies]\nuuid.workspace = true\ntokio = { workspace = true }\n";
        let found = check(&graph, RULES, &|path| {
            (path == "crates/console-domain/Cargo.toml").then(|| manifest.to_string())
        });
        assert_eq!(found.len(), 1, "{found:#?}");
        assert!(found[0].to_string().starts_with(
            "crates/console-domain/Cargo.toml:6: dep-direction: console-domain must not depend on tokio (console-domain -> tokio)"
        ));
    }

    /// The GUI rule alone, once ignoring and once counting dev-dependencies.
    fn gui_rule(dev_deps: DevDeps) -> [DepRule; 1] {
        [DepRule {
            subjects: Subjects::Named(&["console-ui"]),
            reach: Reach::Transitive,
            forbidden: &[Forbid::Crate("console-pty")],
            dev_deps,
            why: "test rule",
        }]
    }

    #[test]
    fn dev_dependencies_count_for_the_gpui_and_tokio_rules() {
        // The two cases the review reproduced as false passes.
        let mut edges = healthy();
        edges[6] = ("console-store", &["console-domain", "rusqlite", "dev:gpui"]);
        edges[1] = ("console-protocol", &["console-domain", "prost", "bytes", "dev:tokio"]);
        edges[12] = ("console-text", &["console-domain", "dev:tokio"]);
        let found = run(&Graph::from_edges(MEMBERS, &edges));
        for expected in [
            "console-store must not depend on gpui (console-store -> gpui, a dev-dependency): daemon-side",
            "console-protocol must not depend on tokio (console-protocol -> tokio, a dev-dependency): domain",
            "console-text must not depend on tokio (console-text -> tokio, a dev-dependency): pure",
        ] {
            assert!(
                found.iter().any(|v| v.contains(expected)),
                "missing {expected:?} in {found:#?}"
            );
        }
    }

    #[test]
    fn dev_dependencies_of_a_dependency_never_count() {
        // console-platform's tests use GPUI (hypothetically); console-client only links
        // console-platform, so only console-platform breaks the rule.
        let mut edges = healthy();
        edges[2] = ("console-platform", &["console-protocol", "tokio", "windows", "dev:gpui"]);
        let found = run(&Graph::from_edges(MEMBERS, &edges));
        assert!(
            found.iter().any(|v| v.contains("console-platform must not depend on gpui ")),
            "{found:#?}"
        );
        assert!(!found.iter().any(|v| v.starts_with("crates/console-client/")), "{found:#?}");
        assert!(!found.iter().any(|v| v.starts_with("crates/consoled/")), "{found:#?}");
    }

    #[test]
    fn the_gui_rule_ignores_dev_dependencies() {
        let mut edges = healthy();
        edges[9] =
            ("console-ui", &["console-protocol", "gpui", "dev:console-pty", "dev:console-store"]);
        let graph = Graph::from_edges(MEMBERS, &edges);
        assert_eq!(run(&graph), Vec::<String>::new());
        // The same graph fails a rule that counts them, so the difference is the rule's flag.
        assert!(check(&graph, &gui_rule(DevDeps::Ignore), &|_| None).is_empty());
        assert_eq!(check(&graph, &gui_rule(DevDeps::Count), &|_| None).len(), 1);
    }

    #[test]
    fn build_dependencies_count_and_dev_dependencies_follow_the_rule() {
        let build = metadata(serde_json::json!([{ "kind": "build", "target": null }]));
        let graph = Graph::from_metadata(&build).expect("valid metadata");
        assert_eq!(check(&graph, RULES, &|_| None).len(), 1);

        // console-domain's rule counts dev-dependencies; a rule that ignores them passes.
        let dev = metadata(serde_json::json!([{ "kind": "dev", "target": null }]));
        let graph = Graph::from_metadata(&dev).expect("valid metadata");
        let found = check(&graph, RULES, &|_| None);
        assert_eq!(found.len(), 1, "{found:#?}");
        assert!(
            found[0].detail.contains("(console-domain -> tokio, a dev-dependency)"),
            "{found:#?}"
        );
        let ignoring = [DepRule {
            subjects: Subjects::Named(&["console-domain"]),
            reach: Reach::Transitive,
            forbidden: &[Forbid::Crate("tokio")],
            dev_deps: DevDeps::Ignore,
            why: "test rule",
        }];
        assert!(check(&graph, &ignoring, &|_| None).is_empty());

        let both = metadata(
            serde_json::json!([{ "kind": "dev", "target": null }, { "kind": null, "target": null }]),
        );
        let graph = Graph::from_metadata(&both).expect("valid metadata");
        assert_eq!(check(&graph, RULES, &|_| None).len(), 1);
    }

    #[test]
    fn malformed_metadata_is_an_error_not_a_pass() {
        let broken = serde_json::json!({ "workspace_root": "/w", "packages": [] });
        assert!(Graph::from_metadata(&broken).is_err());
    }

    #[test]
    fn dependency_lines_are_located_in_manifests() {
        let manifest = "[package]\nname = \"x\"\n\n[dependencies]\nbytes.workspace = true\ntokio_util = \"0.7\"\n\n[dependencies.gpui]\ngit = \"…\"\n";
        assert_eq!(dependency_line(manifest, "bytes"), Some(5));
        assert_eq!(dependency_line(manifest, "tokio-util"), Some(6));
        assert_eq!(dependency_line(manifest, "gpui"), Some(8));
        assert_eq!(dependency_line(manifest, "serde"), None);
    }
}
