//! What changed between two versions, per definition and section, and whether
//! it can change results.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::Serialize;

use crate::config::Config;
use crate::flow::{Edit, Seeds, Taint};
use crate::model::{Arg, Def, Kind, Node, NodeKind, Section, sets_resources};
use crate::repo::{DefId, Repo};

/// The strongest effect a change can have, weakest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Effect {
    /// Only whitespace or comments.
    Formatting,
    /// Only `meta` or `parameter_meta`.
    Docs,
    /// Only how much a task gets to run with: `runtime`, `requirements` and
    /// `hints` other than the container and accelerators, and whatever feeds
    /// nothing else.
    Resources,
    /// Only adds entries to a map that is only looked up by key: a run that
    /// worked before gets the same results. Reported, not traced.
    Additions,
    /// A struct or enum: reported, not traced.
    Type,
    Results,
}

impl Effect {
    pub fn describe(self) -> &'static str {
        match self {
            Effect::Formatting => "formatting or comments only",
            Effect::Docs => "documentation only",
            Effect::Resources => "resources only: can affect whether it finishes",
            Effect::Additions => "only adds map entries: runs that worked before are unchanged",
            Effect::Type => "type definition",
            Effect::Results => "can change results",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Added,
    Removed,
    Renamed,
    Moved,
    Modified,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Added => "added",
            Status::Removed => "removed",
            Status::Renamed => "renamed",
            Status::Moved => "moved",
            Status::Modified => "modified",
        }
    }
}

#[derive(Debug)]
pub struct Change {
    pub status: Status,
    pub old: Option<DefId>,
    pub new: Option<DefId>,
    pub parts: Vec<Part>,
    pub effect: Effect,
    /// The share of lines in common, for one that was renamed or moved and
    /// edited as well.
    pub similarity: Option<f64>,
}

/// The changes in one section.
#[derive(Debug)]
pub struct Part {
    pub section: String,
    /// What changed in it, and the effect. The name is empty for a section
    /// that is compared as a whole.
    pub entries: Vec<(String, Effect)>,
}

impl Part {
    pub fn names(&self) -> Vec<String> {
        let names = self.entries.iter().map(|(n, _)| n.clone());
        names.filter(|n| !n.is_empty()).collect()
    }
}

/// Leaves out changes weaker than `least`.
pub fn keep(changes: &mut Vec<Change>, least: Effect) {
    changes.retain(|c| c.effect >= least);
    for c in changes {
        for p in &mut c.parts {
            p.entries.retain(|(_, effect)| *effect >= least);
        }
        c.parts.retain(|p| !p.entries.is_empty());
    }
}

