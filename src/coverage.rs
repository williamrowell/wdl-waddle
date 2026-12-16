//! `sprocket test` definitions: YAML files beside a document, or in a `test`
//! directory beside it, mapping task and workflow names to tests.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use crate::config::{Config, quote};
use crate::repo::{DefId, Repo};

#[derive(Clone, Debug)]
pub struct Test {
    pub target: DefId,
    pub name: String,
    pub tags: Vec<String>,
    /// The YAML file, as a repo path.
    pub file: String,
    /// The submodule it is in, if any.
    pub submodule: Option<String>,
    /// As in the file: a list of values for each input.
    pub inputs: serde_json::Value,
    /// The outputs it has assertions about.
    pub checks: Vec<String>,
    /// It has assertions that are programs of their own.
    pub custom: bool,
    /// It is meant to fail, so it may not get to the end.
    pub fails: bool,
    /// What runs all the tests of its target, from the repo root.
    pub target_command: String,
    /// What runs only this one, if the repo has a way to.
    pub command: String,
}

#[derive(Deserialize)]
struct Definition {
    name: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    inputs: serde_json::Value,
    #[serde(default)]
    assertions: serde_json::Value,
}

impl Definition {
    /// The entries of a section of the assertions, apart from empty ones.
    fn asserted(&self, section: &str) -> Vec<String> {
        let entries = self.assertions[section].as_object();
        let entries = entries.into_iter().flatten();
        let full = entries.filter(|(_, v)| v.as_array().is_some_and(|a| !a.is_empty()));
        full.map(|(name, _)| name.clone()).collect()
    }

    fn fails(&self) -> bool {
        let code = self.assertions["exit_code"].as_i64().unwrap_or(0);
        code != 0 || self.assertions["should_fail"] == true
    }
}

/// How to run the tests of one checkout: the repo, or a submodule in it.
struct Workspace {
    /// Its root as a repo path; `None` for the repo itself.
    dir: Option<String>,
    config: Config,
}

impl Workspace {
    /// `file` as seen from its root.
    fn local<'a>(&self, file: &'a str) -> &'a str {
        match &self.dir {
            Some(dir) => file[dir.len()..].trim_start_matches('/'),
            None => file,
        }
    }

    /// `command`, which works in its root, for use in the root of the repo.
    fn command_outside(&self, command: String) -> String {
        match &self.dir {
            Some(dir) => format!("(cd {} && {command})", quote(dir)),
            None => command,
        }
    }
}

/// The innermost submodule that holds `file`.
fn submodule(root: &Path, file: &str) -> Option<String> {
    let dirs = Path::new(file).ancestors().skip(1);
    let mut dirs = dirs.filter(|d| !d.as_os_str().is_empty());
    let dir = dirs.find(|d| root.join(d).join(".git").exists())?;
    Some(dir.to_string_lossy().replace('\\', "/"))
}

/// Every test in the repo, and the test files that could not be used.
pub fn load(repo: &Repo, config: Config) -> (Vec<Test>, Vec<(String, String)>) {
    let mut tests = Vec::new();
    let mut problems = Vec::new();
    let mut workspaces = vec![Workspace { dir: None, config }];
    for file in repo.docs.keys() {
        for yaml in candidates(file) {
            let Ok(text) = std::fs::read_to_string(repo.root.join(&yaml)) else {
                continue;
            };
            let targets: BTreeMap<String, Vec<Definition>> = match serde_saphyr::from_str(&text) {
                Ok(targets) => targets,
                Err(e) => {
                    problems.push((
                        yaml,
                        e.to_string().lines().next().unwrap_or_default().to_string(),
                    ));
                    continue;
                }
            };
            let dir = submodule(&repo.root, file);
            let found = workspaces.iter().position(|w| w.dir == dir);
            let found = found.unwrap_or_else(|| {
                let root = repo.root.join(dir.as_deref().unwrap_or_default());
                let config = Config::load(&root).unwrap_or_else(|e| {
                    let dir = dir.clone().unwrap_or_default();
                    problems.push((dir, format!("settings not used: {e:#}")));
                    Config::default()
                });
                workspaces.push(Workspace { dir, config });
                workspaces.len() - 1
            });
            let workspace = &workspaces[found];
            let local = workspace.local(file);
            for (target, definitions) in targets {
                let found = repo
                    .defs
                    .iter()
                    .position(|d| d.file == *file && d.name == target && d.kind.callable());
                let Some(id) = found else {
                    problems.push((yaml.clone(), format!("no task or workflow `{target}`")));
                    continue;
                };
                let config = &workspace.config;
                tests.extend(definitions.into_iter().map(|d| {
                    Test {
                        target: id,
                        file: yaml.clone(),
                        submodule: workspace.dir.clone(),
                        target_command: workspace
                            .command_outside(config.test_command(local, &target)),
                        command: workspace
                            .command_outside(config.single_test_command(local, &target, &d.name)),
                        checks: d.asserted("outputs"),
                        custom: d.assertions["custom"].is_object(),
                        fails: d.fails(),
                        name: d.name,
                        tags: d.tags,
                        inputs: d.inputs,
                    }
                }));
            }
        }
    }
    (tests, problems)
}

/// Where sprocket looks for the tests of `file`.
fn candidates(file: &str) -> Vec<String> {
    let path = Path::new(file);
    let nested = path
        .with_file_name("test")
        .join(path.file_name().unwrap_or_default());
    [path.to_path_buf(), nested]
        .iter()
        .flat_map(|p| ["yaml", "yml"].map(|ext| p.with_extension(ext)))
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .collect()
}
