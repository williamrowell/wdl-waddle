//! A repo's settings, from `.waddle.toml` at its root.

use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

const FILE: &str = ".waddle.toml";

/// For `--help`. The values are the defaults.
pub const HELP: &str = "\
Settings:
  A `.waddle.toml` at the root of the repository can set these, shown with
  their defaults:

    # what `impact` prints to run the tests of one target, from the root.
    # {file} is the path of the WDL file, {target} the task or workflow
    test-command = \"sprocket test {file} --exact --target {target}\"

    # how much of two definitions must be the same, from 0 to 1, for one to be
    # the other renamed, or moved to another file under the same name
    rename-similarity = 0.7
    move-similarity = 0.5";

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Config {
    /// What runs the tests of one target, from the repo root. `{file}` and
    /// `{target}` are filled in.
    pub test_command: String,
    /// The share of lines that a removed and an added definition must have in
    /// common to be one that was renamed. Different tasks of one pipeline
    /// were seen to share up to 0.62; ones renamed and edited, 0.77 or more.
    pub rename_similarity: f64,
    /// The same for one that kept its name and changed file.
    pub move_similarity: f64,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            test_command: "sprocket test {file} --exact --target {target}".to_string(),
            rename_similarity: 0.7,
            move_similarity: 0.5,
        }
    }
}

impl Config {
    pub fn load(root: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(root.join(FILE)) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).context(format!("could not read {FILE}")),
        };
        let config: Config = toml::from_str(&text).with_context(|| format!("in {FILE}"))?;
        for (name, value) in [
            ("rename-similarity", config.rename_similarity),
            ("move-similarity", config.move_similarity),
        ] {
            if !(0.0..=1.0).contains(&value) {
                bail!("in {FILE}: {name} must be between 0 and 1");
            }
        }
        Ok(config)
    }
}
