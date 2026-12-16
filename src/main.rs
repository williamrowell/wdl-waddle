use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::ExitCode;

use anstream::{ColorChoice, eprintln, print, println};
use anyhow::{Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use serde_json::{Value, json};

use waddle::blame::{self, Blame, Cause};
use waddle::broken::Broken;
use waddle::config::{self, Config};
use waddle::containers::{self, Image};
use waddle::coverage::{self, Test};
use waddle::diff::{self, Change, Effect, Touched};
use waddle::exercise::{self, Exercise};
use waddle::flow::{Flow, Seeds, Taint, Tracer};
use waddle::history::{Commit, History};
use waddle::model::{Def, Kind, Port};
use waddle::reach::{Reach, Reason, Side, Verdict};
use waddle::repo::{DefId, Repo, find_root, merge_base};
use waddle::style::{self, BAD, GOOD, KIND, MATCH, NAME, PLACE, SECTION, WARN, paint};
use waddle::why::{self, Layout, Via, What};
use waddle::{broken, json, search};

/// With the commit it was built from.
const VERSION: &str = env!("WADDLE_VERSION");

/// Find, search, diff and trace the impact of changes in WDL workflows.
#[derive(Parser)]
#[command(version = VERSION, after_long_help = config::HELP)]
struct Cli {
    /// Directory to look in [default: the git repository around the current one]
    #[arg(short = 'C', long, global = true, value_name = "DIR")]
    root: Option<PathBuf>,
    /// Output as JSON
    #[arg(long, global = true)]
    json: bool,
    /// When to colour text output
    #[arg(long, global = true, value_name = "WHEN", default_value = "auto")]
    color: Color,
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, ValueEnum)]
enum Color {
    Auto,
    Always,
    Never,
}

#[derive(Subcommand)]
enum Command {
    /// List tasks, workflows, structs and enums
    List {
        /// Only files whose path contains this
        path: Option<String>,
        /// Show inputs and outputs
        #[arg(short, long)]
        long: bool,
        /// Leave out tasks that nothing in the repository calls
        #[arg(long)]
        called: bool,
    },
    /// Find definitions, steps, inputs and outputs by name
    ///
    /// An exact match wins; otherwise any name containing the text. `*`
    /// matches anything.
    Find {
        #[arg(required = true)]
        names: Vec<String>,
        /// Only these kinds
        #[arg(short, long, value_parser = ["task", "workflow", "struct", "enum", "step", "input", "output", "member"])]
        kind: Vec<String>,
        /// Print the source of matching definitions
        #[arg(short, long)]
        show: bool,
    },
    /// Search text, showing the task and section of each match
    Grep {
        /// A regular expression
        pattern: String,
        /// Only these sections
        #[arg(long = "in", value_name = "SECTION", value_parser = clap::builder::PossibleValuesParser::new(search::SECTIONS))]
        sections: Vec<String>,
        #[arg(short, long)]
        ignore_case: bool,
        /// Match the pattern literally
        #[arg(short = 'F', long)]
        fixed_strings: bool,
    },
    /// Show what calls a task or workflow, or uses a struct or enum
    Callers {
        /// A name, or `file.wdl:name`
        name: String,
    },
    /// Show what changed, by definition and section
    Diff {
        /// A revision to compare the files on disk with, `A..B`, or `A...B`
        /// for what B changed since it left A
        #[arg(default_value = "HEAD")]
        revisions: String,
        /// Leave out changes with a weaker effect than this
        #[arg(long, value_name = "EFFECT")]
        min: Option<Min>,
        /// Leave out tasks that nothing in the repository calls
        #[arg(long)]
        called: bool,
    },
    /// Trace a change to downstream steps, final outputs and tests
    #[command(after_long_help = config::HELP)]
    Impact {
        /// A task or workflow name, or `file.wdl:name`
        #[arg(required_unless_present = "diff", conflicts_with = "diff")]
        name: Option<String>,
        /// Trace what changed: since a revision, from A to B (`A..B`), or on
        /// branch B since it left A (`A...B`) [default: HEAD]
        #[arg(long, value_name = "REVISIONS", num_args = 0..=1, default_missing_value = "HEAD")]
        diff: Option<String>,
        /// Leave out changes with a weaker effect than this
        #[arg(long, value_name = "EFFECT", requires = "diff")]
        min: Option<Min>,
        /// Leave out tasks that nothing in the repository calls
        #[arg(long, requires = "diff")]
        called: bool,
        /// Leave out the steps
        #[arg(short, long)]
        summary: bool,
        /// List every affected output and test
        #[arg(short, long)]
        all: bool,
        /// Print only the commands that run the relevant tests, or the tests
        /// themselves with `--json`
        #[arg(long)]
        tests: bool,
    },
    /// Show what a workflow output depends on
    Why {
        /// `output`, `workflow.output` or `file.wdl:workflow.output`
        output: String,
        /// Show only how this task or workflow reaches it
        #[arg(long, value_name = "NAME")]
        from: Option<String>,
        /// List every workflow input it depends on
        #[arg(short, long)]
        all: bool,
    },
    /// Show which edits can have changed a workflow output
    Blame {
        /// `output`, `workflow.output` or `file.wdl:workflow.output`
        output: String,
        /// A revision to compare the files on disk with, `A..B`, or `A...B`
        /// for what B changed since it left A
        #[arg(default_value = "HEAD")]
        revisions: String,
    },
    /// Show which image each task runs in
    ///
    /// Inputs are taken at their defaults. Parts that are only known at run
    /// time are left as `~{...}`.
    Containers {
        /// Only images, version comments or tasks that match this regular expression
        pattern: Option<String>,
        /// Leave out tasks that nothing in the repository calls
        #[arg(long)]
        called: bool,
    },
    /// Show which tasks and workflows have sprocket tests
    Tests {
        /// Only those without any
        #[arg(long)]
        missing: bool,
        /// Show what the tests leave out: branches not taken, outputs not
        /// checked and inputs not varied. Worked out without running them
        #[arg(long, conflicts_with = "missing")]
        coverage: bool,
        /// Leave out tasks that nothing in the repository calls
        #[arg(long)]
        called: bool,
    },
    /// Print definitions, calls, data flow and tests as JSON
    Graph,
    /// Print instructions for AI agents, in the form of an agent skill
    Skill,
}

#[derive(Clone, Copy, ValueEnum)]
enum Min {
    /// Hide formatting and comments
    Docs,
    /// Hide documentation too
    Resources,
    /// Hide resource settings too
    Results,
}

impl Min {
    fn effect(self) -> Effect {
        match self {
            Min::Docs => Effect::Docs,
            Min::Resources => Effect::Resources,
            // new map entries and a changed struct or enum might change results
            Min::Results => Effect::Additions,
        }
    }
}

fn main() -> ExitCode {
    // die quietly when piped into `head`
    std::panic::set_hook(Box::new(|info| {
        let message = info.to_string();
        if message.contains("Broken pipe") {
            std::process::exit(0);
        }
        eprintln!("{message}");
    }));
    let cli = Cli::parse();
    match cli.color {
        Color::Auto => ColorChoice::Auto,
        Color::Always => ColorChoice::Always,
        Color::Never => ColorChoice::Never,
    }
    .write_global();
    match run(cli) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("{} {e:#}", paint(MATCH, "error:"));
            ExitCode::from(2)
        }
    }
}

