//! JSON forms of what the commands report.

use serde_json::{Value, json};

use crate::broken::Broken;
use crate::coverage::Test;
use crate::diff::Change;
use crate::exercise::Exercise;
use crate::flow::Flow;
use crate::model::{NodeKind, Ref};
use crate::repo::{DefId, Repo};

pub fn def(repo: &Repo, id: DefId) -> Value {
    let d = &repo.defs[id];
    json!({
        "id": id_of(repo, id),
        "kind": d.kind,
        "name": d.name,
        "file": d.file,
        "line": d.line,
        "endLine": d.end_line,
    })
}

/// Stable across runs and edits elsewhere: `file::kind::name`.
pub fn id_of(repo: &Repo, id: DefId) -> String {
    let d = &repo.defs[id];
    format!("{}::{}::{}", d.file, d.kind.as_str(), d.name)
}

pub fn with_ports(repo: &Repo, id: DefId) -> Value {
    let mut v = def(repo, id);
    v["inputs"] = json!(repo.defs[id].inputs);
    v["outputs"] = json!(repo.defs[id].outputs);
    v
}

/// Each caller of `id`, with the step that calls it.
pub fn callers(repo: &Repo, id: DefId) -> Vec<Value> {
    repo.calls
        .iter()
        .filter(|c| c.to == Some(id))
        .map(|c| {
            let node = &repo.defs[c.from].nodes[c.node];
            let mut v = def(repo, c.from);
            v["step"] = json!(node.name);
            v["callLine"] = json!(node.line);
            v
        })
        .collect()
}

pub fn flow(repo: &Repo, workflow: DefId, f: &Flow) -> Value {
    let nodes = &repo.defs[workflow].nodes;
    let steps: Vec<Value> = f
        .steps
        .iter()
        .map(|s| {
            let callee = repo.callee(workflow, s.node);
            json!({
                "step": nodes[s.node].name,
                "line": nodes[s.node].line,
                "runs": callee.map(|c| id_of(repo, c)),
                "changed": s.changed,
                "edited": s.edited,
                "affectedInputs": s.inputs,
                "conditional": s.gated,
                "inside": callee.zip(s.inner.as_ref()).map(|(c, f)| flow(repo, c, f)),
            })
        })
        .collect();
    json!({
        "workflow": id_of(repo, workflow),
        "affectedSteps": steps,
        "affectedOutputs": f.outputs,
        "totalOutputs": repo.defs[workflow].outputs.len(),
    })
}

pub fn change(old: &Repo, new: &Repo, c: &Change) -> Value {
    let (repo, id) = match (c.new, c.old) {
        (Some(n), _) => (new, n),
        (None, o) => (old, o.expect("a change has a side")),
    };
    let mut v = def(repo, id);
    v["status"] = json!(c.status);
    v["effect"] = json!(c.effect);
    if let (Some(o), Some(_)) = (c.old, c.new) {
        v["previousId"] = json!(id_of(old, o));
    }
    if let Some(similarity) = c.similarity {
        v["similarity"] = json!((similarity * 100.0).round() / 100.0);
    }
    let keys = crate::diff::added_keys(old, new, c);
    if !keys.is_empty() {
        v["newKeys"] = json!(keys);
    }
    v["parts"] = c
        .parts
        .iter()
        .map(|p| {
            let effect = p.entries.iter().map(|(_, e)| e).max();
            json!({"section": p.section, "names": p.names(), "effect": effect})
        })
        .collect();
    v
}

pub fn broken(repo: &Repo, b: &Broken) -> Value {
    json!({
        "workflow": id_of(repo, b.workflow),
        "line": b.line,
        "name": b.name,
        "problem": b.problem,
    })
}

pub fn skipped(repo: &Repo) -> Value {
    let file = |(file, why): &(String, String)| json!({"file": file, "problem": why});
    let modules = repo
        .unseen()
        .map(|dir| json!({"file": dir, "problem": "a submodule this clone doesn't have"}));
    repo.skipped.iter().map(file).chain(modules).collect()
}

