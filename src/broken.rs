//! Calls that no longer fit what they call. This is not a type checker; it
//! catches what an edit to one file breaks in another.

use crate::model::NodeKind;
use crate::repo::{DefId, Repo};

#[derive(Clone, Debug)]
pub struct Broken {
    pub workflow: DefId,
    pub line: usize,
    /// The call or value with the problem.
    pub name: String,
    pub problem: String,
}

/// Problems in `new` that `old` did not have.
pub fn since(old: &Repo, new: &Repo) -> Vec<Broken> {
    let key = |repo: &Repo, b: &Broken| {
        let d = &repo.defs[b.workflow];
        (
            d.file.clone(),
            d.name.clone(),
            b.name.clone(),
            b.problem.clone(),
        )
    };
    let before: Vec<_> = all(old).iter().map(|b| key(old, b)).collect();
    let mut found = all(new);
    found.retain(|b| !before.contains(&key(new, b)));
    found
}

fn all(repo: &Repo) -> Vec<Broken> {
    let mut out = Vec::new();
    for (id, def) in repo.defs.iter().enumerate() {
        for (i, node) in def.nodes.iter().enumerate() {
            let mut add = |problem: String| {
                out.push(Broken {
                    workflow: id,
                    line: node.line,
                    name: node.name.clone(),
                    problem,
                });
            };
            for name in &node.unresolved {
                let first = name.split('.').next().unwrap_or(name);
                if !repo.is_type(&def.file, first) {
                    add(format!("reads `{name}`, but nothing is called `{first}`"));
                }
            }
            let mut refs: Vec<_> = node.refs.iter().chain(&node.control).collect();
            if let NodeKind::Step { target, args, .. } = &node.kind {
                refs.extend(args.iter().flat_map(|a| &a.refs));
                match repo.callee(id, i) {
                    None => {
                        if let Some(why) = repo.missing_target(&def.file, target) {
                            add(format!("calls `{}`, but {why}", target.join(".")));
                        }
                    }
                    Some(c) => {
                        let callee = &repo.defs[c];
                        let what = format!("{} `{}`", callee.kind.as_str(), callee.name);
                        for a in args {
                            if !callee.inputs.iter().any(|p| p.name == a.name) {
                                add(format!("passes `{}`, not an input of {what}", a.name));
                            }
                        }
                        for p in callee.inputs.iter().filter(|p| p.required) {
                            if !args.iter().any(|a| a.name == p.name) {
                                add(format!("doesn't pass `{}`, required by {what}", p.name));
                            }
                        }
                    }
                }
            }
            for r in refs {
                let (Some(c), Some(member)) = (repo.callee(id, r.node), &r.member) else {
                    continue;
                };
                let callee = &repo.defs[c];
                if !callee.outputs.iter().any(|p| p.name == *member) {
                    add(format!(
                        "reads `{}.{member}`, not an output of {} `{}`",
                        def.nodes[r.node].name,
                        callee.kind.as_str(),
                        callee.name
                    ));
                }
            }
        }
    }
    out
}