/// Returns whether anything was found.
fn run(cli: Cli) -> Result<bool> {
    if matches!(cli.command, Command::Skill) {
        let skill = include_str!("../skills/waddle/SKILL.md");
        let (intro, rest) = skill.split_once("\n## ").expect("the skill has sections");
        println!(
            "{intro}
This was printed by waddle {VERSION}. If `waddle --version` says otherwise,
follow the output of `waddle skill` instead, and suggest updating this file
from it."
        );
        print!("\n## {rest}");
        return Ok(true);
    }
    let root = match &cli.root {
        Some(dir) if !dir.is_dir() => bail!("no such directory: {}", dir.display()),
        Some(dir) => dir.canonicalize()?,
        None => find_root(&std::env::current_dir()?)?,
    };
    let config = Config::load(&root)?;
    let disk = || -> Result<Repo> {
        let repo = Repo::from_disk(&root)?;
        warn_skipped(&repo);
        Ok(repo)
    };
    let emit = |v: Value| println!("{}", serde_json::to_string_pretty(&v).expect("plain JSON"));
    match cli.command {
        Command::List { path, long, called } => {
            let repo = disk()?;
            let mut ids: Vec<DefId> = (0..repo.defs.len())
                .filter(|i| path.as_ref().is_none_or(|p| repo.defs[*i].file.contains(p)))
                .collect();
            if called {
                keep_called(&repo, &mut ids);
            }
            if cli.json {
                emit(ids.iter().map(|i| json::with_ports(&repo, *i)).collect());
            } else {
                list(&repo, &ids, long);
            }
            if ids.is_empty() {
                eprintln!("no WDL definitions found");
            }
            Ok(!ids.is_empty())
        }
        Command::Find { names, kind, show } => {
            let repo = disk()?;
            let mut any = false;
            let mut out = Vec::new();
            for name in &names {
                let found = search::find(&repo, name, &kind);
                if found.is_empty() {
                    eprintln!("nothing named `{name}`");
                }
                any |= !found.is_empty();
                for f in found {
                    let parent = &repo.defs[f.def];
                    let own = parent.name == f.name && parent.line == f.line;
                    if cli.json {
                        out.push(json!({
                            "kind": f.kind, "name": f.name, "file": f.file, "line": f.line,
                            "in": (!own).then(|| json::id_of(&repo, f.def)), "detail": f.detail,
                        }));
                        continue;
                    }
                    let mut text = titled(f.kind, &f.name);
                    if f.kind == "step" && f.detail != f.name {
                        text += &format!(" = {}", f.detail);
                    } else if f.kind != "step" && !f.detail.is_empty() {
                        text += &format!(": {}", f.detail);
                    }
                    if !own {
                        text += &format!("  in {}", titled(parent.kind.as_str(), &parent.name));
                    }
                    println!("{text}  {}", place(&f.file, f.line));
                    if show && own {
                        println!("{}\n", repo.docs[&f.file].text(parent).trim());
                    }
                }
            }
            if cli.json {
                emit(Value::Array(out));
            }
            Ok(any)
        }
        Command::Grep {
            pattern,
            sections,
            ignore_case,
            fixed_strings,
        } => {
            let pattern = if fixed_strings {
                regex::escape(&pattern)
            } else {
                pattern
            };
            let pattern = regex::RegexBuilder::new(&pattern)
                .case_insensitive(ignore_case)
                .build()?;
            let repo = disk()?;
            let hits = search::grep(&repo, &pattern, &sections);
            if cli.json {
                emit(
                    hits.iter()
                        .map(|h| {
                            json!({
                                "file": h.file, "line": h.line, "text": h.text,
                                "in": h.def.map(|d| json::id_of(&repo, d)), "section": h.section,
                            })
                        })
                        .collect(),
                );
            } else {
                print_hits(&repo, &hits, &pattern);
            }
            Ok(!hits.is_empty())
        }
        Command::Callers { name } => {
            let repo = disk()?;
            let id = one(&repo, &name)?;
            if cli.json {
                let mut v = json::def(&repo, id);
                if repo.defs[id].kind.callable() {
                    v["callers"] = json!(json::callers(&repo, id));
                } else {
                    let users = users(&repo, id);
                    v["usedBy"] = users.iter().map(|u| json::def(&repo, *u)).collect();
                }
                emit(v);
            } else {
                println!("{}", label(&repo, id));
                print_callers(&repo, id);
            }
            Ok(true)
        }
        Command::Diff {
            revisions,
            min,
            called,
        } => {
            let diff = Diff::new(&root, &config, &revisions, min, called)?;
            if cli.json {
                emit(
                    json!({"changes": diff.changes_json(false), "broken": diff.broken_json(), "notCompared": diff.not_compared()}),
                );
                return Ok(true);
            }
            diff.print_not_compared();
            if diff.changes.is_empty() && diff.broken.is_empty() {
                println!("no changes to show");
            } else {
                for c in &diff.changes {
                    println!("{}", describe(&diff.old, &diff.new, c));
                }
                print_broken(&diff.new, &diff.broken);
            }
            Ok(true)
        }
        Command::Impact {
            name,
            diff,
            min,
            called,
            summary,
            all,
            tests,
        } => {
            let disk_repo;
            let made;
            let report = if let Some(name) = &name {
                // clap doesn't enforce `requires` on an argument that `name` excludes
                if called || min.is_some() {
                    bail!("--called and --min only work with --diff");
                }
                disk_repo = disk()?;
                let id = one(&disk_repo, name)?;
                if !disk_repo.defs[id].kind.callable() {
                    bail!(
                        "`{name}` is a {}; `waddle callers {name}` shows what uses it",
                        disk_repo.defs[id].kind.as_str()
                    );
                }
                let seeds = Seeds {
                    defs: [(id, Taint::All)].into(),
                    ..Seeds::default()
                };
                Impact::new(&disk_repo, &config, seeds, None)
            } else {
                made = Diff::new(
                    &root,
                    &config,
                    diff.as_deref().unwrap_or("HEAD"),
                    min,
                    called,
                )?;
                let seeds = diff::seeds(&made.old, &made.new, &made.changes);
                Impact::new(&made.new, &config, seeds, Some(&made))
            };
            if tests && cli.json {
                emit(report.tests_json());
            } else if tests {
                report.print_commands();
            } else if cli.json {
                emit(report.json());
            } else {
                report.print(all, summary);
            }
            Ok(true)
        }
        Command::Why { output, from, all } => {
            let repo = disk()?;
            let found = why::outputs(&repo, &output);
            if found.is_empty() {
                bail!("no workflow has an output `{output}`; try `waddle find {output}`");
            }
            let source = from.as_ref().map(|name| one(&repo, name)).transpose()?;
            let mut any = false;
            let mut out = Vec::new();
            for (i, (workflow, output)) in found.iter().enumerate() {
                let layout = Layout::new(&repo, *workflow);
                let path = source.map(|s| layout.path(s, output));
                any |= !matches!(path, Some(None));
                if cli.json {
                    out.push(why_json(&repo, &layout, *workflow, output, path));
                    continue;
                }
                if i > 0 {
                    println!();
                }
                print_output(&repo, *workflow, output);
                match path {
                    Some(Some(path)) => print_path(&layout, &path, 1),
                    Some(None) => {
                        println!("  doesn't depend on {}", from.as_deref().unwrap_or(""));
                    }
                    None => print_why(&repo, &layout, *workflow, output, all),
                }
            }
            if cli.json {
                emit(json!({"outputs": out, "skipped": json::skipped(&repo)}));
            } else {
                print_incomplete(&repo);
            }
            Ok(any)
        }
        Command::Blame { output, revisions } => {
            let diff = Diff::new(&root, &config, &revisions, None, false)?;
            let found = why::outputs(&diff.new, &output);
            if found.is_empty() {
                if !why::outputs(&diff.old, &output).is_empty() {
                    bail!("output `{output}` was removed");
                }
                bail!("no workflow has an output `{output}`; try `waddle find {output}`");
            }
            if !cli.json {
                diff.print_not_compared();
            }
            let (old, new) = (&diff.old, &diff.new);
            let blames: Vec<(Layout, Blame)> = found
                .iter()
                .map(|(workflow, output)| {
                    let layout = Layout::new(new, *workflow);
                    let blame = blame::blame(old, new, &diff.changes, &layout, *workflow, output);
                    (layout, blame)
                })
                .collect();
            let any = (blames.iter()).any(|(_, b)| !b.causes.is_empty() || !b.types.is_empty());
            let history = if blames.iter().any(|(_, b)| !b.causes.is_empty()) {
                let (from, to) = &diff.range;
                Some(History::read(
                    &root,
                    from,
                    to.as_deref(),
                    &diff.not_compared(),
                    &config,
                )?)
            } else {
                None
            };
            let commits = |cause: &Cause| match &history {
                Some(history) => history.of(old, new, cause),
                None => Vec::new(),
            };
            let unread = history.as_ref().map_or(0, |h| h.unread);
            if unread > 0 && !cli.json {
                println!(
                    "{} {} can't be fully read, so commits may be missing below",
                    paint(WARN, "incomplete:"),
                    plural(unread, "commit")
                );
            }
            let mut out = Vec::new();
            for (i, ((workflow, output), (layout, blame))) in found.iter().zip(&blames).enumerate()
            {
                if cli.json {
                    out.push(blame_json(
                        &diff, layout, *workflow, output, blame, &commits,
                    ));
                } else {
                    if i > 0 {
                        println!();
                    }
                    print_output(new, *workflow, output);
                    let show = history.as_ref().is_some_and(History::worth_showing);
                    print_blame(&diff, layout, blame, show.then_some(&commits));
                }
            }
            if cli.json {
                emit(json!({
                    "outputs": out,
                    "broken": diff.broken_json(),
                    "notCompared": diff.not_compared(),
                    "unreadCommits": unread,
                }));
            } else {
                print_broken(&diff.new, &diff.broken);
            }
            Ok(any)
        }
        Command::Containers { pattern, called } => {
            let repo = disk()?;
            let pattern = pattern
                .map(|p| regex::RegexBuilder::new(&p).case_insensitive(true).build())
                .transpose()?;
            let hit = |text: &str| pattern.as_ref().is_none_or(|p| p.is_match(text));
            let (mut images, mut without) = containers::all(&repo);
            images.retain_mut(|image| {
                if !hit(&image.name) {
                    image.tasks.retain(|u| {
                        hit(&repo.defs[u.task].name) || u.note.as_deref().is_some_and(hit)
                    });
                }
                !image.tasks.is_empty()
            });
            without.retain(|t| hit(&repo.defs[*t].name));
            if called {
                let tasks = images.iter().flat_map(|i| &i.tasks).map(|u| u.task);
                let tasks: BTreeSet<DefId> = tasks.chain(without.iter().copied()).collect();
                keep_called(&repo, &mut tasks.into_iter().collect());
                images.retain_mut(|image| {
                    image.tasks.retain(|u| u.called);
                    !image.tasks.is_empty()
                });
                without.retain(|t| repo.called(*t));
            }
            if cli.json {
                emit(containers_json(&repo, &images, &without));
            } else {
                print_containers(&repo, &images, &without);
                print_incomplete(&repo);
            }
            Ok(!images.is_empty() || !without.is_empty())
        }
        Command::Tests {
            missing,
            coverage,
            called,
        } => {
            let repo = disk()?;
            let found = load_tests(&repo, &config);
            let mut ids: Vec<DefId> = (0..repo.defs.len())
                .filter(|i| repo.defs[*i].kind.callable())
                .filter(|i| !missing || found.iter().all(|t| t.target != *i))
                .collect();
            if called {
                keep_called(&repo, &mut ids);
            }
            let of = |id: DefId| found.iter().filter(move |t| t.target == id);
            let exercise = coverage.then(|| exercise::all(&repo, &found));
            if cli.json {
                emit(
                    ids.iter()
                        .map(|i| {
                            let mut v = json::def(&repo, *i);
                            v["tests"] = of(*i).map(|t| json::test(&repo, t)).collect();
                            if let Some(all) = &exercise {
                                v["coverage"] = json::exercise(&repo, *i, &all[*i]);
                            }
                            v
                        })
                        .collect(),
                );
                return Ok(true);
            }
            if found.is_empty() && !missing {
                println!(
                    "no sprocket tests; for tool.wdl, sprocket looks in tool.yaml and test/tool.yaml"
                );
                return Ok(true);
            }
            if let Some(all) = &exercise {
                print_coverage(&repo, &ids, all);
                return Ok(true);
            }
            for id in &ids {
                println!("{}", label(&repo, *id));
                for t in of(*id) {
                    println!("  {}", test_line(t));
                }
            }
            if !missing {
                let tested = ids.iter().filter(|i| of(**i).next().is_some()).count();
                println!("\n{} of {} have tests", paint(NAME, tested), ids.len());
            }
            Ok(true)
        }
        Command::Graph => {
            let repo = disk()?;
            let tests = load_tests(&repo, &config);
            emit(json::graph(&repo, &tests));
            Ok(true)
        }
        Command::Skill => unreachable!("handled above, as it needs no repo"),
    }
}

