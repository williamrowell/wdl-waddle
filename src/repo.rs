//! All WDL documents of a repository, from disk or from a git revision, with
//! calls and type names resolved across imports.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use crate::model::{Def, Document, ImportNames, Kind, NodeKind, Ref};

pub type DefId = usize;

/// One `call` statement.
#[derive(Clone, Copy, Debug)]
pub struct Call {
    pub from: DefId,
    /// Index into the caller's [`Def::nodes`].
    pub node: usize,
    /// `None` when the import is outside the repo or the target is missing.
    pub to: Option<DefId>,
}

pub struct Repo {
    pub root: PathBuf,
    pub docs: BTreeMap<String, Document>,
    pub defs: Vec<Def>,
    pub calls: Vec<Call>,
    /// `(user, struct or enum)`
    pub type_uses: Vec<(DefId, DefId)>,
    /// Files left out, and why.
    pub skipped: Vec<(String, String)>,
    /// Submodules whose files are not in this clone, and the commit wanted.
    pub absent: Vec<(String, String)>,
    callee: HashMap<(DefId, usize), DefId>,
    by_name: HashMap<(String, String), Vec<DefId>>,
    /// Per definition, its inputs and variables that only set resources.
    resource_only: Vec<HashSet<String>>,
    /// `owner/name` of the git remotes: URLs into them are local files.
    remotes: Vec<String>,
}

/// `owner/name` at the end of a git remote URL.
fn remote_name(url: &str) -> Option<String> {
    let url = url.trim_end_matches('/').trim_end_matches(".git");
    let mut parts = url.rsplit(['/', ':']);
    let (name, owner) = (parts.next()?, parts.next()?);
    Some(format!("{owner}/{name}").to_lowercase())
}

/// The path a raw GitHub URL names in one of `remotes`, if it follows a
/// branch. A tag or commit is a fixed copy, not the files here.
fn local_path(url: &str, remotes: &[String]) -> Option<String> {
    let rest = url.strip_prefix("https://raw.githubusercontent.com/")?;
    let mut parts = rest.splitn(3, '/');
    let repo = format!("{}/{}", parts.next()?, parts.next()?).to_lowercase();
    if !remotes.contains(&repo) {
        return None;
    }
    let rest = parts.next()?;
    let (branch, path) = match rest.strip_prefix("refs/") {
        Some(rest) => rest.strip_prefix("heads/")?.split_once('/')?,
        None => rest.split_once('/')?,
    };
    let commit = branch.len() >= 7 && branch.chars().all(|c| c.is_ascii_hexdigit());
    let version = branch
        .trim_start_matches('v')
        .starts_with(|c: char| c.is_ascii_digit());
    (!commit && !version).then(|| path.to_string())
}

/// The git repository around `dir`, or `dir` itself.
pub fn find_root(dir: &Path) -> Result<PathBuf> {
    let dir = dir
        .canonicalize()
        .with_context(|| format!("no such directory: {}", dir.display()))?;
    Ok(git(&dir, &["rev-parse", "--show-toplevel"])
        .map(|out| PathBuf::from(out.trim_end()))
        .unwrap_or(dir))
}