/// Everything that differs between two versions of a repo, apart from
/// submodules that only one of them has.
pub fn compare(old: &Repo, new: &Repo, config: &Config) -> Vec<Change> {
    let key = |d: &Def| (d.file.clone(), d.kind, d.name.clone());
    let index = |r: &Repo| -> BTreeMap<_, DefId> {
        r.defs
            .iter()
            .enumerate()
            .filter(|(_, d)| !old.is_absent(&d.file) && !new.is_absent(&d.file))
            .map(|(i, d)| (key(d), i))
            .collect()
    };
    let (old_ids, new_ids) = (index(old), index(new));
    let mut changes = Vec::new();
    let mut removed: Vec<DefId> = Vec::new();
    let mut added: Vec<DefId> = Vec::new();
    for (key, o) in &old_ids {
        match new_ids.get(key) {
            Some(n) => changes.extend(modified(old, *o, new, *n)),
            None => removed.push(*o),
        }
    }
    added.extend(
        new_ids
            .iter()
            .filter(|(key, _)| !old_ids.contains_key(key))
            .map(|(_, n)| *n),
    );
    // the same body under another name or in another file
    removed.retain(|o| {
        let a = &old.defs[*o];
        let same = |n: &DefId| {
            let b = &new.defs[*n];
            a.kind == b.kind && body(a) == body(b)
        };
        // prefer the one that kept its name
        let found = added
            .iter()
            .position(|n| same(n) && new.defs[*n].name == a.name)
            .or_else(|| added.iter().position(same));
        let Some(at) = found else {
            return true;
        };
        let n = added.remove(at);
        changes.push(renamed(old, *o, new, n));
        false
    });
    // one that was edited as well
    for (o, n, score) in alike((old, &removed), (new, &added), config) {
        removed.retain(|x| *x != o);
        added.retain(|x| *x != n);
        let mut change = renamed(old, o, new, n);
        change.similarity = Some(score);
        changes.push(change);
    }
    let whole = |status, old, new, def: &Def| Change {
        status,
        old,
        new,
        parts: Vec::new(),
        effect: if def.kind.callable() {
            Effect::Results
        } else {
            Effect::Type
        },
        similarity: None,
    };
    changes.extend(
        removed
            .iter()
            .map(|o| whole(Status::Removed, Some(*o), None, &old.defs[*o])),
    );
    changes.extend(
        added
            .iter()
            .map(|n| whole(Status::Added, None, Some(*n), &new.defs[*n])),
    );
    changes.sort_by_key(|c| {
        let def = match (c.new, c.old) {
            (Some(n), _) => &new.defs[n],
            (None, Some(o)) => &old.defs[o],
            (None, None) => unreachable!("a change has a side"),
        };
        (def.file.clone(), def.start)
    });
    changes
}

/// A definition that is now under another name or in another file.
fn renamed(old: &Repo, o: DefId, new: &Repo, n: DefId) -> Change {
    let callable = old.defs[o].kind.callable();
    let edits = callable.then(|| modified(old, o, new, n)).flatten();
    let status = if old.defs[o].name == new.defs[n].name {
        Status::Moved
    } else {
        Status::Renamed
    };
    let mut change = edits.unwrap_or(Change {
        status,
        old: Some(o),
        new: Some(n),
        parts: Vec::new(),
        effect: Effect::Formatting,
        similarity: None,
    });
    change.status = status;
    change
}

/// Pairs of removed and added tasks and workflows that are probably the same
/// one, the most alike first.
fn alike(
    (old, removed): (&Repo, &[DefId]),
    (new, added): (&Repo, &[DefId]),
    config: &Config,
) -> Vec<(DefId, DefId, f64)> {
    let lines = |repo: &Repo, ids: &[DefId]| -> Vec<(DefId, HashMap<String, usize>, usize)> {
        let callable = ids.iter().filter(|id| repo.defs[**id].kind.callable());
        callable
            .map(|id| {
                let def = &repo.defs[*id];
                let mut lines: HashMap<String, usize> = HashMap::new();
                // the first one has the name
                for line in repo.docs[&def.file].text(def).trim().lines().skip(1) {
                    if line.contains(char::is_alphanumeric) {
                        *lines.entry(line.trim().to_string()).or_default() += 1;
                    }
                }
                let total = lines.values().sum();
                (*id, lines, total)
            })
            .collect()
    };
    let added = lines(new, added);
    let mut pairs = Vec::new();
    for (o, a, a_total) in lines(old, removed) {
        for (n, b, b_total) in &added {
            let (x, y) = (&old.defs[o], &new.defs[*n]);
            if x.kind != y.kind || a_total + b_total == 0 {
                continue;
            }
            let shared: usize = a
                .iter()
                .map(|(line, count)| count.min(b.get(line).unwrap_or(&0)))
                .sum();
            let score = 2.0 * shared as f64 / (a_total + b_total) as f64;
            let same_name = x.name == y.name;
            let enough = if same_name {
                config.move_similarity
            } else {
                config.rename_similarity
            };
            if score >= enough {
                pairs.push((same_name, score, o, *n));
            }
        }
    }
    // a kept name says more than a few lines
    pairs.sort_by(|a, b| (b.0, b.1).partial_cmp(&(a.0, a.1)).expect("no NaN"));
    let (mut from, mut to) = (BTreeSet::new(), BTreeSet::new());
    pairs.retain(|(_, _, o, n)| {
        let free = !from.contains(o) && !to.contains(n);
        if free {
            from.insert(*o);
            to.insert(*n);
        }
        free
    });
    pairs
        .into_iter()
        .map(|(_, score, o, n)| (o, n, score))
        .collect()
}