fn warn_skipped(repo: &Repo) {
    for (file, why) in &repo.skipped {
        eprintln!("{} skipped {file}: {why}", paint(WARN, "warning:"));
    }
    for (dir, _) in &repo.absent {
        eprintln!(
            "{} submodule {dir} isn't checked out; `git submodule update --init --recursive` gets it",
            paint(WARN, "warning:")
        );
    }
}

/// What the tests leave out, for each definition where that is something.
fn print_coverage(repo: &Repo, ids: &[DefId], all: &[Exercise]) {
    let (mut ways, mut taken, mut unknown) = (0, 0, 0);
    let (mut outputs, mut checked, mut unrun, mut full) = (0, 0, 0, 0);
    for &id in ids {
        let (def, e) = (&repo.defs[id], &all[id]);
        let of = |reach| {
            let outcomes = e.branches.iter().flat_map(|b| &b.outcomes);
            outcomes.filter(|(_, r)| *r == reach).count()
        };
        let (yes, maybe) = (of(Reach::Yes), of(Reach::Maybe));
        let total = yes + maybe + of(Reach::No);
        ways += total;
        taken += yes;
        unknown += maybe;
        outputs += def.outputs.len();
        checked += e.checked.len();
        if e.runs == Reach::No {
            unrun += 1;
            println!("{}\n  {}", label(repo, id), paint(WARN, "no test runs it"));
            continue;
        }
        let unchecked: Vec<String> = def.outputs.iter().map(|o| o.name.clone()).collect();
        let unchecked: Vec<String> = unchecked
            .into_iter()
            .filter(|o| !e.checked.contains(o))
            .collect();
        let inputs = !e.never_set.is_empty() || !e.one_value.is_empty();
        if yes == total && unchecked.is_empty() && !inputs {
            full += 1;
            continue;
        }
        println!("{}", label(repo, id));
        if yes < total {
            println!(
                "  {}: {}",
                paint(SECTION, "branches"),
                covered(yes, total, maybe)
            );
            for b in &e.branches {
                let names = |reach| -> Vec<&str> {
                    let outcomes = b.outcomes.iter().filter(|(_, r)| *r == reach);
                    outcomes.map(|(name, _)| *name).collect()
                };
                let mut gaps = Vec::new();
                let (never, unsure) = (names(Reach::No), names(Reach::Maybe));
                if never.len() == b.outcomes.len() {
                    gaps.push("is never reached".to_string());
                } else if !never.is_empty() {
                    gaps.push(format!("is never {}", never.join(" or ")));
                }
                if unsure.len() == b.outcomes.len() {
                    gaps.push("can't be told without a run".to_string());
                } else if !unsure.is_empty() {
                    gaps.push(format!("may or may not be {}", unsure.join(" or ")));
                }
                if !gaps.is_empty() {
                    let place = format!("{}:{}", def.file, b.line);
                    let gaps = gaps.join(", ");
                    println!("    `{}` {gaps}  {}", b.expression, paint(PLACE, place));
                }
            }
        }
        if !unchecked.is_empty() {
            let custom = match e.custom {
                0 => String::new(),
                n => format!(", not counting custom checks in {}", plural(n, "test")),
            };
            println!(
                "  {}: {} of {}{custom}",
                paint(SECTION, "outputs checked"),
                e.checked.len(),
                def.outputs.len()
            );
            println!("    never checked: {}", some(&unchecked, 8));
        }
        if !e.never_set.is_empty() {
            let inputs = some(&e.never_set, 8);
            println!("  {}: {inputs}", paint(SECTION, "inputs never set"));
        }
        if !e.one_value.is_empty() {
            let inputs = e.one_value.iter().map(|(name, v)| format!("{name} = {v}"));
            let inputs = some(&inputs.collect::<Vec<_>>(), 8);
            println!("  {}: {inputs}", paint(SECTION, "inputs that never vary"));
        }
    }
    println!(
        "\n{}: {}",
        paint(NAME, "branches"),
        covered(taken, ways, unknown)
    );
    println!("{}: {checked} of {outputs}", paint(NAME, "outputs checked"));
    println!(
        "{unrun} of {} not run by any test, {full} without gaps",
        ids.len()
    );
}