pub(crate) fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .context("could not run git")?;
    if !out.status.success() {
        bail!("git: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The WDL files of a commit, with those of its submodules where this clone
/// has them; `absent` gets the rest.
fn read_tree(
    root: &Path,
    prefix: &str,
    commit: &str,
    files: &mut Vec<(String, String)>,
    absent: &mut Vec<(String, String)>,
) -> Result<()> {
    let mut blobs = Vec::new();
    let listing = git(root, &["ls-tree", "-r", "-z", "--full-tree", commit])?;
    for entry in listing.split('\0') {
        let Some((about, name)) = entry.split_once('\t') else {
            continue;
        };
        let full = format!("{prefix}{name}");
        // the disk walk skips hidden directories too
        if name.split('/').any(|part| part.starts_with('.')) {
            continue;
        }
        if let Some(commit) = about.strip_prefix("160000 commit ") {
            let checkout = root.join(name);
            let has = checkout.join(".git").exists()
                && git(
                    &checkout,
                    &["cat-file", "-e", &format!("{commit}^{{commit}}")],
                )
                .is_ok();
            if has {
                read_tree(&checkout, &format!("{full}/"), commit, files, absent)?;
            } else {
                absent.push((full, commit.to_string()));
            }
        } else if name.ends_with(".wdl") {
            let blob = about.rsplit(' ').next().unwrap_or_default();
            blobs.push((full, blob.to_string()));
        }
    }
    let sources = read_blobs(root, blobs.iter().map(|(_, blob)| blob.as_str()))?;
    files.extend(blobs.into_iter().map(|(name, _)| name).zip(sources));
    Ok(())
}

/// The contents of git objects, read by one process.
fn read_blobs<'a>(root: &Path, blobs: impl Iterator<Item = &'a str>) -> Result<Vec<String>> {
    let wanted: String = blobs.map(|b| format!("{b}\n")).collect();
    let mut child = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("could not run git")?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let count = wanted.lines().count();
    // git stops reading names while nobody reads its output
    let writer = std::thread::spawn(move || stdin.write_all(wanted.as_bytes()));
    let mut out = BufReader::new(child.stdout.take().expect("stdout is piped"));
    let mut sources = Vec::with_capacity(count);
    for _ in 0..count {
        let mut header = String::new();
        out.read_line(&mut header)?;
        // `<object> blob <size>`, the content, and a newline
        let size = header.trim_end().rsplit(' ').next().map(str::parse);
        let Some(Ok(size)) = size else {
            bail!("git: could not read object: {}", header.trim_end());
        };
        let mut content = vec![0; size];
        out.read_exact(&mut content)?;
        out.read_exact(&mut [0])?;
        sources.push(String::from_utf8_lossy(&content).into_owned());
    }
    writer.join().expect("the writer does not panic")?;
    child.wait()?;
    Ok(sources)
}

/// The submodules that are not checked out, at any depth.
fn find_absent(root: &Path, prefix: &str, absent: &mut Vec<(String, String)>) {
    let modules = git(
        root,
        &["config", "-f", ".gitmodules", "--get-regexp", r"\.path$"],
    );
    for line in modules.unwrap_or_default().lines() {
        let Some((_, path)) = line.split_once(' ') else {
            continue;
        };
        // `.gitmodules` can still list one that was removed
        let Ok(commit) = git(root, &["rev-parse", "--verify", &format!(":{path}")]) else {
            continue;
        };
        let full = format!("{prefix}{path}");
        let checkout = root.join(path);
        // a clone that failed partway leaves only `.git`
        let has_files = std::fs::read_dir(&checkout)
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| entry.file_name() != ".git");
        if has_files {
            find_absent(&checkout, &format!("{full}/"), absent);
        } else {
            absent.push((full, commit.trim().to_string()));
        }
    }
}

/// The last commit two branches share; an empty name means `HEAD`.
pub fn merge_base(root: &Path, a: &str, b: &str) -> Result<String> {
    let base = git(root, &["merge-base", "--end-of-options", a, b])
        .with_context(|| format!("no common commit for `{a}` and `{b}`"))?;
    Ok(base.trim().to_string())
}

