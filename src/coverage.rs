//! `sprocket test` definitions: YAML files beside a document, or in a `test`
//! directory beside it, mapping task and workflow names to tests.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use crate::config::Config;
use crate::repo::{DefId, Repo};

#[derive(Clone, Debug)]
pub struct Test {
    pub target: DefId,
    pub name: String,
    pub tags: Vec<String>,
    /// The YAML file, as a repo path.
    pub file: String,
    /// What runs all the tests of its target, from the repo root.
    pub command: String,
}

#[derive(Deserialize)]
struct Definition {
    name: String,
    #[serde(default)]
    tags: Vec<String>,
}

/// Every test in the repo, and the test files that could not be used.
pub fn load(repo: &Repo, config: &Config) -> (Vec<Test>, Vec<(String, String)>) {
    let mut tests = Vec::new();
    let mut problems = Vec::new();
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
            for (target, definitions) in targets {
                let found = repo
                    .defs
                    .iter()
                    .position(|d| d.file == *file && d.name == target && d.kind.callable());
                let Some(id) = found else {
                    problems.push((yaml.clone(), format!("no task or workflow `{target}`")));
                    continue;
                };
                tests.extend(definitions.into_iter().map(|d| {
                    Test {
                        target: id,
                        name: d.name,
                        tags: d.tags,
                        file: yaml.clone(),
                        command: config
                            .test_command
                            .replace("{file}", file)
                            .replace("{target}", &target),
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