fn covered(yes: usize, total: usize, maybe: usize) -> String {
    let unknown = if maybe == 0 {
        String::new()
    } else {
        format!(", {maybe} unknown until run")
    };
    format!("{yes} of {total} covered{unknown}")
}

/// Drop the tasks that nothing calls, and say how many.
fn keep_called(repo: &Repo, ids: &mut Vec<DefId>) {
    let before = ids.len();
    ids.retain(|id| repo.called(*id));
    note_uncalled(before - ids.len(), "task", "that nothing here calls");
}

fn note_uncalled(hidden: usize, what: &str, of: &str) {
    if hidden > 0 {
        eprintln!("{} hid {} {of}", paint(WARN, "note:"), plural(hidden, what));
    }
}

fn load_tests(repo: &Repo, config: &Config) -> Vec<Test> {
    let (tests, problems) = coverage::load(repo, config.clone());
    for (file, why) in problems {
        eprintln!("{} {file}: {why}", paint(WARN, "warning:"));
    }
    tests
}

/// Two versions of the repo and what differs between them.
struct Diff {
    range: (String, Option<String>),
    old: Repo,
    new: Repo,
    changes: Vec<Change>,
    broken: Vec<Broken>,
    /// Leave out tasks that nothing calls.
    only_called: bool,
}

impl Diff {
    fn new(
        root: &std::path::Path,
        config: &Config,
        revisions: &str,
        min: Option<Min>,
        only_called: bool,
    ) -> Result<Self> {
        let range = range(root, revisions)?;
        let (old, new) = versions(root, &range)?;
        let mut changes = diff::compare(&old, &new, config);
        if let Some(min) = min {
            diff::keep(&mut changes, min.effect());
        }
        if only_called {
            let before = changes.len();
            // one whose last call was removed still matters
            changes.retain(|c| {
                c.old.is_some_and(|o| old.called(o)) || c.new.is_some_and(|n| new.called(n))
            });
            let hidden = before - changes.len();
            note_uncalled(hidden, "change", "to tasks that nothing here calls");
        }
        let broken = broken::since(&old, &new);
        Ok(Diff {
            range,
            old,
            new,
            changes,
            broken,
            only_called,
        })
    }

    /// The outputs each entry point would lose or gain by this change alone.
    fn reach(&self, change: &Change) -> Vec<(DefId, Vec<String>)> {
        let seeds = diff::seeds(&self.old, &self.new, std::slice::from_ref(change));
        let mut tracer = Tracer::new(&self.new, &seeds);
        let entries = self.new.entry_points().into_iter();
        entries
            .map(|w| (w, tracer.run(w, BTreeSet::new()).outputs.clone()))
            .filter(|(_, outputs)| !outputs.is_empty())
            .collect()
    }

    fn changes_json(&self, reach: bool) -> Vec<Value> {
        let one = |c: &Change| {
            let mut v = json::change(&self.old, &self.new, c);
            if reach {
                let reached = self.reach(c).into_iter().map(|(w, outputs)| {
                    json!({"workflow": json::id_of(&self.new, w), "affectedOutputs": outputs})
                });
                v["reaches"] = reached.collect();
            }
            v
        };
        self.changes.iter().map(one).collect()
    }

    /// Submodules in use that changed, or may have, out of sight.
    fn not_compared(&self) -> BTreeSet<&String> {
        let (old, new) = (&self.old, &self.new);
        let absent = old.absent.iter().chain(&new.absent);
        let mut dirs: BTreeSet<&String> = absent
            .filter(|a| !(old.absent.contains(a) && new.absent.contains(a)))
            .map(|(dir, _)| dir)
            .filter(|dir| old.imports_from(dir) || new.imports_from(dir))
            .collect();
        // one inside another goes without saying
        let all = dirs.clone();
        dirs.retain(|dir| !all.iter().any(|d| dir.starts_with(&format!("{d}/"))));
        dirs
    }

    fn print_not_compared(&self) {
        for dir in self.not_compared() {
            println!(
                "{} {dir}, a submodule this clone doesn't have at both versions",
                paint(WARN, "not compared:")
            );
        }
    }

    fn broken_json(&self) -> Vec<Value> {
        let broken = self.broken.iter();
        broken.map(|b| json::broken(&self.new, b)).collect()
    }
}

/// `A..B`, `A...B`, or `A` against the files on disk.
/// The two revisions to compare; the new one is `None` for the files on disk.
fn range(root: &std::path::Path, revisions: &str) -> Result<(String, Option<String>)> {
    let or_head = |r: &str| if r.is_empty() { "HEAD" } else { r }.to_string();
    Ok(match revisions.split_once("..") {
        Some((a, b)) => match b.strip_prefix('.') {
            Some(b) => {
                let b = or_head(b);
                (merge_base(root, &or_head(a), &b)?, Some(b))
            }
            None => (or_head(a), Some(or_head(b))),
        },
        None => (revisions.to_string(), None),
    })
}