/// A definition's content apart from its own name and documentation.
fn body(d: &Def) -> Vec<(&str, String)> {
    let mut parts: Vec<(&str, String)> = d
        .sections
        .iter()
        .filter(|s| !matches!(s.label, "meta" | "parameter_meta"))
        .flat_map(|s| {
            s.items.iter().map(|(name, text)| {
                let text = if d.kind.callable() {
                    text.clone()
                } else {
                    // the whole definition, name included
                    text.replacen(&d.name, "", 1)
                };
                (s.label, format!("{name}={text}"))
            })
        })
        .collect();
    parts.extend(d.nodes.iter().map(|n| ("body", n.text.clone())));
    parts.sort();
    parts
}

type Items<'a> = BTreeMap<&'a str, BTreeMap<&'a str, &'a str>>;

fn items(sections: &[Section]) -> Items<'_> {
    let mut out: Items = BTreeMap::new();
    for s in sections {
        let entry = out.entry(s.label).or_default();
        entry.extend(s.items.iter().map(|(n, t)| (n.as_str(), t.as_str())));
    }
    out
}

fn modified(old: &Repo, o: DefId, new: &Repo, n: DefId) -> Option<Change> {
    let (a, b) = (&old.defs[o], &new.defs[n]);
    let mut parts: Vec<Part> = Vec::new();
    let (ai, bi) = (items(&a.sections), items(&b.sections));
    let labels: BTreeSet<&str> = ai.keys().chain(bi.keys()).copied().collect();
    let none = BTreeMap::new();
    for label in labels {
        let (x, y) = (
            ai.get(label).unwrap_or(&none),
            bi.get(label).unwrap_or(&none),
        );
        let names: BTreeSet<&str> = x.keys().chain(y.keys()).copied().collect();
        let entries: Vec<(String, Effect)> = names
            .into_iter()
            .filter(|name| x.get(name) != y.get(name))
            .map(|name| {
                (
                    name.to_string(),
                    entry_effect((old, o), (new, n), label, name),
                )
            })
            .collect();
        if !entries.is_empty() {
            parts.push(Part {
                section: label.to_string(),
                entries,
            });
        }
    }
    let mut body: BTreeMap<String, Effect> = BTreeMap::new();
    for node in changed_nodes(old, o, new, n) {
        let effect = node_effect((old, o), (new, n), &node);
        if let Some(name) = node.body_name {
            let known = body.entry(name).or_insert(effect);
            *known = effect.max(*known);
        }
    }
    if !body.is_empty() {
        parts.push(Part {
            section: "body".to_string(),
            entries: body.into_iter().collect(),
        });
    }
    let text = |r: &Repo, d: &Def| r.docs[&d.file].text(d).to_string();
    if parts.is_empty() && text(old, a) == text(new, b) {
        return None;
    }
    let effects = parts.iter().flat_map(|p| p.entries.iter().map(|(_, e)| *e));
    Some(Change {
        status: Status::Modified,
        old: Some(o),
        new: Some(n),
        effect: effects.max().unwrap_or(Effect::Formatting),
        parts,
        similarity: None,
    })
}