impl Repo {
    /// The files on disk, honouring `.gitignore`.
    pub fn from_disk(root: &Path) -> Result<Self> {
        let mut files = Vec::new();
        for entry in ignore::WalkBuilder::new(root).build() {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "wdl") && path.is_file() {
                let name = path
                    .strip_prefix(root)?
                    .to_string_lossy()
                    .replace('\\', "/");
                let source = std::fs::read_to_string(path)
                    .with_context(|| format!("could not read {name}"))?;
                files.push((name, source));
            }
        }
        let mut repo = Self::new(root, files);
        find_absent(root, "", &mut repo.absent);
        Ok(repo)
    }

    /// The files as of a git revision.
    pub fn from_git(root: &Path, revision: &str) -> Result<Self> {
        let commit = git(
            root,
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{revision}^{{commit}}"),
            ],
        )
        .with_context(|| format!("unknown revision `{revision}`"))?;
        let mut files = Vec::new();
        let mut absent = Vec::new();
        read_tree(root, "", commit.trim(), &mut files, &mut absent)?;
        let mut repo = Self::new(root, files);
        repo.absent = absent;
        Ok(repo)
    }

    pub fn new(root: &Path, files: Vec<(String, String)>) -> Self {
        let mut repo = Repo {
            root: root.to_path_buf(),
            docs: BTreeMap::new(),
            defs: Vec::new(),
            calls: Vec::new(),
            type_uses: Vec::new(),
            skipped: Vec::new(),
            absent: Vec::new(),
            callee: HashMap::new(),
            by_name: HashMap::new(),
            resource_only: Vec::new(),
            remotes: git(root, &["config", "--get-regexp", r"^remote\..*\.url$"])
                .unwrap_or_default()
                .lines()
                .filter_map(|l| remote_name(l.split_once(' ')?.1))
                .collect(),
        };
        for (name, source) in files {
            match Document::parse(&name, source) {
                Ok(mut doc) => {
                    for import in doc.imports.iter_mut().filter(|i| i.file.is_none()) {
                        import.file = local_path(&import.source, &repo.remotes);
                    }
                    repo.docs.insert(name, doc);
                }
                Err(e) => repo.skipped.push((name, e.to_string())),
            }
        }
        repo.skipped.sort();
        for doc in repo.docs.values() {
            for def in &doc.defs {
                let key = (def.file.clone(), def.name.clone());
                repo.by_name.entry(key).or_default().push(repo.defs.len());
                repo.defs.push(def.clone());
            }
        }
        repo.resolve();
        repo
    }

    fn resolve(&mut self) {
        let mut calls = Vec::new();
        let mut type_uses = Vec::new();
        for (id, def) in self.defs.iter().enumerate() {
            for (i, node) in def.nodes.iter().enumerate() {
                if let NodeKind::Step { target, .. } = &node.kind {
                    let to = self.resolve_call(&def.file, target);
                    calls.push(Call {
                        from: id,
                        node: i,
                        to,
                    });
                }
            }
            for name in &def.types {
                let found = match name.strip_prefix('.') {
                    Some(name) => self
                        .lookup(&def.file, name, false)
                        .filter(|t| self.defs[*t].kind == Kind::Enum),
                    None => self.lookup(&def.file, name, false),
                };
                type_uses.extend(found.filter(|t| *t != id).map(|t| (id, t)));
            }
        }
        type_uses.sort_unstable();
        type_uses.dedup();
        self.callee = calls
            .iter()
            .filter_map(|c| Some(((c.from, c.node), c.to?)))
            .collect();
        self.calls = calls;
        self.type_uses = type_uses;
        let mut found = vec![None; self.defs.len()];
        for id in 0..self.defs.len() {
            self.find_resource_only(id, &mut found);
        }
        self.resource_only = found.into_iter().map(Option::unwrap_or_default).collect();
    }

    /// In a workflow, a value only sets resources if everything that reads it
    /// is an input that only sets resources.
    fn find_resource_only(&self, id: DefId, found: &mut Vec<Option<HashSet<String>>>) {
        if found[id].is_some() {
            return;
        }
        let def = &self.defs[id];
        found[id] = Some(def.resource_only.clone()); // also ends recursion
        if def.kind != Kind::Workflow {
            return;
        }
        let mut data = vec![false; def.nodes.len()];
        let mut resources = vec![false; def.nodes.len()];
        let mark = |refs: &[Ref], set: &mut Vec<bool>| refs.iter().for_each(|r| set[r.node] = true);
        for (i, node) in def.nodes.iter().enumerate() {
            mark(&node.control, &mut data);
            match &node.kind {
                NodeKind::Step { args, .. } => {
                    let callee = self.callee(id, i);
                    if let Some(c) = callee {
                        self.find_resource_only(c, found);
                    }
                    let only = callee.and_then(|c| found[c].as_ref());
                    for a in args {
                        let resource = only.is_some_and(|only| only.contains(&a.name));
                        mark(&a.refs, if resource { &mut resources } else { &mut data });
                    }
                }
                NodeKind::Output | NodeKind::Scatter => mark(&node.refs, &mut data),
                NodeKind::Input | NodeKind::Variable => {}
            }
        }
        for set in [&mut data, &mut resources] {
            loop {
                let before = set.clone();
                for (i, node) in def.nodes.iter().enumerate() {
                    if before[i] && matches!(node.kind, NodeKind::Input | NodeKind::Variable) {
                        mark(&node.refs, set);
                    }
                }
                if *set == before {
                    break;
                }
            }
        }
        let names = |keep: &dyn Fn(usize) -> bool| -> HashSet<String> {
            let values = def.nodes.iter().enumerate().filter(|(i, n)| {
                matches!(n.kind, NodeKind::Input | NodeKind::Variable) && keep(*i)
            });
            values.map(|(_, n)| n.name.clone()).collect()
        };
        found[id] = Some(&names(&|i| resources[i] && !data[i]) - &names(&|i| data[i]));
    }

    /// Whether an input or variable of `def` only sets resources.
    pub fn only_resources(&self, def: DefId, name: &str) -> bool {
        self.resource_only[def].contains(name)
    }

    /// What a call step runs, if it is in the repo.
    pub fn callee(&self, caller: DefId, node: usize) -> Option<DefId> {
        self.callee.get(&(caller, node)).copied()
    }

    /// Whether something in the repo calls it. Always so for a workflow, which
    /// can be run by itself, and for a type.
    pub fn called(&self, id: DefId) -> bool {
        self.defs[id].kind != Kind::Task || self.calls.iter().any(|c| c.to == Some(id))
    }

    fn resolve_call(&self, file: &str, target: &[String]) -> Option<DefId> {
        let (name, namespaces) = target.split_last()?;
        let mut file = file;
        for ns in namespaces {
            let imports = &self.docs.get(file)?.imports;
            let import = imports.iter().find(|i| i.namespace.as_ref() == Some(ns))?;
            file = import.file.as_ref()?;
        }
        self.lookup(file, name, true)
    }

    /// Whether `file` belongs to a submodule that is not in this clone.
    pub fn is_absent(&self, file: &str) -> bool {
        self.absent.iter().any(|(dir, _)| {
            file.strip_prefix(dir.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
        })
    }

    /// Submodules that something imports from, but whose files are missing.
    pub fn unseen(&self) -> impl Iterator<Item = &String> {
        let dirs = self.absent.iter().map(|(dir, _)| dir);
        dirs.filter(|dir| self.imports_from(dir))
    }

    /// Whether anything imports from a directory.
    pub fn imports_from(&self, dir: &str) -> bool {
        let mut imports = self.docs.values().flat_map(|d| &d.imports);
        imports.any(|i| {
            i.file
                .as_ref()
                .is_some_and(|f| Path::new(f).starts_with(dir))
        })
    }

    /// Why a call that resolves to nothing is wrong, unless the answer lies
    /// outside the repo.
    pub fn missing_target(&self, file: &str, target: &[String]) -> Option<String> {
        let (name, namespaces) = target.split_last()?;
        let mut file = file;
        for ns in namespaces {
            let imports = &self.docs.get(file)?.imports;
            let Some(import) = imports.iter().find(|i| i.namespace.as_ref() == Some(ns)) else {
                return Some(format!("nothing is imported as `{ns}`"));
            };
            file = import.file.as_ref()?;
            if !self.docs.contains_key(file) {
                let unreadable = self.skipped.iter().any(|(f, _)| f == file);
                return (!unreadable && !self.is_absent(file))
                    .then(|| format!("{file} doesn't exist"));
            }
        }
        let outside = self.docs.get(file)?.imports.iter().any(|i| {
            let here = i.file.as_ref().is_some_and(|f| self.docs.contains_key(f));
            !here && !matches!(i.names, ImportNames::Types(_))
        });
        (!outside).then(|| format!("{file} has no task or workflow `{name}`"))
    }

    /// Whether `name` is a struct or enum in `file`.
    pub fn is_type(&self, file: &str, name: &str) -> bool {
        self.type_named(file, name).is_some()
    }

    /// The struct or enum called `name` in `file`.
    pub fn type_named(&self, file: &str, name: &str) -> Option<DefId> {
        self.lookup(file, name, false)
    }

    /// Tasks and workflows that use a struct or enum, through others or not.
    pub fn type_users(&self, id: DefId) -> Vec<DefId> {
        let mut seen: HashSet<DefId> = [id].into();
        let mut todo = vec![id];
        while let Some(id) = todo.pop() {
            for (user, _) in self.type_uses.iter().filter(|(_, t)| *t == id) {
                if seen.insert(*user) {
                    todo.push(*user);
                }
            }
        }
        let callable = |id: &DefId| self.defs[*id].kind.callable();
        let mut users: Vec<DefId> = seen.into_iter().filter(callable).collect();
        users.sort_unstable();
        users
    }

    /// What an unqualified name means in `file`: its own definition, or one
    /// its imports bring into scope.
    fn lookup(&self, file: &str, name: &str, callable: bool) -> Option<DefId> {
        self.lookup_from(file, name, callable, &mut HashSet::new())
    }

    fn lookup_from(
        &self,
        file: &str,
        name: &str,
        callable: bool,
        seen: &mut HashSet<(String, String)>,
    ) -> Option<DefId> {
        if !seen.insert((file.to_string(), name.to_string())) {
            return None; // an import cycle
        }
        if let Some(ids) = self.by_name.get(&(file.to_string(), name.to_string())) {
            let found = ids
                .iter()
                .find(|id| self.defs[**id].kind.callable() == callable);
            if let Some(id) = found {
                return Some(*id);
            }
        }
        self.docs.get(file)?.imports.iter().find_map(|import| {
            let renamed = |names: &[(String, String)]| {
                names
                    .iter()
                    .find(|(_, local)| local == name)
                    .map(|(original, _)| original.clone())
            };
            let original = match &import.names {
                ImportNames::Types(_) if callable => return None,
                ImportNames::Types(aliases) => match renamed(aliases) {
                    Some(original) => original,
                    // renamed away: the old name is not in scope
                    None if aliases.iter().any(|(original, _)| original == name) => return None,
                    None => name.to_string(),
                },
                ImportNames::All => name.to_string(),
                ImportNames::Members(members) => renamed(members)?,
            };
            self.lookup_from(import.file.as_ref()?, &original, callable, seen)
        })
    }

    /// Definitions called `name`, or `file.wdl:name` when one name has several.
    pub fn named(&self, selector: &str) -> Vec<DefId> {
        let (file, name) = match selector.rsplit_once(':') {
            Some((file, name)) => (Some(file), name),
            None => (None, selector),
        };
        let in_file =
            |f: &str| file.is_none_or(|want| f == want || f.ends_with(&format!("/{want}")));
        (0..self.defs.len())
            .filter(|id| self.defs[*id].name == name && in_file(&self.defs[*id].file))
            .collect()
    }

    /// Workflows that nothing in the repo calls.
    pub fn entry_points(&self) -> Vec<DefId> {
        let called: HashSet<DefId> = self.calls.iter().filter_map(|c| c.to).collect();
        (0..self.defs.len())
            .filter(|id| self.defs[*id].kind == Kind::Workflow && !called.contains(id))
            .collect()
    }

    /// `ids` and everything that calls them, directly or not.
    pub fn with_callers(&self, ids: impl IntoIterator<Item = DefId>) -> HashSet<DefId> {
        let mut found: HashSet<DefId> = ids.into_iter().collect();
        let mut todo: Vec<DefId> = found.iter().copied().collect();
        while let Some(id) = todo.pop() {
            for call in self.calls.iter().filter(|c| c.to == Some(id)) {
                if found.insert(call.from) {
                    todo.push(call.from);
                }
            }
        }
        found
    }
}