fn versions(root: &std::path::Path, (old, new): &(String, Option<String>)) -> Result<(Repo, Repo)> {
    let old = Repo::from_git(root, old)?;
    let new = match new {
        Some(new) => Repo::from_git(root, new)?,
        None => Repo::from_disk(root)?,
    };
    // a file that cannot be read on one side would look added or removed
    if let Some((file, why)) = old.skipped.iter().chain(&new.skipped).next() {
        bail!("cannot compare: {file}: {why}");
    }
    Ok((old, new))
}

fn one(repo: &Repo, name: &str) -> Result<DefId> {
    let found = repo.named(name);
    match found.as_slice() {
        [id] => Ok(*id),
        [] if !repo.skipped.is_empty() => {
            let files: Vec<&str> = repo.skipped.iter().map(|(f, _)| f.as_str()).collect();
            bail!(
                "nothing defined as `{name}`, unless it is in a file that can't be read: {}",
                files.join(", ")
            )
        }
        [] => bail!("nothing defined as `{name}`; try `waddle find {name}`"),
        many => {
            let options: Vec<String> = many
                .iter()
                .map(|id| format!("\n  {}:{}", repo.defs[*id].file, repo.defs[*id].name))
                .collect();
            bail!(
                "`{name}` is defined more than once; use one of:{}",
                options.concat()
            )
        }
    }
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

fn label(repo: &Repo, id: DefId) -> String {
    let d = &repo.defs[id];
    format!(
        "{}  {}",
        titled(d.kind.as_str(), &d.name),
        place(&d.file, d.line)
    )
}

fn titled(kind: &str, name: &str) -> String {
    format!("{} {}", paint(KIND, kind), paint(NAME, name))
}

fn place(file: &str, line: usize) -> String {
    paint(PLACE, format_args!("{file}:{line}"))
}

fn list(repo: &Repo, ids: &[DefId], long: bool) {
    let mut file = "";
    for id in ids {
        let d = &repo.defs[*id];
        if d.file != file {
            if !file.is_empty() {
                println!();
            }
            file = &d.file;
            println!("{}", paint(NAME.underline(), file));
        }
        println!(
            "  {}  {}",
            titled(d.kind.as_str(), &d.name),
            paint(PLACE, format_args!("{}-{}", d.line, d.end_line))
        );
        if long {
            let port = |p: &Port| {
                let note = if p.required {
                    paint(WARN, "  (required)")
                } else {
                    String::new()
                };
                format!("{}: {}{note}", p.name, p.ty)
            };
            let inputs = if d.kind == Kind::Struct {
                "member"
            } else {
                "input"
            };
            for p in &d.inputs {
                println!("    {} {}", paint(SECTION, inputs), port(p));
            }
            for p in &d.outputs {
                println!("    {} {}", paint(SECTION, "output"), port(p));
            }
        }
    }
}

fn print_hits(repo: &Repo, hits: &[search::Hit], pattern: &regex::Regex) {
    let mut place = None;
    for h in hits {
        let here = (h.file.as_str(), h.def, h.section);
        if place != Some(here) {
            if place.is_some() {
                println!();
            }
            place = Some(here);
            let def = h.def.map_or(String::new(), |d| {
                format!(
                    "{}, ",
                    titled(repo.defs[d].kind.as_str(), &repo.defs[d].name)
                )
            });
            println!(
                "{}  ({def}{})",
                paint(NAME.underline(), &h.file),
                paint(SECTION, h.section)
            );
        }
        let text = pattern.replace_all(&h.text, |m: &regex::Captures| match &m[0] {
            "" => String::new(),
            found => paint(MATCH, found),
        });
        println!("{}: {text}", paint(GOOD, format_args!("{:>6}", h.line)));
    }
}

fn users(repo: &Repo, id: DefId) -> Vec<DefId> {
    repo.type_uses
        .iter()
        .filter(|(_, t)| *t == id)
        .map(|(u, _)| *u)
        .collect()
}

fn print_callers(repo: &Repo, id: DefId) {
    if !repo.defs[id].kind.callable() {
        let users = users(repo, id);
        println!("  used by {}", plural(users.len(), "definition"));
        for u in users {
            println!("    {}", label(repo, u));
        }
        return;
    }
    let calls: Vec<_> = repo.calls.iter().filter(|c| c.to == Some(id)).collect();
    if calls.is_empty() {
        println!("  not called in this repo");
    }
    for c in calls {
        let d = &repo.defs[c.from];
        let node = &d.nodes[c.node];
        let alias = if node.name == repo.defs[id].name {
            String::new()
        } else {
            format!(" as {}", paint(NAME, &node.name))
        };
        println!(
            "  called by {}{alias}  {}",
            titled("workflow", &d.name),
            place(&d.file, node.line)
        );
    }
}

fn describe(old: &Repo, new: &Repo, c: &Change) -> String {
    let what = match (c.new, c.old) {
        (Some(n), _) => label(new, n),
        (None, o) => label(old, o.expect("a side")),
    };
    let status = paint(style::status(c.status), c.status.as_str());
    let mut out = format!("{status} {what}");
    if matches!(c.status, diff::Status::Renamed | diff::Status::Moved) {
        let o = c.old.expect("a rename has an old side");
        out += &format!("\n  was {}:{}", old.defs[o].file, old.defs[o].name);
        if let Some(similarity) = c.similarity {
            out += &format!(" ({:.0}% the same)", similarity * 100.0);
        }
    }
    for p in &c.parts {
        out += &format!("\n  {}", paint(SECTION, &p.section));
        let names = p.names();
        if !names.is_empty() {
            out += &format!(": {}", some(&names, 8));
        }
    }
    let keys = diff::added_keys(old, new, c);
    if !keys.is_empty() {
        out += &format!("\n  {}: {}", paint(SECTION, "new keys"), some(&keys, 8));
    }
    if !c.parts.is_empty() || c.status == diff::Status::Modified {
        out += &format!(
            "\n  => {}",
            paint(style::effect(c.effect), c.effect.describe())
        );
    }
    out
}

/// The first `n` names, and how many more there are.
fn some(names: &[String], n: usize) -> String {
    if names.len() <= n {
        return names.join(", ");
    }
    format!("{} and {} more", names[..n].join(", "), names.len() - n)
}

fn tags(t: &Test) -> String {
    if t.tags.is_empty() {
        String::new()
    } else {
        format!(" [{}]", t.tags.join(", "))
    }
}

fn test_line(t: &Test) -> String {
    format!(
        "{}{}  {}",
        titled("test", &t.name),
        tags(t),
        paint(PLACE, &t.file)
    )
}

fn print_broken(repo: &Repo, broken: &[Broken]) {
    if broken.is_empty() {
        return;
    }
    println!("\n{}", paint(MATCH, "this breaks"));
    for b in broken {
        let d = &repo.defs[b.workflow];
        println!(
            "  {} {}  {}",
            paint(NAME, &b.name),
            b.problem,
            place(&d.file, b.line)
        );
    }
}

/// Files that could not be read, or are not there, can hide calls.
fn print_incomplete(repo: &Repo) {
    if !repo.skipped.is_empty() {
        println!(
            "\n{} can't see into {}",
            paint(WARN, "incomplete:"),
            plural(repo.skipped.len(), "unreadable file")
        );
    }
    for dir in repo.unseen() {
        println!(
            "\n{} can't see into {dir}, a submodule this clone doesn't have",
            paint(WARN, "incomplete:")
        );
    }
}

fn print_containers(repo: &Repo, images: &[Image], without: &[DefId]) {
    for (i, image) in images.iter().enumerate() {
        if i > 0 {
            println!();
        }
        println!("{}", image_name(&image.name));
        for u in &image.tasks {
            let d = &repo.defs[u.task];
            let mut text = format!(
                "  {}  {}",
                titled(d.kind.as_str(), &d.name),
                place(&d.file, u.line)
            );
            if let Some(note) = &u.note {
                text += &format!("  {}", paint(GOOD, format_args!("# {note}")));
            }
            if u.options > 1 {
                text += &paint(WARN, format_args!("  (one of {})", u.options));
            }
            if u.by_default && u.options == 1 {
                text += &paint(PLACE, "  (by default)");
            }
            if !u.called {
                text += &paint(PLACE, "  (not called)");
            }
            println!("{text}");
        }
    }
    if !without.is_empty() {
        println!("\n{}", paint(WARN, "no container set"));
        for t in without {
            println!("  {}", label(repo, *t));
        }
    }
}

/// An image with the parts that are not known marked.
fn image_name(name: &str) -> String {
    let mut out = String::new();
    let mut rest = name;
    while let Some((known, after)) = rest.split_once("~{") {
        let (unknown, after) = after.split_once('}').unwrap_or((after, ""));
        if !known.is_empty() {
            out += &paint(NAME, known);
        }
        out += &paint(WARN, format_args!("~{{{unknown}}}"));
        rest = after;
    }
    if !rest.is_empty() {
        out += &paint(NAME, rest);
    }
    out
}

fn containers_json(repo: &Repo, images: &[Image], without: &[DefId]) -> Value {
    let images: Vec<Value> = images
        .iter()
        .map(|image| {
            let tasks = image.tasks.iter().map(|u| {
                let mut v = json::def(repo, u.task);
                v["containerLine"] = json!(u.line);
                v["note"] = json!(u.note);
                v["options"] = json!(u.options);
                v["byDefault"] = json!(u.by_default);
                v["called"] = json!(u.called);
                v
            });
            let tasks: Vec<Value> = tasks.collect();
            json!({"image": image.name, "complete": image.complete, "tasks": tasks})
        })
        .collect();
    let without: Vec<Value> = without.iter().map(|t| json::def(repo, *t)).collect();
    json!({"images": images, "withoutContainer": without, "skipped": json::skipped(repo)})
}

fn print_why(repo: &Repo, layout: &Layout, workflow: DefId, output: &str, all: bool) {
    let feeding = layout.feeding(output);
    let mut inputs = Vec::new();
    let mut steps: Vec<&[String]> = Vec::new();
    for p in &feeding {
        let point = &layout.points[*p];
        match point.what {
            What::Step => steps.push(&point.path),
            What::Input(i) => inputs.push(repo.defs[workflow].nodes[i].name.clone()),
            What::Value => {}
        }
    }
    let mut shown: &[String] = &[];
    for path in steps {
        let same = path.iter().zip(shown).take_while(|(a, b)| a == b).count();
        for (depth, name) in path.iter().enumerate().skip(same) {
            println!("{}{name}", "  ".repeat(depth + 1));
        }
        shown = path;
    }
    println!(
        "  {}: {} of {}",
        paint(SECTION, "workflow inputs"),
        inputs.len(),
        repo.defs[workflow].inputs.len()
    );
    if !inputs.is_empty() {
        println!("    {}", some(&inputs, if all { usize::MAX } else { 8 }));
    }
}

/// The steps on a path, and how each one is reached.
fn path_steps(layout: &Layout, path: &[(usize, Via)]) -> Vec<(usize, Option<Via>)> {
    let mut steps = Vec::new();
    let mut gated = false;
    for (p, via) in path {
        gated |= *via == Via::Control;
        if layout.points[*p].what == What::Step {
            let via = if gated { &Via::Control } else { via };
            steps.push((*p, (!steps.is_empty()).then(|| via.clone())));
            gated = false;
        }
    }
    steps
}

fn print_output(repo: &Repo, workflow: DefId, output: &str) {
    let d = &repo.defs[workflow];
    let port = d.outputs.iter().find(|p| p.name == output);
    println!(
        "{}  in {}  {}",
        titled("output", output),
        titled("workflow", &d.name),
        place(&d.file, port.map_or(d.line, |p| p.line))
    );
}

/// The commits behind a cause; `None` stands for uncommitted edits.
type Commits<'a> = dyn Fn(&Cause) -> Vec<Option<&'a Commit>> + 'a;

fn print_commits(commits: &[Option<&Commit>]) {
    if commits.is_empty() {
        println!("  {}", paint(WARN, "commit not found; it may be a merge"));
        return;
    }
    println!("  changed in");
    for commit in commits {
        let Some(c) = commit else {
            println!("    uncommitted edits");
            continue;
        };
        let note = if c.only_old {
            paint(WARN, "  (only in the old version)")
        } else {
            String::new()
        };
        println!(
            "    {}  {}  {}{note}",
            paint(MATCH, &c.short),
            paint(PLACE, &c.date),
            c.subject
        );
    }
}

fn print_blame(diff: &Diff, layout: &Layout, blame: &Blame, commits: Option<&Commits>) {
    if blame.causes.is_empty() {
        println!("  no traced change can affect it");
    } else {
        println!(
            "  {} of {} can affect it, nearest first",
            blame.causes.len(),
            plural(diff.changes.len(), "change")
        );
    }
    for cause in &blame.causes {
        let c = cause.change;
        let new = c.new.expect("a cause is in the new version");
        println!(
            "\n{} {}",
            paint(style::status(c.status), c.status.as_str()),
            label(&diff.new, new)
        );
        for (section, names) in &cause.parts {
            let names = if names.is_empty() {
                String::new()
            } else {
                format!(": {}", some(names, 8))
            };
            println!("  {}{names}", paint(SECTION, section));
        }
        if let Some(commits) = commits {
            print_commits(&commits(cause));
        }
        if path_steps(layout, &cause.path).is_empty() {
            println!("  reaches it directly");
        } else {
            println!("  reaches it through");
            print_path(layout, &cause.path, 2);
        }
    }
    for c in &blame.types {
        println!(
            "\n{} {}\n  {}",
            paint(style::status(c.status), c.status.as_str()),
            label(&diff.new, c.new.expect("only new types are kept")),
            paint(WARN, "not traced, but used by steps that feed this output")
        );
    }
}

fn blame_json(
    diff: &Diff,
    layout: &Layout,
    workflow: DefId,
    output: &str,
    blame: &Blame,
    commits: &Commits,
) -> Value {
    let causes: Vec<Value> = blame
        .causes
        .iter()
        .map(|cause| {
            let mut v = json::change(&diff.old, &diff.new, cause.change);
            let parts = cause.parts.iter();
            v["parts"] = parts
                .map(|(section, names)| json!({"section": section, "names": names}))
                .collect();
            let commits = commits(cause).into_iter().map(|c| match c {
                Some(c) => json!({
                    "commit": c.hash, "date": c.date, "subject": c.subject, "onlyInOld": c.only_old,
                }),
                None => json!({"commit": null}),
            });
            v["commits"] = commits.collect();
            v["path"] = path_json(&diff.new, layout, &cause.path);
            v
        })
        .collect();
    let types = blame.types.iter();
    let types: Vec<Value> = types
        .map(|c| json::change(&diff.old, &diff.new, c))
        .collect();
    json!({
        "workflow": json::id_of(&diff.new, workflow),
        "output": output,
        "causes": causes,
        "notTraced": types,
    })
}

fn print_path(layout: &Layout, path: &[(usize, Via)], depth: usize) {
    for (p, via) in path_steps(layout, path) {
        let via = match via {
            Some(Via::Input(name)) => paint(PLACE, format_args!("  (via {name})")),
            Some(Via::Control) => paint(WARN, "  (may run differently)"),
            _ => String::new(),
        };
        println!(
            "{}{}{via}",
            "  ".repeat(depth),
            layout.points[p].path.join(" > ")
        );
    }
}

fn step_json(repo: &Repo, layout: &Layout, p: usize) -> Value {
    let point = &layout.points[p];
    let runs = point.runs.last().copied().flatten();
    json!({"path": point.path, "line": point.line, "runs": runs.map(|r| json::id_of(repo, r))})
}

fn path_json(repo: &Repo, layout: &Layout, path: &[(usize, Via)]) -> Value {
    let steps = path_steps(layout, path).into_iter().map(|(p, via)| {
        let mut v = step_json(repo, layout, p);
        v["viaInput"] = match &via {
            Some(Via::Input(name)) => json!(name),
            _ => Value::Null,
        };
        v["conditional"] = json!(via == Some(Via::Control));
        v
    });
    steps.collect()
}

fn why_json(
    repo: &Repo,
    layout: &Layout,
    workflow: DefId,
    output: &str,
    path: Option<Option<Vec<(usize, Via)>>>,
) -> Value {
    let mut v = json!({"workflow": json::id_of(repo, workflow), "output": output});
    if let Some(path) = path {
        v["path"] = path.map_or(Value::Null, |path| path_json(repo, layout, &path));
        return v;
    }
    let feeding = layout.feeding(output);
    let of = |p: &usize| layout.points[*p].what;
    v["steps"] = feeding
        .iter()
        .filter(|p| of(p) == What::Step)
        .map(|p| step_json(repo, layout, *p))
        .collect();
    v["inputs"] = feeding
        .iter()
        .filter_map(|p| match of(p) {
            What::Input(i) => Some(json!(repo.defs[workflow].nodes[i].name)),
            _ => None,
        })
        .collect();
    v
}

/// Whether each test gets to the change, in the version before it or after it.
fn verdicts(
    repo: &Repo,
    diff: Option<&Diff>,
    sources: &BTreeSet<DefId>,
    tests: Vec<Test>,
) -> Vec<(Test, Verdict)> {
    let (before, after) = match diff {
        Some(d) => diff::touched(&d.old, repo, &d.changes),
        None => {
            let defs = sources.iter().copied().collect();
            let after = Touched {
                defs,
                ..Touched::default()
            };
            (Touched::default(), after)
        }
    };
    let after = Side::new(repo, &after);
    let before = diff.map(|d| (d, Side::new(&d.old, &before)));
    // the same target in the old version, which may have had another name
    let earlier = |d: &Diff, id: DefId| match d.changes.iter().find(|c| c.new == Some(id)) {
        Some(c) => c.old,
        None => {
            let new = &repo.defs[id];
            let same = |o: &Def| (o.kind, &o.file, &o.name) == (new.kind, &new.file, &new.name);
            d.old.defs.iter().position(same)
        }
    };
    let verdict = |t: &Test| {
        let now = after.verdict(t.target, t);
        let then = before.as_ref().and_then(|(d, side)| {
            let target = earlier(d, t.target)?;
            Some(side.verdict(target, t))
        });
        match then {
            Some(then) if then.reach > now.reach => then,
            Some(then) if now.reach == Reach::No && now.reasons.is_empty() => then,
            _ => now,
        }
    };
    tests
        .into_iter()
        .map(|t| {
            let v = verdict(&t);
            (t, v)
        })
        .collect()
}

/// The tests of one target that don't get to the change, and what stops them.
fn print_misses(tests: &[&(Test, Verdict)], all: bool) {
    if tests.is_empty() {
        return;
    }
    let names: Vec<String> = tests.iter().map(|t| t.0.name.clone()).collect();
    println!(
        "    {}: {}",
        paint(
            WARN,
            count(tests.len(), "doesn't reach it", "don't reach it")
        ),
        some(&names, if all { usize::MAX } else { 4 })
    );
    print_reasons(tests);
}

fn print_reasons(tests: &[&(Test, Verdict)]) {
    let reasons: BTreeSet<&Reason> = tests.iter().flat_map(|t| &t.1.reasons).collect();
    for r in reasons {
        let place = format!("{}:{}", r.file, r.line);
        println!(
            "      `{}` is {}  {}",
            r.expression,
            r.is,
            paint(PLACE, place)
        );
    }
}

fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

struct Impact<'a> {
    repo: &'a Repo,
    /// The definitions the change is in.
    sources: BTreeSet<DefId>,
    diff: Option<&'a Diff>,
    /// Affected entry points.
    entries: Vec<(DefId, std::rc::Rc<Flow>)>,
    /// The tests of what changed and of everything that calls it.
    tests: Vec<(Test, Verdict)>,
    /// Whether the repo has sprocket tests at all.
    tested: bool,
}