/// The effect of changing one entry of a section.
fn entry_effect(old: (&Repo, DefId), new: (&Repo, DefId), section: &str, name: &str) -> Effect {
    let defs = [old, new].map(|(repo, id)| &repo.defs[id]);
    if !defs[0].kind.callable() {
        return Effect::Type;
    }
    let resources = match section {
        "meta" | "parameter_meta" => return Effect::Docs,
        "runtime" | "requirements" | "hints" => {
            sets_resources(name) && !defs.iter().any(|d| d.reads_resources)
        }
        "input" | "variables" if adds_entries(old, new, name) => return Effect::Additions,
        "input" | "variables" => value_sets_resources(old, new, name),
        _ => false,
    };
    if resources {
        Effect::Resources
    } else {
        Effect::Results
    }
}

/// The keys added to maps that are only looked up by key, as written.
pub fn added_keys(old: &Repo, new: &Repo, change: &Change) -> Vec<String> {
    let (Some(o), Some(n)) = (change.old, change.new) else {
        return Vec::new();
    };
    let mut keys = Vec::new();
    for p in &change.parts {
        for (name, _) in p.entries.iter().filter(|(_, e)| *e == Effect::Additions) {
            let [a, b] = [(old, o), (new, n)].map(|(r, id)| r.defs[id].lookups.get(name));
            if let (Some(a), Some(b)) = (a, b) {
                for k in b.entries.keys().filter(|k| !a.entries.contains_key(*k)) {
                    let k = b.written.get(k).unwrap_or(k);
                    if !keys.contains(k) {
                        keys.push(k.clone());
                    }
                }
            }
        }
    }
    keys
}

/// Whether an input or variable is a map that is only looked up by key, in
/// both versions, and only gained entries.
fn adds_entries(old: (&Repo, DefId), new: (&Repo, DefId), name: &str) -> bool {
    let [a, b] = [old, new].map(|(repo, id)| repo.defs[id].lookups.get(name));
    let (Some(a), Some(b)) = (a, b) else {
        return false;
    };
    a.ty == b.ty
        && b.entries.len() > a.entries.len()
        && a.entries.iter().all(|(k, v)| b.entries.get(k) == Some(v))
}

/// Whether an input or variable only sets resources, in each version that
/// has it.
fn value_sets_resources(old: (&Repo, DefId), new: (&Repo, DefId), name: &str) -> bool {
    [old, new].into_iter().all(|(repo, id)| {
        let def = &repo.defs[id];
        let declared = def.nodes.iter().any(|n| n.name == name)
            || def.sections.iter().any(|s| {
                matches!(s.label, "input" | "variables") && s.items.iter().any(|(n, _)| n == name)
            });
        !declared || repo.only_resources(id, name)
    })
}

fn node_effect(old: (&Repo, DefId), new: (&Repo, DefId), node: &ChangedNode) -> Effect {
    if let (Edit::Whole, Some(i)) = (&node.edit, node.node) {
        let n = &new.0.defs[new.1].nodes[i];
        let value = matches!(n.kind, NodeKind::Input | NodeKind::Variable);
        if value && adds_entries(old, new, &n.name) {
            return Effect::Additions;
        }
    }
    let resources = match (&node.edit, node.node, &node.body_name) {
        (Edit::Args(names), Some(i), _) => {
            let callee = new.0.callee(new.1, i);
            callee.is_some_and(|c| names.iter().all(|n| new.0.only_resources(c, n)))
        }
        (Edit::Whole, _, Some(name)) if node.value => value_sets_resources(old, new, name),
        _ => false,
    };
    if resources {
        Effect::Resources
    } else {
        Effect::Results
    }
}

struct ChangedNode {
    /// Index in the new workflow; `None` if removed.
    node: Option<usize>,
    /// Its name, unless it is an input or output (reported as a section).
    body_name: Option<String>,
    /// It is a variable, not a step or `scatter`.
    value: bool,
    edit: Edit,
}

