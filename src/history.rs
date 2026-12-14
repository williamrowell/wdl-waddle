//! Which commits made the edits between two versions.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::rc::Rc;

use anyhow::Result;

use crate::blame::Cause;
use crate::config::Config;
use crate::diff::{self, Change, Effect, Status};
use crate::model::Kind;
use crate::repo::{DefId, Repo, git};

pub struct Commit {
    pub hash: String,
    pub short: String,
    pub date: String,
    pub subject: String,
    /// It is part of the old version's history and not of the new one's, so
    /// the new version lacks its edit.
    pub only_old: bool,
    parent: Option<String>,
}

/// One commit, or the uncommitted edits, compared with what came before.
struct Step {
    /// `None` for uncommitted edits.
    commit: Option<usize>,
    old: Rc<Repo>,
    new: Rc<Repo>,
    changes: Vec<Change>,
}

/// The steps between two versions, newest first.
pub struct History {
    pub commits: Vec<Commit>,
    steps: Vec<Step>,
    /// Commits with files that could not be read or compared.
    pub unread: usize,
}

type Key = (String, Kind, String);

fn key(repo: &Repo, id: DefId) -> Key {
    let d = &repo.defs[id];
    (d.file.clone(), d.kind, d.name.clone())
}

/// Commits that touch WDL files or submodules and are in only one of two
/// revisions, newest first. Merges are left out.
fn log(root: &Path, old: &str, new: &str) -> Result<Vec<Commit>> {
    let out = git(
        root,
        &[
            "-c",
            "log.showSignature=false",
            "log",
            "--topo-order",
            "--no-merges",
            "--left-right",
            "--raw",
            "--no-renames",
            "--no-color",
            "--format=%x1e%m%x1f%H%x1f%h%x1f%as%x1f%P%x1f%s",
            "--end-of-options",
            &format!("{old}...{new}"),
            "--",
        ],
    )?;
    let commit = |entry: &str| {
        let (header, files) = entry.split_once('\n').unwrap_or((entry, ""));
        let touches = |l: &str| l.contains(".wdl") || l.contains("160000 ");
        if !files.lines().any(touches) {
            return None;
        }
        let mut fields = header.splitn(6, '\x1f').map(str::to_string);
        let side = fields.next()?;
        Some(Commit {
            only_old: side == "<",
            hash: fields.next()?,
            short: fields.next()?,
            date: fields.next()?,
            parent: fields.next().filter(|p| !p.is_empty()),
            subject: fields.next()?,
        })
    };
    Ok(out.split('\x1e').filter_map(commit).collect())
}

impl History {
    /// `new` is `None` for the files on disk. `known` are submodules already
    /// reported as not compared.
    pub fn read(
        root: &Path,
        old: &str,
        new: Option<&str>,
        known: &BTreeSet<&String>,
        config: &Config,
    ) -> Result<Self> {
        let commits = log(root, old, new.unwrap_or("HEAD"))?;
        let mut history = History {
            commits: Vec::new(),
            steps: Vec::new(),
            unread: 0,
        };
        if new.is_none() {
            let (head, disk) = (Repo::from_git(root, "HEAD")?, Repo::from_disk(root)?);
            history.add(None, Rc::new(head), Rc::new(disk), known, config);
        }
        // a parent is usually the next commit
        let mut loaded: HashMap<String, Rc<Repo>> = HashMap::new();
        for (i, commit) in commits.iter().enumerate() {
            let after = match loaded.remove(&commit.hash) {
                Some(repo) => repo,
                None => Rc::new(Repo::from_git(root, &commit.hash)?),
            };
            let before = match &commit.parent {
                Some(parent) => match loaded.get(parent) {
                    Some(repo) => repo.clone(),
                    None => {
                        let repo = Rc::new(Repo::from_git(root, parent)?);
                        loaded.insert(parent.clone(), repo.clone());
                        repo
                    }
                },
                None => Rc::new(Repo::new(root, Vec::new())),
            };
            history.add(Some(i), before, after, known, config);
        }
        history.commits = commits;
        Ok(history)
    }