impl<'a> Impact<'a> {
    fn new(repo: &'a Repo, config: &Config, seeds: Seeds, diff: Option<&'a Diff>) -> Self {
        let sources: BTreeSet<DefId> = seeds
            .defs
            .keys()
            .chain(seeds.nodes.keys())
            .copied()
            .collect();
        let mut tracer = Tracer::new(repo, &seeds);
        let entries = repo
            .entry_points()
            .into_iter()
            .map(|w| (w, tracer.run(w, BTreeSet::new())))
            .filter(|(_, f)| !f.steps.is_empty() || !f.outputs.is_empty())
            .collect();
        // not traced, but a test can show whether they still work: a task with
        // too little memory fails, and so can the users of a struct
        let untraced = diff
            .iter()
            .flat_map(|d| &d.changes)
            .flat_map(|c| match (c.effect, c.new) {
                (Effect::Resources | Effect::Additions, Some(n)) => vec![n],
                (Effect::Type, Some(n)) => repo.type_users(n),
                _ => Vec::new(),
            });
        let exposed = repo.with_callers(sources.iter().copied().chain(untraced));
        let mut tests = load_tests(repo, config);
        let tested = !tests.is_empty();
        tests.retain(|t| exposed.contains(&t.target));
        if let Some(d) = diff.filter(|d| d.only_called) {
            // the users of an edited struct can be tasks that nothing calls
            let before = tests.len();
            let changed = |id| d.changes.iter().any(|c| c.new == Some(id));
            tests.retain(|t| repo.called(t.target) || changed(t.target));
            let hidden = before - tests.len();
            note_uncalled(hidden, "test", "of unchanged tasks that nothing here calls");
        }
        let tests = verdicts(repo, diff, &sources, tests);
        Impact {
            repo,
            sources,
            diff,
            entries,
            tests,
            tested,
        }
    }