/// Workflow statements that were added, removed or edited, or whose call now
/// goes to a different definition.
fn changed_nodes(old: &Repo, o: DefId, new: &Repo, n: DefId) -> Vec<ChangedNode> {
    type Key = (&'static str, String, usize);
    let keyed = |repo: &Repo, id: DefId| -> HashMap<Key, usize> {
        let mut seen: HashMap<(&'static str, String), usize> = HashMap::new();
        repo.defs[id]
            .nodes
            .iter()
            .enumerate()
            .map(|(i, node)| {
                let kind = match node.kind {
                    NodeKind::Input => "input",
                    NodeKind::Output => "output",
                    NodeKind::Scatter => "scatter",
                    NodeKind::Variable => "variable",
                    NodeKind::Step { .. } => "step",
                };
                let count = seen.entry((kind, node.name.clone())).or_default();
                *count += 1;
                ((kind, node.name.clone(), *count), i)
            })
            .collect()
    };
    let retargeted = |x: usize, y: usize| match (old.callee(o, x), new.callee(n, y)) {
        (None, Some(b)) if old.is_absent(&new.defs[b].file) => false,
        (Some(a), None) if new.is_absent(&old.defs[a].file) => false,
        (Some(a), Some(b)) => {
            let (a, b) = (&old.defs[a], &new.defs[b]);
            a.file != b.file && body(a) != body(b)
        }
        (None, None) => false,
        _ => true,
    };
    let (a, b) = (keyed(old, o), keyed(new, n));
    let mut out = Vec::new();
    let name = |key: &Key| (!matches!(key.0, "input" | "output")).then(|| key.1.clone());
    for (key, y) in &b {
        let edit = match a.get(key) {
            Some(x) if !retargeted(*x, *y) => edit(&old.defs[o].nodes[*x], &new.defs[n].nodes[*y]),
            _ => Some(Edit::Whole),
        };
        out.extend(edit.map(|edit| ChangedNode {
            node: Some(*y),
            body_name: name(key),
            value: key.0 == "variable",
            edit,
        }));
    }
    out.extend(
        a.keys()
            .filter(|k| !b.contains_key(*k))
            .map(|key| ChangedNode {
                node: None,
                body_name: name(key),
                value: key.0 == "variable",
                edit: Edit::Whole,
            }),
    );
    out
}

/// One edit within a changed definition, by itself.
pub struct Piece {
    /// `command`, `input`, `body`...
    pub section: &'static str,
    /// Empty for a section that is compared as a whole.
    pub name: String,
    /// Its statement, in a workflow.
    pub node: Option<usize>,
    pub seeds: Seeds,
}

/// The edits in a modified definition that can change results. Nothing for
/// one that was added.
pub fn pieces(old: &Repo, new: &Repo, change: &Change) -> Vec<Piece> {
    let (Some(o), Some(n)) = (change.old, change.new) else {
        return Vec::new();
    };
    let def = &new.defs[n];
    if def.kind == Kind::Workflow {
        let mut nodes = changed_nodes(old, o, new, n);
        nodes.sort_by_key(|c| c.node);
        return nodes
            .into_iter()
            .filter(|c| node_effect((old, o), (new, n), c) == Effect::Results)
            .filter_map(|c| {
                let node = c.node?;
                let mut seeds = Seeds::default();
                seeds.nodes.insert(n, [(node, c.edit)].into());
                Some(Piece {
                    section: match def.nodes[node].kind {
                        NodeKind::Input => "input",
                        NodeKind::Output => "output",
                        _ => "body",
                    },
                    name: def.nodes[node].name.clone(),
                    node: Some(node),
                    seeds,
                })
            })
            .collect();
    }
    let sections = old.defs[o].sections.iter().chain(&def.sections);
    let labels: BTreeMap<&str, &'static str> = sections.map(|s| (s.label, s.label)).collect();
    let mut out = Vec::new();
    for part in &change.parts {
        for (name, _) in part.entries.iter().filter(|(_, e)| *e == Effect::Results) {
            let taint = if part.section == "output" {
                Taint::Some([name.clone()].into())
            } else {
                Taint::All
            };
            let mut seeds = Seeds::default();
            seeds.defs.insert(n, taint);
            out.push(Piece {
                section: labels[part.section.as_str()],
                name: name.clone(),
                node: None,
                seeds,
            });
        }
    }
    out
}

/// How two versions of a statement differ, if they do.
fn edit(a: &Node, b: &Node) -> Option<Edit> {
    if a.text == b.text {
        return None;
    }
    match (&a.kind, &b.kind) {
        (
            NodeKind::Step {
                args: x, head: h, ..
            },
            NodeKind::Step {
                args: y, head: k, ..
            },
        ) if h == k => {
            let given = |args: &[Arg]| -> BTreeSet<(String, String)> {
                let pairs = args.iter().map(|a| (a.name.clone(), a.text.clone()));
                pairs.collect()
            };
            let changed = &given(x) ^ &given(y);
            let names: BTreeSet<String> = changed.into_iter().map(|(name, _)| name).collect();
            // the same arguments in another order
            (!names.is_empty()).then_some(Edit::Args(names))
        }
        _ => Some(Edit::Whole),
    }
}

/// The definitions and workflow statements that differ in one version.
#[derive(Debug, Default)]
pub struct Touched {
    pub defs: HashSet<DefId>,
    pub nodes: HashMap<DefId, HashSet<usize>>,
}

/// What `changes` touch in the old version and in the new one, apart from
/// documentation and formatting. The users of an edited struct count.
pub fn touched(old: &Repo, new: &Repo, changes: &[Change]) -> (Touched, Touched) {
    let (mut before, mut after) = (Touched::default(), Touched::default());
    for c in changes {
        match c.effect {
            Effect::Docs | Effect::Formatting => {}
            Effect::Type => {
                before
                    .defs
                    .extend(c.old.iter().flat_map(|o| old.type_users(*o)));
                after
                    .defs
                    .extend(c.new.iter().flat_map(|n| new.type_users(*n)));
            }
            Effect::Resources | Effect::Additions | Effect::Results => {
                if let (Some(o), Some(n)) = (c.old, c.new)
                    && new.defs[n].kind == Kind::Workflow
                {
                    let nodes = |a, x, b, y| -> HashSet<usize> {
                        let changed = changed_nodes(a, x, b, y).into_iter();
                        changed.filter_map(|s| s.node).collect()
                    };
                    let (x, y) = (nodes(new, n, old, o), nodes(old, o, new, n));
                    if !x.is_empty() || !y.is_empty() {
                        before.nodes.insert(o, x);
                        after.nodes.insert(n, y);
                        continue;
                    }
                }
                before.defs.extend(c.old);
                after.defs.extend(c.new);
            }
        }
    }
    (before, after)
}

/// The starting points for tracing `changes` through the new version.
pub fn seeds(old: &Repo, new: &Repo, changes: &[Change]) -> Seeds {
    let mut seeds = Seeds::default();
    for c in changes {
        let (Some(n), Effect::Results) = (c.new, c.effect) else {
            continue;
        };
        match (new.defs[n].kind, c.old) {
            (Kind::Workflow, Some(o)) => {
                let nodes = changed_nodes(old, o, new, n)
                    .into_iter()
                    .filter(|s| node_effect((old, o), (new, n), s) == Effect::Results)
                    .filter_map(|s| Some((s.node?, s.edit)))
                    .collect();
                seeds.nodes.insert(n, nodes);
            }
            (Kind::Task, _) => {
                // an edit to one output leaves the others alone
                let results: Vec<&Part> = c
                    .parts
                    .iter()
                    .filter(|p| p.entries.iter().any(|(_, e)| *e == Effect::Results))
                    .collect();
                let taint = match results.as_slice() {
                    [p] if p.section == "output" && c.old.is_some() => {
                        Taint::Some(p.names().into_iter().collect())
                    }
                    _ => Taint::All,
                };
                seeds.defs.insert(n, taint);
            }
            _ => {
                seeds.defs.insert(n, Taint::All);
            }
        }
    }
    seeds
}