    /// Whether the edits come from more than one place, or one the reader may
    /// not expect.
    pub fn worth_showing(&self) -> bool {
        let sources = self.steps.iter().filter(|s| !s.changes.is_empty());
        sources.count() > 1 || self.unread > 0 || self.commits.iter().any(|c| c.only_old)
    }

    fn add(
        &mut self,
        commit: Option<usize>,
        old: Rc<Repo>,
        new: Rc<Repo>,
        known: &BTreeSet<&String>,
        config: &Config,
    ) {
        let mut changes = diff::compare(&old, &new, config);
        let unreadable: BTreeSet<&String> = [&old, &new]
            .iter()
            .flat_map(|r| r.skipped.iter().map(|(file, _)| file))
            .collect();
        // a file that cannot be read on one side would look added or removed
        changes.retain(|c| {
            let files = [
                c.old.map(|o| &old.defs[o].file),
                c.new.map(|n| &new.defs[n].file),
            ];
            !files.iter().flatten().any(|f| unreadable.contains(f))
        });
        let reported = |dir: &String| {
            let mut known = known.iter();
            known.any(|k| dir == *k || dir.starts_with(&format!("{k}/")))
        };
        let absent = [(&old, &new), (&new, &old)].iter().any(|(a, b)| {
            let gone = a.absent.iter().filter(|s| !b.absent.contains(s));
            gone.map(|(dir, _)| dir)
                .any(|dir| !reported(dir) && (old.imports_from(dir) || new.imports_from(dir)))
        });
        if absent || !unreadable.is_empty() {
            self.unread += 1;
        }
        self.steps.push(Step {
            commit,
            old,
            new,
            changes,
        });
    }

    /// The commits that touched the parts of a change that matter, newest
    /// first; `None` stands for uncommitted edits.
    pub fn of(&self, old: &Repo, new: &Repo, cause: &Cause) -> Vec<Option<&Commit>> {
        let change = cause.change;
        // where the definition was, at any step
        let mut keys: BTreeSet<Key> = change.new.map(|n| key(new, n)).into_iter().collect();
        keys.extend(change.old.map(|o| key(old, o)));
        let all = change.status == Status::Added;
        let found = self.touching(keys, all, |c| touches(c, cause));
        if !found.is_empty() {
            return found;
        }
        // a call can change only because the task was moved and edited, in
        // commits that each leave the call alone
        let Some((id, steps)) = change.new.zip(cause.parts.get("body")) else {
            return found;
        };
        let nodes = new.defs[id].nodes.iter().enumerate();
        let callees = nodes
            .filter(|(_, node)| steps.contains(&node.name))
            .filter_map(|(i, _)| Some(key(new, new.callee(id, i)?)))
            .collect();
        self.touching(callees, true, |c| c.effect == Effect::Results)
    }

    /// The commits with an edit that matters to any of some definitions,
    /// followed back through moves. `moves` is whether those matter too.
    fn touching(
        &self,
        mut keys: BTreeSet<Key>,
        moves: bool,
        matters: impl Fn(&Change) -> bool,
    ) -> Vec<Option<&Commit>> {
        let mut found = Vec::new();
        for step in &self.steps {
            let mut touched = false;
            for c in &step.changes {
                let before = c.old.map(|o| key(&step.old, o));
                let after = c.new.map(|n| key(&step.new, n));
                if ![&before, &after]
                    .into_iter()
                    .flatten()
                    .any(|k| keys.contains(k))
                {
                    continue;
                }
                touched |= match c.status {
                    Status::Added | Status::Removed => true,
                    Status::Moved | Status::Renamed => moves || matters(c),
                    Status::Modified => matters(c),
                };
                keys.extend(before);
                keys.extend(after);
            }
            if touched {
                found.push(step.commit.map(|i| &self.commits[i]));
            }
        }
        found
    }
}

/// Whether an earlier change edits any of the parts that matter.
fn touches(step: &Change, cause: &Cause) -> bool {
    if cause.parts.is_empty() {
        return step.effect == Effect::Results;
    }
    step.parts.iter().any(|part| {
        cause.parts.get(part.section.as_str()).is_some_and(|names| {
            names.is_empty() || part.entries.iter().any(|(n, _)| names.contains(n))
        })
    })
}
