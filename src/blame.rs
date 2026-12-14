//! Which edits can have changed an output.

use std::collections::{BTreeMap, BTreeSet};

use crate::diff::{self, Change, Effect};
use crate::flow::{Seeds, Tracer};
use crate::repo::{DefId, Repo};
use crate::why::{Layout, Via};

/// A change that reaches the output.
pub struct Cause<'a> {
    pub change: &'a Change,
    /// The entries that do, by section. Empty for something added.
    pub parts: BTreeMap<&'static str, Vec<String>>,
    /// The shortest way to the output, as in [`Layout::path`].
    pub path: Vec<(usize, Via)>,
}

pub struct Blame<'a> {
    /// Nearest to the output first.
    pub causes: Vec<Cause<'a>>,
    /// Changed structs and enums used on the way to the output.
    pub types: Vec<&'a Change>,
}

pub fn blame<'a>(
    old: &Repo,
    new: &Repo,
    changes: &'a [Change],
    layout: &Layout,
    workflow: DefId,
    output: &str,
) -> Blame<'a> {
    let reaches = |seeds: &Seeds| {
        let flow = Tracer::new(new, seeds).run(workflow, BTreeSet::new());
        flow.outputs.iter().any(|o| o == output)
    };
    let mut causes = Vec::new();
    for change in changes {
        let Some(id) = change.new.filter(|_| change.effect == Effect::Results) else {
            continue;
        };
        if !reaches(&diff::seeds(old, new, std::slice::from_ref(change))) {
            continue;
        }
        let mut parts: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
        let mut nodes = BTreeSet::new();
        for piece in diff::pieces(old, new, change) {
            if reaches(&piece.seeds) {
                let names = parts.entry(piece.section).or_default();
                if !piece.name.is_empty() && !names.contains(&piece.name) {
                    names.push(piece.name);
                }
                nodes.extend(piece.node);
            }
        }
        let path = if nodes.is_empty() {
            layout.path(id, output)
        } else {
            layout.path_from_nodes(id, &nodes, output)
        };
        causes.push(Cause {
            change,
            parts,
            path: path.unwrap_or_default(),
        });
    }
    causes.sort_by_key(|c| c.path.len());
    let on_the_way: BTreeSet<DefId> = layout
        .feeding(output)
        .into_iter()
        .flat_map(|p| layout.points[p].runs.iter().flatten().copied())
        .chain([workflow])
        .collect();
    let types = changes
        .iter()
        .filter(|c| c.effect == Effect::Type)
        .filter(|c| {
            let users = c.new.map(|n| new.type_users(n)).unwrap_or_default();
            users.iter().any(|u| on_the_way.contains(u))
        })
        .collect();
    Blame { causes, types }
}