pub fn test(repo: &Repo, t: &Test) -> Value {
    json!({
        "name": t.name,
        "target": id_of(repo, t.target),
        "tags": t.tags,
        "file": t.file,
        "submodule": t.submodule,
        "command": t.command,
        "targetCommand": t.target_command,
    })
}

/// What tests exercise of a task or workflow.
pub fn exercise(repo: &Repo, id: DefId, e: &Exercise) -> Value {
    let branches = e.branches.iter().map(|b| {
        let outcomes: serde_json::Map<String, Value> = b
            .outcomes
            .iter()
            .map(|(name, reach)| (name.to_string(), json!(reach)))
            .collect();
        json!({"kind": b.kind, "expression": b.expression, "line": b.line, "covered": outcomes})
    });
    let outputs = repo.defs[id].outputs.iter().map(|o| &o.name);
    let unchecked: Vec<&String> = outputs.filter(|o| !e.checked.contains(*o)).collect();
    json!({
        "runs": e.runs,
        "branches": branches.collect::<Vec<_>>(),
        "outputs": {"checked": e.checked, "unchecked": unchecked, "testsWithCustomChecks": e.custom},
        "inputs": {"neverSet": e.never_set, "oneValue": e.one_value},
    })
}

/// The whole repo: definitions, calls, type uses, and the data flow inside
/// each workflow.
pub fn graph(repo: &Repo, tests: &[Test]) -> Value {
    let definitions: Vec<Value> = (0..repo.defs.len()).map(|i| with_ports(repo, i)).collect();
    let calls: Vec<Value> = repo
        .calls
        .iter()
        .map(|c| {
            let node = &repo.defs[c.from].nodes[c.node];
            let NodeKind::Step { target, .. } = &node.kind else {
                unreachable!("calls are steps")
            };
            json!({
                "from": id_of(repo, c.from),
                "to": c.to.map(|t| id_of(repo, t)),
                "step": node.name,
                "target": target.join("."),
                "line": node.line,
            })
        })
        .collect();
    let types: Vec<Value> = repo
        .type_uses
        .iter()
        .map(|(a, b)| json!({"from": id_of(repo, *a), "to": id_of(repo, *b)}))
        .collect();
    let workflows: Vec<Value> = (0..repo.defs.len())
        .filter(|i| !repo.defs[*i].nodes.is_empty())
        .map(|i| workflow(repo, i))
        .collect();
    json!({
        "definitions": definitions,
        "calls": calls,
        "typeUses": types,
        "dataFlow": workflows,
        "tests": tests.iter().map(|t| test(repo, t)).collect::<Vec<_>>(),
        "skipped": skipped(repo),
    })
}

fn workflow(repo: &Repo, id: DefId) -> Value {
    let nodes = &repo.defs[id].nodes;
    let kind = |k: &NodeKind| match k {
        NodeKind::Input => "input",
        NodeKind::Variable => "variable",
        NodeKind::Scatter => "scatter",
        NodeKind::Step { .. } => "step",
        NodeKind::Output => "output",
    };
    // names repeat between the clauses of an `if`, so edges use indexes
    let listed: Vec<Value> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let runs = repo.callee(id, i).map(|c| id_of(repo, c));
            let mut v = json!({"id": i, "kind": kind(&n.kind), "name": n.name, "line": n.line});
            if let NodeKind::Step { .. } = n.kind {
                v["runs"] = json!(runs);
            }
            v
        })
        .collect();
    let mut edges = Vec::new();
    for (i, n) in nodes.iter().enumerate() {
        let mut add = |r: &Ref, how: &str, input: Option<&str>| {
            edges.push(json!({
                "from": r.node, "fromOutput": r.member, "to": i, "toInput": input, "kind": how,
            }));
        };
        for r in &n.refs {
            add(r, "data", None);
        }
        for r in &n.control {
            add(r, "control", None);
        }
        if let NodeKind::Step { args, after, .. } = &n.kind {
            for a in args {
                for r in &a.refs {
                    add(r, "data", Some(&a.name));
                }
            }
            for node in after {
                let r = Ref {
                    node: *node,
                    member: None,
                };
                add(&r, "order", None);
            }
        }
    }
    json!({"workflow": id_of(repo, id), "nodes": listed, "edges": edges})
}
