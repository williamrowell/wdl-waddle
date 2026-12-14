//! `find` (names) and `grep` (text).

use regex::{Regex, RegexBuilder};

use crate::model::{Def, Document, Kind, NodeKind};
use crate::repo::{DefId, Repo};

/// Something with a name.
#[derive(Debug)]
pub struct Found {
    pub kind: &'static str,
    pub name: String,
    pub file: String,
    pub line: usize,
    /// The definition it belongs to, or is.
    pub def: DefId,
    /// A step's target or a value's type.
    pub detail: String,
}

/// Every definition, step, input and output.
fn names(repo: &Repo) -> Vec<Found> {
    let mut out = Vec::new();
    for (id, def) in repo.defs.iter().enumerate() {
        let item = |kind, name: &str, line, detail| Found {
            kind,
            name: name.to_string(),
            file: def.file.clone(),
            line,
            def: id,
            detail,
        };
        out.push(item(def.kind.as_str(), &def.name, def.line, String::new()));
        let input = if def.kind == Kind::Struct {
            "member"
        } else {
            "input"
        };
        out.extend(
            def.inputs
                .iter()
                .map(|p| item(input, &p.name, p.line, p.ty.clone())),
        );
        for node in &def.nodes {
            if let NodeKind::Step { target, .. } = &node.kind {
                out.push(item("step", &node.name, node.line, target.join(".")));
            }
        }
        out.extend(
            def.outputs
                .iter()
                .map(|p| item("output", &p.name, p.line, p.ty.clone())),
        );
    }
    out
}

/// Names matching `pattern`: exactly if any do, else as a case-insensitive
/// part of the name. `*` matches anything.
pub fn find(repo: &Repo, pattern: &str, kinds: &[String]) -> Vec<Found> {
    let mut all = names(repo);
    all.retain(|f| kinds.is_empty() || kinds.iter().any(|k| k == f.kind));
    if pattern.contains('*') {
        let parts: Vec<String> = pattern.split('*').map(regex::escape).collect();
        let glob = RegexBuilder::new(&format!("^{}$", parts.join(".*")))
            .case_insensitive(true)
            .build()
            .expect("an escaped pattern is valid");
        all.retain(|f| glob.is_match(&f.name));
    } else if all.iter().any(|f| f.name == pattern) {
        all.retain(|f| f.name == pattern);
    } else {
        let pattern = pattern.to_lowercase();
        all.retain(|f| f.name.to_lowercase().contains(&pattern));
    }
    all
}

#[derive(Debug)]
pub struct Hit {
    pub file: String,
    pub line: usize,
    pub text: String,
    pub def: Option<DefId>,
    /// `command`, `runtime`, `comment`...
    pub section: &'static str,
}

/// The labels [`Hit::section`] can have, for `grep --in`.
pub const SECTIONS: &[&str] = &[
    "input",
    "output",
    "command",
    "runtime",
    "requirements",
    "hints",
    "meta",
    "parameter_meta",
    "variables",
    "body",
    "members",
    "choices",
    "import",
    "comment",
];

/// Lines matching `pattern`, each with the definition and section it is in.
pub fn grep(repo: &Repo, pattern: &Regex, sections: &[String]) -> Vec<Hit> {
    let mut hits: Vec<Hit> = Vec::new();
    for (file, doc) in &repo.docs {
        let mut offset = 0;
        for (i, raw) in doc.source.split_inclusive('\n').enumerate() {
            let text = raw.trim_end_matches(['\n', '\r']);
            // a line can match both in code and in a trailing comment
            let found = pattern.find_iter(text).find_map(|m| {
                let (def, section) = locate(doc, offset + m.start());
                let wanted = sections.is_empty() || sections.iter().any(|s| s == section);
                wanted.then_some((def, section))
            });
            if let Some((def, section)) = found {
                let def = def.and_then(|d| {
                    repo.defs
                        .iter()
                        .position(|x| x.file == *file && x.start == d.start)
                });
                hits.push(Hit {
                    file: file.clone(),
                    line: i + 1,
                    text: text.to_string(),
                    def,
                    section,
                });
            }
            offset += raw.len();
        }
    }
    hits
}

fn locate(doc: &Document, at: usize) -> (Option<&Def>, &'static str) {
    let def = doc.defs.iter().find(|d| d.start <= at && at < d.end);
    let i = doc.comments.partition_point(|(_, end)| *end <= at);
    if doc.comments.get(i).is_some_and(|(start, _)| *start <= at) {
        return (def, "comment");
    }
    let Some(def) = def else {
        return (None, "import");
    };
    let section = def.sections.iter().find(|s| s.start <= at && at < s.end);
    (Some(def), section.map_or("body", |s| s.label))
}