    /// The tests of each target.
    fn targets(&self) -> BTreeMap<DefId, Vec<&(Test, Verdict)>> {
        let mut targets: BTreeMap<DefId, Vec<_>> = BTreeMap::new();
        for t in &self.tests {
            targets.entry(t.0.target).or_default().push(t);
        }
        targets
    }

    /// What runs the tests of each target, if any of them gets to the change.
    fn print_commands(&self) {
        let (mut left_out, mut extra) = (0, 0);
        for tests in self.targets().values() {
            let misses = tests.iter().filter(|t| t.1.reach == Reach::No).count();
            if misses == tests.len() {
                left_out += misses;
            } else {
                extra += misses;
                println!("{}", tests[0].0.target_command);
            }
        }
        let note = paint(WARN, "note:");
        if left_out > 0 {
            eprintln!(
                "{note} left out {} the change; --json lists them",
                count(
                    left_out,
                    "test that doesn't reach",
                    "tests that don't reach"
                )
            );
        }
        if extra > 0 {
            eprintln!(
                "{note} these commands also run {} the change; --json has a command for each test",
                count(extra, "test that doesn't reach", "tests that don't reach")
            );
        }
    }

    fn tests_json(&self) -> Value {
        let tests = self.tests.iter().map(|(t, verdict)| {
            let mut v = json::test(self.repo, t);
            v["reaches"] = json!(verdict.reach);
            v["because"] = json!(verdict.reasons);
            v
        });
        tests.collect()
    }

    fn json(&self) -> Value {
        json!({
            "changes": self.diff.map(|d| d.changes_json(true)),
            "broken": self.diff.map(|d| d.broken_json()),
            "notCompared": self.diff.map(|d| d.not_compared()),
            "sources": self.sources.iter().map(|s| {
                let mut v = json::def(self.repo, *s);
                v["callers"] = json!(json::callers(self.repo, *s));
                v
            }).collect::<Vec<_>>(),
            "entryPoints": self.entries.iter()
                .map(|(w, f)| json::flow(self.repo, *w, f)).collect::<Vec<_>>(),
            "tests": self.tests_json(),
            "skipped": json::skipped(self.repo),
        })
    }

    fn print(&self, all: bool, summary: bool) {
        if let Some(diff) = self.diff {
            diff.print_not_compared();
            if diff.changes.is_empty() && diff.broken.is_empty() {
                println!("no changes to show");
                return;
            }
            for c in &diff.changes {
                println!("{}", describe(&diff.old, self.repo, c));
                self.print_reach(diff, c);
            }
            print_broken(self.repo, &diff.broken);
            if self.sources.is_empty() {
                let untraced = diff.changes.iter().any(|c| c.effect == Effect::Type);
                let removed = diff.changes.iter().any(|c| c.new.is_none());
                let added = diff.changes.iter().any(|c| c.effect == Effect::Additions);
                if !untraced && !removed && diff.broken.is_empty() {
                    if added {
                        println!(
                            "\nnothing here should change the results of a run that worked before"
                        );
                    } else {
                        println!("\nnothing here should change the results of a step");
                    }
                }
                self.print_tests(all);
                return;
            }
        } else {
            for id in &self.sources {
                println!("{}", label(self.repo, *id));
                print_callers(self.repo, *id);
            }
        }
        for (w, flow) in &self.entries {
            println!("\n{} {}", paint(NAME, "affected in"), label(self.repo, *w));
            if !summary {
                self.print_steps(*w, flow, 1);
            }
            let total = self.repo.defs[*w].outputs.len();
            let shown = if all { usize::MAX } else { 8 };
            println!(
                "  {}: {} of {total}",
                paint(SECTION, "outputs affected"),
                flow.outputs.len()
            );
            if !flow.outputs.is_empty() {
                println!("    {}", some(&flow.outputs, shown));
            }
        }
        if self.entries.is_empty() {
            println!("\nno workflow in this repo is affected");
        }
        self.print_tests(all);
        print_incomplete(self.repo);
    }

    /// How far one of several changes goes by itself.
    fn print_reach(&self, diff: &Diff, c: &Change) {
        if let (Effect::Type, Some(n)) = (c.effect, c.new) {
            let names = self.repo.type_users(n).into_iter();
            let names: Vec<String> = names.map(|u| self.repo.defs[u].name.clone()).collect();
            if names.is_empty() {
                println!("  not used by any task or workflow");
            } else {
                println!(
                    "  {}: {}",
                    paint(WARN, "not traced; used by"),
                    some(&names, 8)
                );
            }
        } else if c.effect == Effect::Results && c.new.is_some_and(|n| !self.repo.called(n)) {
            println!("  {}", paint(WARN, "no workflow here calls it"));
        } else if c.effect == Effect::Results && c.new.is_some() && diff.changes.len() > 1 {
            let reached: Vec<String> = diff
                .reach(c)
                .into_iter()
                .map(|(w, outputs)| {
                    let w = &self.repo.defs[w];
                    format!("{} of {} in {}", outputs.len(), w.outputs.len(), w.name)
                })
                .collect();
            let reached = if reached.is_empty() {
                "none".to_string()
            } else {
                reached.join(", ")
            };
            println!("  {}: {reached}", paint(SECTION, "outputs affected"));
        }
    }

    fn print_tests(&self, all: bool) {
        if !self.tested {
            return;
        }
        println!();
        if self.tests.is_empty() {
            println!("{}", paint(WARN, "no sprocket tests cover this"));
            return;
        }
        let reaching = self.tests.iter().filter(|t| t.1.reach != Reach::No).count();
        if reaching == 0 {
            println!("{}", paint(WARN, "no sprocket test reaches this"));
        } else {
            println!("{}: {reaching}", paint(NAME, "tests that cover this"));
        }
        let shown = if all { usize::MAX } else { 8 };
        for (target, mut tests) in self.targets() {
            tests.sort_by_key(|t| std::cmp::Reverse(t.1.reach));
            let (reach, miss): (Vec<_>, Vec<_>) =
                tests.into_iter().partition(|t| t.1.reach != Reach::No);
            match reach.first() {
                Some((t, _)) => println!("  {}", t.target_command),
                None => println!("  {}", label(self.repo, target)),
            }
            for (t, verdict) in reach.iter().take(shown) {
                let maybe = if verdict.reach == Reach::Maybe {
                    "  (may not reach it)"
                } else {
                    ""
                };
                println!("    {}{}{maybe}", t.name, tags(t));
            }
            let more = reach.len().saturating_sub(shown);
            if more > 0 {
                println!("    and {more} more; --all lists them");
            }
            print_reasons(&reach);
            print_misses(&miss, all);
        }
    }

    fn print_steps(&self, workflow: DefId, flow: &Flow, depth: usize) {
        let nodes = &self.repo.defs[workflow].nodes;
        for s in &flow.steps {
            let mut why = Vec::new();
            if s.changed {
                let word = if self.diff.is_some() {
                    "changed"
                } else {
                    "starts here"
                };
                why.push(paint(BAD, word));
            }
            if s.edited {
                why.push(paint(BAD, "call edited"));
            }
            if s.gated {
                why.push(paint(WARN, "may run differently"));
            }
            if !s.inputs.is_empty() {
                why.push(paint(PLACE, format_args!("via {}", some(&s.inputs, 4))));
            }
            let why = if why.is_empty() {
                String::new()
            } else {
                format!("  ({})", why.join("; "))
            };
            println!("{}{}{why}", "  ".repeat(depth), nodes[s.node].name);
            if let (Some(c), Some(inner)) = (self.repo.callee(workflow, s.node), &s.inner) {
                self.print_steps(c, inner, depth + 1);
            }
        }
    }
}
