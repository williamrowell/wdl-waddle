//! End-to-end: each test writes a small repo and reads the JSON output.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

struct Repo(TempDir);

impl Repo {
    fn new(files: &[(&str, &str)]) -> Self {
        let repo = Repo(TempDir::new().unwrap());
        for (path, text) in files {
            repo.write(path, text);
        }
        repo
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn git(&self, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(self.path())
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn commit(&self) {
        self.commit_as("x");
    }

    fn commit_as(&self, message: &str) {
        self.git(&["init", "-q"]);
        self.git(&["add", "-A"]);
        self.git(&["commit", "-qm", message]);
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_waddle"))
            .arg("-C")
            .arg(self.path())
            .args(args)
            .output()
            .unwrap()
    }

    fn text(&self, args: &[&str]) -> String {
        String::from_utf8(self.run(args).stdout).unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.run(&[args, &["--json"]].concat());
        serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)))
    }

    /// The effect and parts of the only change since the last commit.
    fn change(&self) -> (String, String) {
        let v = self.json(&["diff"]);
        let [c] = v["changes"].as_array().unwrap().as_slice() else {
            panic!("expected one change: {v:#}");
        };
        let parts: Vec<String> = c["parts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| format!("{}{}", s(&p["section"]), p["names"]))
            .collect();
        (s(&c["effect"]), parts.join(" "))
    }
}

fn s(v: &Value) -> String {
    v.as_str()
        .unwrap_or_else(|| panic!("not a string: {v}"))
        .to_string()
}

fn set(v: &Value) -> BTreeSet<String> {
    v.as_array().unwrap().iter().map(s).collect()
}

/// `step`, or `step/inner step` inside sub-workflows.
fn steps(flow: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for step in flow["affectedSteps"].as_array().unwrap() {
        out.push(s(&step["step"]));
        if !step["inside"].is_null() {
            let inner = steps(&step["inside"]);
            out.extend(inner.iter().map(|i| format!("{}/{i}", s(&step["step"]))));
        }
    }
    out
}

fn task(name: &str) -> String {
    format!(
        "task {name} {{\n  input {{ File x }}\n  command <<< echo >>>\n  output {{\n    File out = \"o\"\n    File log = \"l\"\n  }}\n}}\n"
    )
}

#[test]
fn impact_follows_variables_scatters_conditions_and_aliases() {
    let wdl = format!(
        "version 1.2\n{}{}{}{}{}workflow w {{
  input {{ File f }}
  call a {{ input: x = f }}
  File copy = a.out
  scatter (s in [copy]) {{ call b as renamed {{ input: x = s }} }}
  if (length(renamed.out) > 1) {{ call c {{ input: x = f }} }}
  call d {{ input: x = f }}
  call e after a {{ input: x = f }}
  output {{
    Array[File] direct = renamed.out
    File? gated = c.out
    File unrelated = d.out
  }}
}}\n",
        task("a"),
        task("b"),
        task("c"),
        task("d"),
        task("e"),
    );
    let repo = Repo::new(&[("w.wdl", &wdl)]);
    let flow = &repo.json(&["impact", "a"])["entryPoints"][0];
    // `after` orders steps but passes no data
    assert_eq!(steps(flow), ["a", "renamed", "c"]);
    assert_eq!(
        set(&flow["affectedOutputs"]),
        BTreeSet::from(["direct".into(), "gated".into()])
    );
}

#[test]
fn one_call_of_a_shared_workflow_does_not_affect_another() {
    let sub = format!(
        "version 1.2\n{}workflow sub {{
  input {{ File p  File q }}
  call t as tp {{ input: x = p }}
  call t as tq {{ input: x = q }}
  output {{ File op = tp.out  File oq = tq.out }}
}}\n",
        task("t")
    );
    let main = format!(
        "version 1.2\nimport \"lib/sub.wdl\" as lib\n{}workflow main {{
  input {{ File f }}
  call a {{ input: x = f }}
  call lib.sub as first {{ input: p = a.out, q = f }}
  call lib.sub as second {{ input: p = f, q = f }}
  output {{ File o1 = first.op  File o2 = first.oq  File o3 = second.op }}
}}\n",
        task("a")
    );
    let repo = Repo::new(&[("lib/sub.wdl", &sub), ("main.wdl", &main)]);
    let flow = &repo.json(&["impact", "a"])["entryPoints"][0];
    assert_eq!(steps(flow), ["a", "first", "first/tp"]);
    assert_eq!(set(&flow["affectedOutputs"]), BTreeSet::from(["o1".into()]));
    // the shared task itself affects every call
    let flow = &repo.json(&["impact", "t"])["entryPoints"][0];
    assert_eq!(flow["affectedOutputs"].as_array().unwrap().len(), 3);
}

#[test]
fn diff_classifies_task_changes() {
    let base = "version 1.0
task t {
  meta { description: \"x\" }
  input { Int n = 1 }
  Int cpus = 2
  # a comment
  command <<< echo ~{n} >>>
  output {
    String one = read_string(stdout())
    String two = \"2\"
  }
  runtime {
    docker: \"img:1\"
    memory: \"1 GB\"
  }
}\n";
    let cases = [
        ("a comment", "another", "formatting", ""),
        ("  Int cpus", "      Int   cpus", "formatting", ""),
        ("description: \"x\"", "description: \"y\"", "docs", "meta[]"),
        ("1 GB", "2 GB", "resources", "runtime[\"memory\"]"),
        ("img:1", "img:2", "results", "runtime[\"docker\"]"),
        ("n = 1", "n = 3", "results", "input[\"n\"]"),
        ("cpus = 2", "cpus = 4", "results", "variables[\"cpus\"]"),
        ("echo ~{n}", "echo -n ~{n}", "results", "command[]"),
        ("\"2\"", "\"3\"", "results", "output[\"two\"]"),
    ];
    for (from, to, effect, parts) in cases {
        let repo = Repo::new(&[("t.wdl", base)]);
        repo.commit();
        assert_eq!(repo.json(&["diff"])["changes"], Value::Array(vec![]));
        repo.write("t.wdl", &base.replace(from, to));
        assert_eq!(
            repo.change(),
            (effect.into(), parts.into()),
            "{from} -> {to}"
        );
    }
}

#[test]
fn diff_sees_entries_added_to_a_map_that_is_only_looked_up() {
    let base = "version 1.2
task t {
  input {
    String k
    Map[String, String] sizes = { \"a\": \"1\" }
  }
  command <<< echo ~{sizes[k]} >>>
  output { String o = read_string(stdout()) }
}
task u {
  input { Map[String, String] images = {} }
  command <<< echo >>>
  output { String o = \"\" }
}
workflow w {
  input { String ref }
  Map[String, String] images = {
    \"a\": \"img:1\",  # first
    \"b\": \"img:2\"
  }
  call t { input: k = images[ref] }
  #CALL
  output { String o = t.o  #OUT
  }
}\n";
    let added = "    \"b\": \"img:2\",\n    \"c\": \"img:3\"";
    let cases = [
        (vec![("    \"b\": \"img:2\"", added)], "additions"),
        (
            vec![(
                "    \"b\": \"img:2\"",
                "    \"b\": \"img:9\",\n    \"c\": \"img:3\"",
            )],
            "results",
        ),
        (
            vec![
                ("    \"a\": \"img:1\",  # first\n", ""),
                ("    \"b\": \"img:2\"", added),
            ],
            "results",
        ),
        (
            vec![("\": \"1\" }", "\": \"1\", \"b\": \"2\" }")],
            "additions",
        ),
    ];
    for (edits, effect) in cases {
        let repo = Repo::new(&[("w.wdl", base)]);
        repo.commit();
        let mut text = base.to_string();
        for (from, to) in edits {
            assert!(text.contains(from), "{from}");
            text = text.replacen(from, to, 1);
        }
        repo.write("w.wdl", &text);
        assert_eq!(repo.change().0, effect, "{text}");
    }

    // a map used whole could show its new entries
    for (mark, use_) in [
        ("#CALL", "Array[String] names = keys(images)"),
        ("#CALL", "call u { input: images = images }"),
        ("#CALL", "call u { input: images }"),
        ("#OUT", "\n    Map[String, String] all = images"),
    ] {
        let used = base.replacen(mark, use_, 1);
        let repo = Repo::new(&[("w.wdl", &used)]);
        repo.commit();
        repo.write("w.wdl", &used.replacen("    \"b\": \"img:2\"", added, 1));
        assert_eq!(repo.change().0, "results", "{use_}");
    }

    let repo = Repo::new(&[("w.wdl", base)]);
    repo.commit();
    repo.write("w.wdl", &base.replacen("    \"b\": \"img:2\"", added, 1));
    let out = repo.text(&["impact", "--diff"]);
    assert!(out.contains("  new keys: \"c\"\n"), "{out}");
    assert!(out.contains("results of a run that worked before"), "{out}");
    let v = repo.json(&["impact", "--diff"]);
    assert_eq!(v["entryPoints"], serde_json::json!([]));
    assert_eq!(v["changes"][0]["newKeys"], serde_json::json!(["\"c\""]));
}

#[test]
fn diff_impact_starts_from_what_was_edited() {
    let wdl = format!(
        "version 1.2\n{}{}workflow w {{
  input {{ File f }}
  call a {{ input: x = f }}
  call b {{ input: x = a.log }}
  call b as other {{ input: x = f }}
  output {{ File o = a.out  File p = b.out  File q = other.out }}
}}\n",
        task("a"),
        task("b"),
    );
    let traced = |from: &str, to: &str| {
        let repo = Repo::new(&[("w.wdl", &wdl)]);
        repo.commit();
        assert!(wdl.contains(from));
        repo.write("w.wdl", &wdl.replacen(from, to, 1));
        let v = repo.json(&["impact", "--diff"]);
        let flow = v["entryPoints"].as_array().unwrap().first().cloned();
        flow.map(|f| (steps(&f).join(" "), set(&f["affectedOutputs"])))
    };
    let outputs = |names: &[&str]| names.iter().map(|n| n.to_string()).collect();
    // only `a.log` changed, so only what reads it is affected
    assert_eq!(
        traced("\"l\"", "\"m\""),
        Some(("a b".into(), outputs(&["p"])))
    );
    assert_eq!(
        traced("as other { input: x = f", "as other { input: x = a.out"),
        Some(("other".into(), outputs(&["q"])))
    );
    assert_eq!(
        traced("o = a.out", "o = a.log"),
        Some((String::new(), outputs(&["o"])))
    );
    assert_eq!(traced("version 1.2\n", "version 1.2\n# hi\n"), None);
}

#[test]
fn diff_sees_renames_moves_and_retargeted_imports() {
    let lib = |n: &str| format!("version 1.0\n{}", task(n));
    let main = "version 1.0\nimport \"one.wdl\" as lib\nworkflow w {\n  input { File f }\n  call lib.a { input: x = f }\n}\n";
    let other = lib("a").replace("echo", "printf");
    let files = [
        ("one.wdl", lib("a")),
        ("two.wdl", other),
        ("main.wdl", main.into()),
        ("r.wdl", lib("before")),
        ("m.wdl", lib("moving").replace("\"o\"", "\"unique\"")),
    ];
    let files: Vec<(&str, &str)> = files.iter().map(|(a, b)| (*a, b.as_str())).collect();
    let repo = Repo::new(&files);
    repo.commit();
    repo.write("main.wdl", &main.replace("one.wdl", "two.wdl"));
    repo.write("r.wdl", &lib("after"));
    repo.write("sub/m.wdl", files[4].1);
    std::fs::remove_file(repo.path().join("m.wdl")).unwrap();
    let v = repo.json(&["diff"]);
    let found: Vec<String> = v["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| format!("{} {}", s(&c["status"]), s(&c["name"])))
        .collect();
    assert_eq!(found, ["modified w", "renamed after", "moved moving"]);
}

#[test]
fn newer_wdl_versions_resolve() {
    let repo = Repo::new(&[
        (
            "lib.wdl",
            "version 1.3\nenum Color { Red, Blue }\nstruct Inner { File f }\nstruct S { Array[Inner] parts }\ntask paint {\n  input { Color c }\n  command <<< >>>\n  output { File out = \"o\" }\n}\n",
        ),
        (
            "main.wdl",
            "version 1.3\nimport \"lib.wdl\" alias S as T\nworkflow w {
  input { T t  Boolean b }
  if (b) {
    call lib.paint { c = Color.Red }
  } else if (!b) {
    call lib.paint as again { c = Color.Blue }
  } else {
    Int unused = 1
  }
  output { File? o = paint.out }
}\n",
        ),
    ]);
    let used_by = |name: &str| -> Vec<String> {
        let v = repo.json(&["callers", name]);
        v["usedBy"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| s(&d["name"]))
            .collect()
    };
    assert_eq!(used_by("Color"), ["paint", "w"]);
    assert_eq!(used_by("S"), ["w"]);
    assert_eq!(used_by("Inner"), ["S"]);
    let v = repo.json(&["callers", "paint"]);
    assert_eq!(v["callers"].as_array().unwrap().len(), 2);
}

#[test]
fn sprocket_tests_cover_a_task_and_its_callers() {
    let lib = format!("version 1.2\n{}{}", task("a"), task("b"));
    let main = "version 1.2\nimport \"lib.wdl\"\nworkflow w {\n  input { File f }\n  call lib.a { input: x = f }\n}\n";
    let repo = Repo::new(&[
        ("lib.wdl", &lib),
        ("main.wdl", main),
        ("lib.yaml", "b:\n  - name: just_b\n"),
        (
            "test/main.yml",
            "w:\n  - name: smoke\n    tags: [slow]\n    inputs:\n      f: [a.txt]\n    assertions:\n      outputs:\n        o:\n          - Defined: true\n",
        ),
    ]);
    let v = repo.json(&["impact", "a"]);
    let names: Vec<String> = v["tests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| s(&t["name"]))
        .collect();
    assert_eq!(names, ["smoke"]);
    assert_eq!(
        repo.text(&["impact", "a", "--tests"]),
        "sprocket test main.wdl --exact --target w\n"
    );
    let tests = repo.json(&["impact", "a", "--tests"]);
    assert_eq!(tests, v["tests"]);
    assert_eq!([s(&tests[0]["name"])], ["smoke"]);
    assert_eq!(tests[0]["tags"], serde_json::json!(["slow"]));
    let commands = || {
        let v = repo.json(&["impact", "a", "--tests"]);
        [s(&v[0]["command"]), s(&v[0]["targetCommand"])]
    };
    let target = "sprocket test main.wdl --exact --target w";
    assert_eq!(commands(), [&format!("{target} --filter smoke"), target]);
    let out = repo.text(&["impact", "a"]);
    assert!(
        out.contains("--exact --target w\n    smoke [slow]\n"),
        "{out}"
    );

    // a repo can have its own way to run them
    repo.write(
        ".waddle.toml",
        "test-command = \"make wdl-test WDL={file} TARGET={target}\"\n",
    );
    assert_eq!(
        repo.text(&["impact", "a", "--tests"]),
        "make wdl-test WDL=main.wdl TARGET=w\n"
    );
    let target = "make wdl-test WDL=main.wdl TARGET=w";
    assert_eq!(commands(), [target, target]);
    repo.write(".waddle.toml", "single-test-command = \"make {test}\"\n");
    assert_eq!(commands()[0], "make smoke");
    for (bad, why) in [
        ("test-comand = \"x\"", "unknown field"),
        ("rename-similarity = 70", "between 0 and 1"),
    ] {
        repo.write(".waddle.toml", bad);
        let out = repo.run(&["impact", "a"]);
        assert_eq!(out.status.code(), Some(2));
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(err.contains(why) && err.contains(".waddle.toml"), "{err}");
    }
    std::fs::remove_file(repo.path().join(".waddle.toml")).unwrap();

    let many: String = (0..12).map(|i| format!("  - name: t{i}\n")).collect();
    repo.write("lib.yaml", &format!("a:\n{many}"));
    let out = repo.text(&["impact", "a"]);
    assert!(out.contains("    t7\n    and 4 more; --all"), "{out}");
    assert!(repo.text(&["impact", "a", "--all"]).contains("    t11\n"));
    repo.write("lib.yaml", "b:\n  - name: just_b\n");

    let missing = repo.json(&["tests", "--missing"]);
    let missing: Vec<String> = missing
        .as_array()
        .unwrap()
        .iter()
        .map(|d| s(&d["name"]))
        .collect();
    assert_eq!(missing, ["a"]);
}

#[test]
fn diff_says_what_changed_in_a_renamed_task() {
    let germline = "task pbdv_run {
  input {
    File bam
    File ref
    String sample
    Boolean phasing = false
    Int threads = 8
  }
  command <<<
    set -e
    run_pbdv \\
      --bam ~{bam} \\
      --ref ~{ref} \\
      --threads ~{threads} \\
      --sample-name ~{sample} \\
      --out out.vcf
  >>>
  output {
    File vcf = \"out.vcf\"
    File log = stderr()
  }
  runtime {
    docker: \"pbdv:1\"
    cpu: threads
    memory: \"32 GB\"
  }
}
";
    let other = task("other").replace("\"img\"", "\"x\"");
    let repo = Repo::new(&[("a.wdl", &format!("version 1.0\n{germline}{other}"))]);
    repo.commit();
    let edited = germline
        .replace("pbdv_run", "pbdv_germline")
        .replace("      --sample-name ~{sample} \\\n", "")
        .replace("phasing = false", "phasing = true");
    let somatic = task("pbdv_somatic");
    repo.write("a.wdl", &format!("version 1.0\n{edited}{somatic}"));
    let v = repo.json(&["diff"]);
    let found = |v: &Value| -> Vec<String> {
        let changes = v["changes"].as_array().unwrap().iter();
        changes
            .map(|c| format!("{} {}", s(&c["status"]), s(&c["name"])))
            .collect()
    };
    let changes = found(&v);
    assert!(changes.contains(&"renamed pbdv_germline".to_string()));
    let c = &v["changes"][0];
    assert_eq!(c["previousId"], "a.wdl::task::pbdv_run");
    assert_eq!(c["effect"], "results");
    assert_eq!(c["parts"][0]["section"], "command");
    assert_eq!(names(&c["parts"][1]["names"]), ["phasing"]);
    let out = repo.text(&["diff"]);
    assert!(
        out.contains("was a.wdl:pbdv_run (93% the same)\n  command\n  input: phasing\n  => can"),
        "{out}"
    );
    // nothing calls it, which is not the same as having no effect
    let out = repo.text(&["impact", "--diff"]);
    assert!(out.contains("no workflow here calls it"), "{out}");
    assert!(!out.contains("outputs affected: none"), "{out}");

    repo.write(".waddle.toml", "rename-similarity = 0.95\n");
    let changes = found(&repo.json(&["diff"]));
    assert!(changes.contains(&"added pbdv_germline".to_string()));
    assert!(changes.contains(&"removed pbdv_run".to_string()));
}

#[test]
fn find_prefers_exact_names_then_parts_then_globs() {
    let wdl = format!("version 1.0\n{}{}", task("sort"), task("sort_bam"));
    let repo = Repo::new(&[("t.wdl", &wdl)]);
    let names = |args: &[&str]| -> Vec<String> {
        let v = repo.json(&[&["find"], args].concat());
        v.as_array()
            .unwrap()
            .iter()
            .map(|d| s(&d["name"]))
            .collect()
    };
    assert_eq!(names(&["sort"]), ["sort"]);
    assert_eq!(names(&["SORT"]), ["sort", "sort_bam"]);
    assert_eq!(names(&["*_bam"]), ["sort_bam"]);
    assert_eq!(names(&["log", "--kind", "output"]), ["log", "log"]);
    assert_eq!(repo.run(&["find", "nope"]).status.code(), Some(1));
}

#[test]
fn grep_knows_sections_and_comments() {
    let repo = Repo::new(&[
        (
            "t.wdl",
            "version 1.0\nimport \"tool.wdl\"\n# tool\ntask t {\n  command <<<\n    tool run # tool\n  >>>\n  runtime { docker: \"tool:1\" } # tool\n}\n",
        ),
        ("tool.wdl", "version 1.0\n"),
    ]);
    let hits = |args: &[&str]| -> Vec<String> {
        let v = repo.json(&[&["grep", "tool"], args].concat());
        v.as_array()
            .unwrap()
            .iter()
            .map(|h| format!("{}:{}", h["line"], s(&h["section"])))
            .collect()
    };
    assert_eq!(
        hits(&[]),
        ["2:import", "3:comment", "6:command", "8:runtime"]
    );
    assert_eq!(hits(&["--in", "comment"]), ["3:comment", "8:comment"]);
}

#[test]
fn problems_are_reported_not_hidden() {
    let repo = Repo::new(&[
        ("bad.wdl", "version 1.0\ntask {\n"),
        ("a.wdl", &format!("version 1.0\n{}", task("dup"))),
        ("b.wdl", &format!("version 1.0\n{}", task("dup"))),
        (
            "url.wdl",
            "version 1.0\nimport \"https://example.com/x.wdl\" as x\nworkflow u {\n  call x.y\n}\n",
        ),
    ]);
    let err = |args: &[&str]| String::from_utf8(repo.run(args).stderr).unwrap();
    assert!(
        err(&["list"]).contains("skipped bad.wdl: line 2"),
        "{}",
        err(&["list"])
    );
    assert!(err(&["callers", "dup"]).contains("a.wdl:dup"));
    assert_eq!(repo.json(&["callers", "b.wdl:dup"])["file"], "b.wdl");
    assert_eq!(repo.json(&["graph"])["calls"][0]["to"], Value::Null);
    // comparing without the broken file would report it as removed
    repo.commit();
    assert!(err(&["diff"]).contains("cannot compare: bad.wdl"));
}

#[test]
fn colour_is_for_terminals_and_never_in_json() {
    let repo = Repo::new(&[("a.wdl", &format!("version 1.0\n{}", task("one")))]);
    assert!(!repo.text(&["list"]).contains('\x1b'));
    let always = repo.text(&["--color", "always", "grep", "one"]);
    assert!(always.contains("\x1b[1m\x1b[31mone\x1b[0m"), "{always:?}");
    for args in [["list", "--json"], ["impact", "one"]] {
        let plain = repo.text(&args);
        let coloured = repo.text(&[&["--color", "always"][..], &args].concat());
        assert_eq!(coloured.contains('\x1b'), args[1] != "--json");
        assert_eq!(anstream::adapter::strip_str(&coloured).to_string(), plain);
    }
}

fn names(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(s).collect()
}

/// A task with every kind of value, for checking what each edit counts as.
const KINDS: &str = "version 1.0
task t {
  meta { description: \"x\" }
  input {
    Int cores = 2
    Int mem_gb = 4
    Int gpus = 1
  }
  Int threads = cores
  Int disk = 10
  String size = disk + \" GB\"
  String image = \"img:1\"
  command <<< sort --parallel ~{threads} >>>
  output { String out = read_string(stdout()) }
  runtime {
    docker: image
    cpu: threads
    memory: mem_gb + \" GB\"
    disks: size
    gpuCount: gpus
    maxRetries: 1
  }
}
workflow w {
  input { Int mem = 8 }
  call t { input: mem_gb = mem }
  output { String o = t.out }
}
";

#[test]
fn each_edit_has_the_right_effect() {
    let effect = |wdl: &str, from: &str, to: &str| {
        let repo = Repo::new(&[("a.wdl", wdl)]);
        repo.commit();
        assert!(wdl.contains(from), "{from}");
        repo.write("a.wdl", &wdl.replace(from, to));
        let v = repo.json(&["impact", "--diff"]);
        let traced = !v["entryPoints"].as_array().unwrap().is_empty();
        let effect = s(&v["changes"][0]["effect"]);
        assert_eq!(traced, effect == "results", "{from} -> {to}");
        effect
    };
    for (from, to, expected) in [
        ("\"x\"", "\"y\"", "docs"),
        ("maxRetries: 1", "maxRetries: 2", "resources"),
        // through another variable
        ("disk = 10", "disk = 20", "resources"),
        ("mem_gb = 4", "mem_gb = 8", "resources"),
        // through a call
        ("mem = 8", "mem = 16", "resources"),
        ("mem_gb = mem", "mem_gb = 32", "resources"),
        ("gpus = 1", "gpus = 2", "results"),
        ("cores = 2", "cores = 4", "results"),
        ("threads = cores", "threads = cores * 2", "results"),
        ("img:1", "img:2", "results"),
    ] {
        assert_eq!(effect(KINDS, from, to), expected, "{from} -> {to}");
    }
    // commands that can see what they were given
    let nproc = KINDS.replace("~{threads}", "$(nproc)");
    assert_eq!(effect(&nproc, "cores = 2", "cores = 4"), "results");
    let own = KINDS
        .replace("version 1.0", "version 1.2")
        .replace("~{threads}", "~{task.cpu}");
    assert_eq!(effect(&own, "cores = 2", "cores = 4"), "results");
    let name = own.replace("task.cpu", "task.name");
    assert_eq!(effect(&name, "cores = 2", "cores = 4"), "resources");
}

#[test]
fn min_leaves_out_weaker_changes() {
    let repo = Repo::new(&[("a.wdl", KINDS)]);
    repo.commit();
    let parts = |min: &str| -> Vec<String> {
        let v = repo.json(&["diff", "--min", min]);
        let changes = v["changes"].as_array().unwrap();
        changes
            .iter()
            .flat_map(|c| c["parts"].as_array().unwrap())
            .map(|p| format!("{} {}", s(&p["section"]), names(&p["names"]).join(" ")))
            .collect()
    };
    let edited = KINDS
        .replace("\"x\"", "\"y\"")
        .replace("disk = 10", "disk = 20");
    repo.write("a.wdl", &edited);
    assert_eq!(parts("docs"), ["meta ", "variables disk"]);
    assert_eq!(parts("resources"), ["variables disk"]);
    assert!(parts("results").is_empty());
    // one section can hold both
    repo.write("a.wdl", &edited.replace("img:1", "img:2"));
    assert_eq!(parts("resources"), ["variables disk image"]);
    assert_eq!(parts("results"), ["variables image"]);
    // a struct might matter, so it stays
    repo.write("a.wdl", &format!("{KINDS}struct S {{\n  Int n\n}}\n"));
    let v = repo.json(&["diff", "--min", "results"]);
    assert_eq!(v["changes"][0]["kind"], "struct");
}

#[test]
fn resource_changes_list_the_tests_of_their_task() {
    let repo = Repo::new(&[("a.wdl", KINDS), ("a.yaml", "t:\n  - name: runs\n")]);
    repo.commit();
    repo.write("a.wdl", &KINDS.replace("mem_gb = 4", "mem_gb = 1"));
    let out = repo.text(&["impact", "--diff"]);
    assert!(out.contains("sprocket test a.wdl"), "{out}");
    assert!(out.contains("nothing here should change"), "{out}");
}

#[test]
fn an_edited_argument_only_affects_what_reads_it() {
    let wdl = format!(
        "version 1.0\n{}workflow sub {{
  input {{ File p  File q }}
  call t as tp {{ input: x = p }}
  call t as tq {{ input: x = q }}
  output {{ File op = tp.out  File oq = tq.out }}
}}
workflow w {{
  input {{ File f  File g }}
  call sub {{ input: p = f, q = f }}
  output {{ File o1 = sub.op  File o2 = sub.oq }}
}}\n",
        task("t")
    );
    let repo = Repo::new(&[("a.wdl", &wdl)]);
    repo.commit();
    repo.write("a.wdl", &wdl.replace("q = f }", "q = g }"));
    let flow = &repo.json(&["impact", "--diff"])["entryPoints"][0];
    assert_eq!(steps(flow), ["sub", "sub/tq"]);
    assert_eq!(names(&flow["affectedOutputs"]), ["o2"]);
    // the order of arguments means nothing
    repo.write("a.wdl", &wdl.replace("p = f, q = f", "q = f, p = f"));
    assert_eq!(
        repo.json(&["diff"])["changes"][0]["effect"],
        "formatting",
        "{}",
        repo.text(&["diff"])
    );
}

#[test]
fn diff_reports_calls_it_breaks() {
    let lib = format!("version 1.0\n{}{}", task("a"), task("b"));
    let main = "version 1.0
import \"lib.wdl\" as lib
workflow w {
  input { File f }
  call lib.a { input: x = f }
  call lib.b { input: x = a.out }
  output { File o = b.out }
}
";
    let broken = |lib_now: &str, main_now: &str| -> Vec<String> {
        let repo = Repo::new(&[("lib.wdl", &lib), ("main.wdl", main)]);
        repo.commit();
        repo.write("lib.wdl", lib_now);
        repo.write("main.wdl", main_now);
        let v = repo.json(&["diff"]);
        assert_eq!(v["broken"], repo.json(&["impact", "--diff"])["broken"]);
        let all = v["broken"].as_array().unwrap().iter();
        all.map(|b| format!("{} {}", s(&b["name"]), s(&b["problem"])))
            .collect()
    };
    assert!(broken(&lib.replace("echo", "ls"), main).is_empty());
    assert_eq!(
        broken(&format!("version 1.0\n{}", task("a")), main),
        ["b calls `lib.b`, but lib.wdl has no task or workflow `b`"]
    );
    assert_eq!(
        broken(&lib.replacen("File out", "File renamed", 1), main),
        ["b reads `a.out`, not an output of task `a`"]
    );
    assert_eq!(
        broken(&lib.replacen("File x", "File x\n  File y", 1), main),
        ["a doesn't pass `y`, required by task `a`"]
    );
    assert_eq!(
        broken(&lib.replacen("input { File x }", "", 1), main),
        ["a passes `x`, not an input of task `a`"]
    );
    assert_eq!(
        broken(
            &lib,
            &main.replace("  call lib.b { input: x = a.out }\n", "")
        ),
        ["o reads `b.out`, but nothing is called `b`"]
    );
    assert_eq!(
        broken(&lib, &main.replace("\"lib.wdl\"", "\"gone.wdl\"")),
        [
            "a calls `lib.a`, but gone.wdl doesn't exist",
            "b calls `lib.b`, but gone.wdl doesn't exist"
        ]
    );
}

#[test]
fn three_dots_compare_with_where_a_branch_started() {
    let wdl = |a: &str, b: &str| {
        format!("version 1.0\ntask a {{ command <<< {a} >>> }}\ntask b {{ command <<< {b} >>> }}\n")
    };
    let repo = Repo::new(&[("a.wdl", &wdl("1", "1"))]);
    repo.commit();
    repo.git(&["branch", "-M", "main"]);
    repo.git(&["checkout", "-qb", "topic"]);
    repo.write("a.wdl", &wdl("2", "1"));
    repo.git(&["commit", "-qam", "a"]);
    repo.git(&["checkout", "-q", "main"]);
    repo.write("a.wdl", &wdl("1", "2"));
    repo.git(&["commit", "-qam", "b"]);
    repo.git(&["checkout", "-q", "topic"]);
    let changed = |revisions: &str| -> Vec<String> {
        let v = repo.json(&["diff", revisions]);
        let changes = v["changes"].as_array().unwrap().iter();
        changes.map(|c| s(&c["name"])).collect()
    };
    assert_eq!(changed("main..topic"), ["a", "b"]);
    assert_eq!(changed("main...topic"), ["a"]);
    assert_eq!(changed("main..."), ["a"]);
}

#[test]
fn why_walks_back_from_an_output() {
    let wdl = format!(
        "version 1.0\n{}{}{}{}workflow sub {{
  input {{ File p  File q }}
  call t as tp {{ input: x = p }}
  call t as tq {{ input: x = q }}
  output {{ File op = tp.out  File oq = tq.out }}
}}
workflow w {{
  input {{ File f  File g  File h }}
  call a {{ input: x = f }}
  call b {{ input: x = g }}
  call sub {{ input: p = a.out, q = b.out }}
  if (size(h) > 1) {{ call c {{ input: x = sub.op }} }}
  output {{ File? o = c.out  File other = sub.oq }}
}}\n",
        task("t"),
        task("a"),
        task("b"),
        task("c"),
    );
    let repo = Repo::new(&[("a.wdl", &wdl)]);
    let v = repo.json(&["why", "o"]);
    let steps: Vec<String> = v["outputs"][0]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| names(&s["path"]).join("/"))
        .collect();
    assert_eq!(steps, ["a", "sub/tp", "c"]);
    assert_eq!(names(&v["outputs"][0]["inputs"]), ["f", "h"]);
    assert_eq!(
        repo.text(&["why", "w.o", "--from", "a"]),
        "output o  in workflow w  a.wdl:46\n  a\n  sub > tp  (via x)\n  c  (via x)\n"
    );
    let no = repo.run(&["why", "o", "--from", "b"]);
    assert_eq!(no.status.code(), Some(1));
    assert_eq!(repo.run(&["why", "nope"]).status.code(), Some(2));
}

#[test]
fn imports_by_url_of_the_same_repo_are_local() {
    let lib = format!("version 1.0\n{}", task("a"));
    let main = |at: &str| {
        format!(
            "version 1.0\nimport \"https://raw.githubusercontent.com/Me/wdl/{at}/lib/a.wdl\" as lib\nworkflow w {{\n  input {{ File f }}\n  call lib.a {{ input: x = f }}\n}}\n"
        )
    };
    let calls = |at: &str, remote: &str| {
        let repo = Repo::new(&[("lib/a.wdl", &lib), ("main.wdl", &main(at))]);
        repo.commit();
        repo.git(&["remote", "add", "origin", remote]);
        repo.json(&["callers", "a"])["callers"]
            .as_array()
            .unwrap()
            .len()
    };
    let (https, ssh) = ("https://github.com/me/wdl.git", "git@github.com:me/wdl.git");
    assert_eq!(calls("refs/heads/main", https), 1);
    assert_eq!(calls("main", ssh), 1);
    assert_eq!(calls("main", "https://github.com/you/wdl"), 0);
    // fixed copies, not these files
    assert_eq!(calls("refs/tags/v1", https), 0);
    assert_eq!(calls("v1.2.0", https), 0);
    assert_eq!(calls("0123456789abcdef", https), 0);
}

#[test]
fn output_says_what_is_not_known() {
    let lib = format!("version 1.0\nstruct S {{\n  Int n\n}}\n{}", task("a"));
    let main = "version 1.0
import \"lib.wdl\" as lib
workflow w {
  input { File f  S s }
  call lib.a { input: x = f }
}
";
    let repo = Repo::new(&[("lib.wdl", &lib), ("main.wdl", main)]);
    repo.commit();
    repo.write("lib.wdl", &lib.replace("Int n", "Int n\n  Int m"));
    let out = repo.text(&["impact", "--diff"]);
    assert!(out.contains("not traced; used by: w"), "{out}");
    assert!(!out.contains("nothing here"), "{out}");
    // tests are only mentioned where there are any
    assert!(!out.contains("sprocket"), "{out}");

    assert!(repo.text(&["impact", "a"]).contains("a  (starts here)"));
    repo.write("main.wdl", "version 1.0\nworkflow {\n");
    assert!(repo.text(&["impact", "a"]).contains("incomplete:"));
    let err = String::from_utf8(repo.run(&["impact", "w"]).stderr).unwrap();
    assert!(err.contains("unless it is in a file that can't be read: main.wdl"));
}

#[test]
fn submodules_are_read_or_reported() {
    let lib = |command: &str| format!("version 1.0\n{}", task("a").replace("echo", command));
    let sub = Repo::new(&[("a.wdl", &lib("echo"))]);
    sub.commit();
    let main = "version 1.0
import \"lib/a.wdl\" as lib
workflow w {
  input { File f }
  call lib.a { input: x = f }
  output { File o = a.out }
}
";
    let repo = Repo::new(&[("w.wdl", main)]);
    repo.commit();
    let url = sub.path().to_str().unwrap();
    let allow = "protocol.file.allow=always";
    repo.git(&["-c", allow, "submodule", "--quiet", "add", url, "lib"]);
    repo.git(&["commit", "-qam", "lib"]);
    // a newer commit in the checkout
    repo.write("lib/a.wdl", &lib("date"));
    let v = repo.json(&["impact", "--diff"]);
    assert_eq!(v["changes"][0]["name"], "a");
    assert_eq!(v["changes"].as_array().unwrap().len(), 1, "{v:#}");
    assert_eq!(v["notCompared"], serde_json::json!([]));

    // the files are now part of the repo, and the old commit is out of reach
    std::fs::remove_file(repo.path().join("lib/.git")).unwrap();
    let v = repo.json(&["impact", "--diff"]);
    assert_eq!(names(&v["notCompared"]), ["lib"]);
    assert_eq!(v["changes"], serde_json::json!([]));
    assert_eq!(v["broken"], serde_json::json!([]));
    assert!(repo.text(&["diff"]).starts_with("not compared: lib"));
}

#[test]
fn a_submodule_that_is_not_checked_out_is_reported() {
    let allow = "protocol.file.allow=always";
    let add = |to: &Repo, from: &Repo, name: &str| {
        let url = from.path().to_str().unwrap();
        to.git(&["-c", allow, "submodule", "--quiet", "add", url, name]);
        to.git(&["commit", "-qam", name]);
    };
    let lib = format!("version 1.0\n{}", task("a"));
    let inner = Repo::new(&[("a.wdl", &lib)]);
    inner.commit();
    let middle = Repo::new(&[("b.wdl", &lib.replace("task a", "task b"))]);
    middle.commit();
    add(&middle, &inner, "deep");
    let main = "version 1.0
import \"lib/b.wdl\" as lib
import \"lib/deep/a.wdl\" as deep
workflow w {
  input { File f }
  call lib.b { input: x = f }
  call deep.a { input: x = b.out }
  output { File o = a.out }
}
";
    let repo = Repo::new(&[("w.wdl", main)]);
    repo.commit();
    add(&repo, &middle, "lib");
    let update = ["-c", allow, "submodule", "--quiet", "update", "--init"];
    let warned = |args: &[&str]| {
        let out = repo.run(args);
        let err = String::from_utf8(out.stderr).unwrap();
        let out = String::from_utf8(out.stdout).unwrap();
        (
            err.matches("isn't checked out").count(),
            out.matches("incomplete: can't see into lib").count(),
        )
    };

    // `submodule add` doesn't check out the one inside
    assert_eq!(warned(&["why", "o"]), (1, 1));
    let v = repo.json(&["why", "o"]);
    assert_eq!(v["skipped"][0]["file"], "lib/deep");
    repo.git(&[&update[..], &["--recursive"]].concat());
    assert_eq!(warned(&["why", "o"]), (0, 0));
    assert_eq!(repo.json(&["why", "o"])["skipped"], serde_json::json!([]));

    // only `.git` is left, as after a failed update
    std::fs::remove_file(repo.path().join("lib/b.wdl")).unwrap();
    std::fs::remove_file(repo.path().join("lib/.gitmodules")).unwrap();
    std::fs::remove_dir_all(repo.path().join("lib/deep")).unwrap();
    for args in [&["why", "o"][..], &["containers"], &["impact", "w"]] {
        assert_eq!(warned(args), (1, 1), "{args:?}");
    }
    assert_eq!(warned(&["callers", "w"]), (1, 0));
    let v = repo.json(&["diff"]);
    assert_eq!(v["changes"], serde_json::json!([]), "{v:#}");
    assert_eq!(v["broken"], serde_json::json!([]));
    assert_eq!(names(&v["notCompared"]), ["lib"]);

    // a removed submodule can still be listed in .gitmodules
    repo.git(&["rm", "-q", "--cached", "lib"]);
    assert_eq!(warned(&["list"]), (0, 0));
}

#[test]
fn the_help_shows_the_default_settings() {
    let repo = Repo::new(&[
        ("a.wdl", &format!("version 1.0\n{}", task("a"))),
        ("a.yaml", "a:\n  - name: smoke\n"),
    ]);
    let before = repo.json(&["impact", "a", "--tests"]);
    for args in [&["--help"][..], &["impact", "--help"]] {
        let help = repo.text(args);
        let (_, settings) = help.split_once("their defaults:").expect("settings");
        assert_eq!(settings.matches(" = ").count(), 4);
        repo.write(".waddle.toml", settings);
        assert_eq!(repo.json(&["impact", "a", "--tests"]), before);
    }
}

#[test]
fn commands_in_the_skill_work() {
    let repo = Repo::new(&[("a.wdl", KINDS)]);
    repo.commit();
    repo.git(&["branch", "-M", "main"]);
    let skill = repo.text(&["skill"]);
    assert!(skill.starts_with("---\nname: waddle\ndescription: "));
    let version = repo.text(&["--version"]);
    let version = version.trim().strip_prefix("wdl-waddle ").unwrap();
    assert!(version.starts_with(env!("CARGO_PKG_VERSION")));
    assert!(skill.contains(&format!("printed by waddle {version}. ")));
    let mut commands: Vec<&str> = skill
        .split('`')
        .chain(skill.lines())
        .filter(|s| s.starts_with("waddle ") && !s.contains('\n'))
        .map(|s| s.split(" | ").next().unwrap())
        .collect();
    commands.sort_unstable();
    commands.dedup();
    assert!(commands.len() > 12, "{commands:?}");
    for command in commands {
        let args: Vec<&str> = command
            .split(' ')
            .skip(1)
            .map(|word| match word {
                "X" => "t",
                "OUTPUT" => "o",
                "REV" => "HEAD",
                "REGEX" if command.contains("containers") => "img",
                "REGEX" => "sort",
                "[PATH]" => "a.wdl",
                word => word,
            })
            .collect();
        let out = repo.run(&args);
        let err = String::from_utf8_lossy(&out.stderr);
        // nothing has been edited
        let expected = if command.contains("blame") { 1 } else { 0 };
        assert_eq!(out.status.code(), Some(expected), "{command}: {err}");
    }
}

#[test]
fn containers_are_worked_out_through_calls() {
    let lib = "version 1.2
struct Where { String registry }
task direct { command <<< >>> runtime { docker: \"plain:1\" } }  # no
task given {
  input { Where place  String? extra }
  String tool = \"tool\"
  command <<< >>>
  requirements {
    container: \"~{place.registry}/~{tool}:2\" + select_first([extra, \"\"])  # v2
  }
}
task either { input { Boolean b } command <<< >>> runtime { container: if b then \"x:1\" else \"y:1\" } }
task listed { command <<< >>> requirements { container: [\"p:1\", \"q:1\"] } }
task versioned { input { String v = \"9\" } command <<< >>> runtime { docker: \"v:~{v}\" } }
task needed { input { String image } command <<< >>> runtime { docker: image } }
task measured { input { File f } command <<< >>> runtime { docker: \"m:~{read_string(f)}\" } }
task bare { command <<< >>> }
workflow places {
  input { String? registry  String kind }
  if (kind == \"a\") { Where one = object { registry: select_first([registry, \"quay.io/me\"]) } }
  if (kind == \"b\") { Where two = Where { registry: select_first([registry, \"quay.io/me\"]) } }
  output { Where place = select_first([one, two]) }
}
";
    let main = "version 1.2
import \"lib.wdl\" as lib
workflow w {
  input { String? registry  String release = \"3\"  String ref = \"hg38\"  File f }
  Map[String, String] refs = { \"hg19\": \"ref:19\", \"hg38\": \"ref:38\" }
  call lib.places { input: registry, kind = \"a\" }
  call lib.direct
  call lib.given { input: place = places.place }
  call lib.given as more { input: place = places.place, extra = \"-gpu\" }
  call lib.either { input: b = true }
  call lib.listed
  call lib.versioned { input: v = release }
  scatter (image in [\"s:1\", \"s:2\"]) { call lib.needed { input: image = image } }
  call lib.needed as by_ref { input: image = refs[ref] }
  call lib.needed as fixed { input: image = refs[\"hg19\"] }
  call lib.measured { input: f = f }
  call lib.bare
}
";
    let repo = Repo::new(&[("lib.wdl", lib), ("main.wdl", main)]);
    let v = repo.json(&["containers"]);
    let of = |task: &str| -> Vec<String> {
        let mut found = Vec::new();
        for image in v["images"].as_array().unwrap() {
            for t in image["tasks"].as_array().unwrap() {
                if t["name"] == task {
                    let mark = match (&image["complete"], &t["byDefault"]) {
                        (Value::Bool(false), _) => " unknown",
                        (_, Value::Bool(true)) => " default",
                        _ => "",
                    };
                    found.push(format!("{}{mark}", s(&image["image"])));
                }
            }
        }
        found
    };
    assert_eq!(of("direct"), ["plain:1"]);
    assert_eq!(of("given"), ["quay.io/me/tool:2", "quay.io/me/tool:2-gpu"]);
    assert_eq!(of("either"), ["x:1", "y:1"]);
    assert_eq!(of("listed"), ["p:1", "q:1"]);
    assert_eq!(of("versioned"), ["v:3 default"]);
    // `ref` can be set to the other one
    assert_eq!(of("needed"), ["ref:19", "ref:38 default", "s:1", "s:2"]);
    assert_eq!(of("measured"), ["m:~{read_string(f)} unknown"]);
    assert_eq!(
        names(&Value::Array(
            v["withoutContainer"]
                .as_array()
                .unwrap()
                .iter()
                .map(|d| d["name"].clone())
                .collect()
        )),
        ["bare"]
    );

    let text = repo.text(&["containers", "v2"]);
    assert!(
        text.starts_with("quay.io/me/tool:2\n  task given  lib.wdl:9  # v2  (one of 2)\n"),
        "{text}"
    );
    assert_eq!(repo.run(&["containers", "nothing"]).status.code(), Some(1));
}

#[test]
fn containers_of_uncalled_tasks_keep_what_is_not_known() {
    let wdl = "version 1.0
task t { input { String registry  String tag = \"1\" } command <<< >>> runtime { docker: \"~{registry}/x:~{tag}\" } }
";
    let repo = Repo::new(&[("a.wdl", wdl)]);
    assert_eq!(
        repo.text(&["containers"]),
        "~{registry}/x:1\n  task t  a.wdl:2  (not called)\n"
    );
}

#[test]
fn blame_lists_only_edits_that_reach_the_output() {
    let lib = format!(
        "version 1.0\nstruct S {{\n  Int n\n}}\n{}{}{}",
        task("a"),
        task("b"),
        task("c")
    );
    let main = "version 1.0
import \"lib.wdl\" as lib
workflow w {
  input { File f  File g  S s }
  call lib.a { input: x = f }
  call lib.b { input: x = a.out }
  call lib.c { input: x = g }
  Int n = s.n
  output { File one = b.out  File two = c.out  File three = a.log }
}
";
    let repo = Repo::new(&[("lib.wdl", &lib), ("main.wdl", main)]);
    repo.commit();
    let causes = |output: &str| -> Vec<String> {
        let v = repo.json(&["blame", output]);
        let causes = v["outputs"][0]["causes"].as_array().unwrap().iter();
        causes
            .map(|c| {
                let parts = c["parts"].as_array().unwrap().iter();
                let parts: Vec<String> = parts
                    .map(|p| format!("{}={}", s(&p["section"]), names(&p["names"]).join(",")))
                    .collect();
                let path = c["path"].as_array().unwrap().iter();
                let path: Vec<String> = path.map(|p| names(&p["path"]).join("/")).collect();
                format!("{} [{}] {}", s(&c["name"]), parts.join(" "), path.join(">"))
            })
            .collect()
    };
    assert_eq!(repo.run(&["blame", "one"]).status.code(), Some(1));

    // a command, one output, and two calls of which one matters
    let edited = lib.replacen("echo", "date", 1);
    repo.write("lib.wdl", &edited);
    repo.write(
        "main.wdl",
        &main
            .replace("x = a.out", "x = a.log")
            .replace("x = g", "x = f"),
    );
    assert_eq!(causes("one"), ["w [body=b] b", "a [command=] a>b"]);
    assert_eq!(causes("two"), ["w [body=c] c"]);
    assert_eq!(causes("w.three"), ["a [command=] a"]);

    // an edit to one output of a task
    repo.write("lib.wdl", &lib.replacen("\"l\"", "\"m\"", 1));
    repo.write("main.wdl", main);
    assert!(causes("one").is_empty());
    assert_eq!(causes("three"), ["a [output=log] a"]);

    // structs are not traced, but not hidden either
    repo.write("lib.wdl", &lib.replace("Int n", "Int n\n  Int m"));
    let out = repo.text(&["blame", "one"]);
    assert!(out.contains("not traced, but used by"), "{out}");
    let removed = main.replace("File two = c.out", "");
    repo.write("main.wdl", &removed);
    let err = String::from_utf8(repo.run(&["blame", "two"]).stderr).unwrap();
    assert!(err.contains("output `two` was removed"), "{err}");
}

#[test]
fn blame_names_the_commits_behind_each_edit() {
    let lib = format!("version 1.0\n{}{}", task("a"), task("b"));
    let main = "version 1.0
import \"lib.wdl\" as lib
workflow w {
  input { File f }
  call lib.a { input: x = f }
  call lib.b { input: x = a.out }
  output { File one = b.out }
}
";
    let repo = Repo::new(&[("lib.wdl", &lib), ("main.wdl", main)]);
    repo.commit_as("start");
    repo.git(&["branch", "-M", "main"]);
    repo.git(&["tag", "start"]);
    let commits = |revisions: &str| -> Vec<String> {
        let v = repo.json(&["blame", "one", revisions]);
        assert_eq!(v["unreadCommits"], 0);
        let mut found: Vec<String> = v["outputs"][0]["causes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                let commits = c["commits"].as_array().unwrap().iter();
                let commits: Vec<String> = commits
                    .map(|c| match c["onlyInOld"].as_bool() {
                        Some(true) => format!("-{}", s(&c["subject"])),
                        Some(false) => s(&c["subject"]),
                        None => "uncommitted".to_string(),
                    })
                    .collect();
                format!("{}: {}", s(&c["name"]), commits.join(", "))
            })
            .collect();
        found.sort();
        found
    };

    // each edit gets its own commits, and others to the same task are left out
    let a = lib.replacen("echo", "date", 1);
    repo.write("lib.wdl", &a);
    repo.commit_as("edit a");
    let log = a.replacen("\"l\"", "\"m\"", 1);
    repo.write("lib.wdl", &log);
    repo.commit_as("edit the log of a");
    repo.write("README.md", "docs");
    repo.commit_as("readme");
    let b = log.replace("echo", "printf");
    repo.write("lib.wdl", &b);
    repo.commit_as("edit b");
    assert_eq!(commits("start..HEAD"), ["a: edit a", "b: edit b"]);
    assert_eq!(commits("HEAD~1..HEAD"), ["b: edit b"]);

    // uncommitted edits come first
    repo.write("lib.wdl", &b.replace("printf", "cat"));
    assert_eq!(commits("start"), ["a: edit a", "b: uncommitted, edit b"]);
    let out = repo.text(&["blame", "one", "start"]);
    assert!(out.contains("    uncommitted edits\n"), "{out}");
    let out = repo.text(&["blame", "one"]);
    assert!(!out.contains("uncommitted"), "{out}");
    repo.write("lib.wdl", &b);

    // a task is followed to where it was before
    repo.git(&["mv", "lib.wdl", "tools.wdl"]);
    repo.write("main.wdl", &main.replace("lib.wdl", "tools.wdl"));
    repo.commit_as("move");
    assert_eq!(
        commits("start..HEAD"),
        [
            "a: edit a",
            "b: edit b",
            "w: move, edit b, edit the log of a, edit a"
        ]
    );

    // the old side has an edit that the new one lacks
    repo.git(&["checkout", "-q", "-b", "side", "start"]);
    repo.write("lib.wdl", &lib.replacen("echo", "true", 1));
    repo.commit_as("side edit");
    assert_eq!(commits("side..start"), ["a: -side edit"]);
    let out = repo.text(&["blame", "one", "side..start"]);
    assert!(
        out.contains("side edit  (only in the old version)"),
        "{out}"
    );

    // a version that can't be parsed leaves a gap
    repo.write("lib.wdl", "version 1.0\ntask {");
    repo.commit_as("break");
    repo.write("lib.wdl", &lib.replace("echo", "true"));
    repo.commit_as("repair");
    let v = repo.json(&["blame", "one", "start..side"]);
    assert_eq!(v["unreadCommits"], 2);
    let out = repo.text(&["blame", "one", "start..side"]);
    assert!(out.contains("incomplete: 2 commits"), "{out}");
    assert!(out.contains("commit not found"), "{out}");
}

const GATED: &str = "version 1.2
import \"lib.wdl\"
workflow w {
  input {
    File f
    Boolean fast = true
    Array[File] more = []
  }
  if (fast) { call lib.a { input: x = f } }
  if (!fast) { call lib.b { input: x = f } }
  scatter (m in more) { call lib.c { input: x = m } }
  if (read_string(b.out) == \"x\") { call lib.d { input: x = f } }
}
";

/// The tests of `w` in `GATED`, by whether `--tests` says they reach it.
fn reaching(repo: &Repo, args: &[&str], answer: &str) -> Vec<String> {
    let tests = repo.json(&[args, &["--tests"]].concat());
    let tests = tests.as_array().unwrap().iter();
    let tests = tests.filter(|t| t["reaches"] == answer);
    tests.map(|t| s(&t["name"])).collect()
}

fn gated() -> Repo {
    let lib = ["a", "b", "c", "d"].map(task).concat();
    let tests = "w:
  - name: plain
    inputs: {f: [x.txt]}
  - name: slow
    inputs: {f: [x.txt], fast: [false]}
  - name: both
    inputs: {f: [x.txt], fast: [true, false]}
  - name: more
    inputs: {$together: {f: [x.txt], more: [[y.txt]]}}
";
    Repo::new(&[
        ("lib.wdl", &format!("version 1.2\n{lib}")),
        ("main.wdl", GATED),
        ("main.yaml", tests),
    ])
}

#[test]
fn tests_that_skip_the_change_are_marked() {
    let repo = gated();
    let of = |name, answer| reaching(&repo, &["impact", name], answer);
    assert_eq!(of("a", "yes"), ["plain", "both", "more"]);
    assert_eq!(of("a", "no"), ["slow"]);
    assert_eq!(of("b", "yes"), ["slow", "both"]);
    assert_eq!(of("c", "yes"), ["more"]);
    assert_eq!(of("c", "maybe"), Vec::<String>::new());
    // depends on what a task computes
    assert_eq!(of("d", "maybe").len(), 4);
    assert_eq!(of("w", "yes").len(), 4);

    let tests = repo.json(&["impact", "a", "--tests"]);
    let why = serde_json::json!([
        {"file": "main.wdl", "line": 9, "expression": "fast", "is": "false"}
    ]);
    assert_eq!(tests[1]["because"], why);
    assert_eq!(tests[0]["because"], serde_json::json!([]));
    let out = repo.text(&["impact", "a"]);
    assert!(out.contains("tests that cover this: 3\n"), "{out}");
    let miss = "    1 doesn't reach it: slow\n      `fast` is false  main.wdl:9\n";
    assert!(out.contains(miss), "{out}");
    let out = repo.text(&["impact", "d"]);
    let maybe = "more  (may not reach it)\n      `read_string(b.out) == \"x\"` is unknown";
    assert!(out.contains(maybe), "{out}");

    // a target is left out only if none of its tests reach the change
    let commands = |name| {
        let out = repo.run(&["impact", name, "--tests"]);
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (text(out.stdout), text(out.stderr))
    };
    let (out, note) = commands("a");
    assert_eq!(out, "sprocket test main.wdl --exact --target w\n");
    assert!(note.contains("also run 1 test that doesn't"), "{note}");
    repo.write(
        "main.yaml",
        "w:\n  - name: slow\n    inputs: {f: [x.txt], fast: [false]}\n",
    );
    let (out, note) = commands("a");
    assert_eq!(out, "");
    assert!(note.contains("left out 1 test that doesn't"), "{note}");
    let out = repo.text(&["impact", "a"]);
    assert!(out.contains("no sprocket test reaches this"), "{out}");

    // inputs that can't be followed
    for inputs in ["{f: [x.txt], a.x: [y.txt]}", "{f: x.txt}", "{fast: []}"] {
        repo.write(
            "main.yaml",
            &format!("w:\n  - name: odd\n    inputs: {inputs}\n"),
        );
        assert_eq!(of("a", "maybe"), ["odd"], "{inputs}");
    }
}

#[test]
fn a_test_that_reached_the_old_version_counts() {
    let repo = gated();
    repo.commit();
    let edit = |from: &str, to: &str| repo.write("main.wdl", &GATED.replace(from, to));
    let of = |answer| reaching(&repo, &["impact", "--diff"], answer);
    // a step that only `slow` ran, and now nothing does
    edit("if (!fast) {", "if (false) {");
    assert_eq!(of("yes"), ["slow", "both"]);
    assert_eq!(of("no"), ["plain", "more"]);
    edit("  if (!fast) { call lib.b { input: x = f } }\n", "");
    assert!(of("yes").contains(&"slow".to_string()));
    assert!(!of("no").contains(&"slow".to_string()));
    // an argument of a step that doesn't run
    edit("{ input: x = m }", "{ input: x = f }");
    assert_eq!(of("yes"), ["more"]);
    // a new default is read whatever the test passes
    edit("fast = true", "fast = false");
    assert_eq!(of("yes").len(), 4);
}

#[test]
fn tests_in_a_submodule_run_there() {
    let lib = format!("version 1.0\n{}", task("a"));
    let sub = Repo::new(&[("t/a.wdl", &lib), ("t/a.yaml", "a:\n  - name: smoke\n")]);
    sub.commit();
    let repo = Repo::new(&[
        ("b.wdl", &lib),
        ("b.yaml", "a:\n  - name: smoke\n"),
        (".waddle.toml", "test-command = \"mine {file}\"\n"),
    ]);
    repo.commit();
    let url = sub.path().to_str().unwrap();
    let allow = "protocol.file.allow=always";
    repo.git(&["-c", allow, "submodule", "--quiet", "add", url, "my lib"]);

    let command = "(cd 'my lib' && sprocket test t/a.wdl --exact --target a";
    let tests = repo.json(&["impact", "my lib/t/a.wdl:a", "--tests"]);
    assert_eq!(tests[0]["submodule"], "my lib");
    assert_eq!(s(&tests[0]["targetCommand"]), format!("{command})"));
    assert_eq!(
        s(&tests[0]["command"]),
        format!("{command} --filter smoke)")
    );
    let tests = repo.json(&["impact", "b.wdl:a", "--tests"]);
    assert!(tests[0]["submodule"].is_null());
    assert_eq!(tests[0]["command"], "mine b.wdl");

    let settings = |text| {
        repo.write("my lib/.waddle.toml", text);
        repo.run(&["impact", "my lib/t/a.wdl:a", "--tests"])
    };
    let out = settings("test-command = \"make {file}\"\n").stdout;
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "(cd 'my lib' && make t/a.wdl)\n"
    );
    let err = String::from_utf8(settings("nope = 1\n").stderr).unwrap();
    assert!(err.contains("my lib: settings not used"), "{err}");
}

#[test]
fn called_leaves_out_tasks_that_nothing_calls() {
    let image = |t: String| t.replace("  output {", "  runtime { docker: \"img\" }\n  output {");
    let lib = format!(
        "version 1.0\nstruct S {{ Int n }}\n{}{}",
        image(task("used")),
        image(task("spare").replace("File x", "File x\n    S? s"))
    );
    let main = "version 1.0\nimport \"lib.wdl\"\nworkflow w {\n  input { File f }\n  call lib.used { input: x = f }\n}\n";
    let repo = Repo::new(&[
        ("lib.wdl", &lib),
        ("lib.yaml", "used: [{name: u}]\nspare: [{name: s}]\n"),
        ("main.wdl", main),
    ]);
    repo.commit();
    let named = |v: &Value| -> Vec<String> {
        let items = v.as_array().unwrap().iter();
        items.map(|i| s(&i["name"])).collect()
    };
    let both = |args: &[&str]| {
        let out = repo.run(args);
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (text(out.stdout), text(out.stderr))
    };
    for command in ["list", "containers", "tests"] {
        assert!(repo.text(&[command]).contains("spare"), "{command}");
        let (out, note) = both(&[command, "--called"]);
        assert!(out.contains("used") && !out.contains("spare"), "{out}");
        assert!(
            note.contains("hid 1 task that nothing here calls"),
            "{note}"
        );
    }
    assert!(repo.text(&["list", "--called"]).contains("struct S"));

    repo.write("lib.wdl", &lib.replace("echo", "date"));
    assert_eq!(named(&repo.json(&["diff"])["changes"]).len(), 2);
    let v = repo.json(&["impact", "--diff", "--called"]);
    assert_eq!(named(&v["changes"]), ["used"]);
    assert_eq!(named(&v["tests"]), ["u"]);
    let (_, note) = both(&["diff", "--called"]);
    assert!(
        note.contains("hid 1 change to tasks that nothing"),
        "{note}"
    );

    // the test of a task that only uses an edited struct
    repo.write("lib.wdl", &lib.replace("Int n", "Float n"));
    assert_eq!(named(&repo.json(&["impact", "--diff", "--tests"])), ["s"]);
    let args = ["impact", "--diff", "--tests", "--called"];
    assert!(repo.json(&args).as_array().unwrap().is_empty());
    assert!(both(&args).1.contains("hid 1 test of"));

    // edited, and its only call removed
    repo.write("lib.wdl", &lib.replace("echo", "date"));
    repo.write("main.wdl", &main.replace("call lib.used", "call lib.spare"));
    let v = repo.json(&["diff", "--called"]);
    assert_eq!(named(&v["changes"]), ["used", "spare", "w"]);

    for flag in [&["--called"][..], &["--min", "docs"]] {
        let out = repo.run(&[&["impact", "used"], flag].concat());
        assert_eq!(out.status.code(), Some(2));
    }
}

#[test]
fn loops_are_followed_item_by_item() {
    let main = "version 1.2
import \"lib.wdl\"
workflow w {
  input { Array[String] names = []
    File f }
  scatter (n in names) {
    if (n == \"x\") { call lib.a { input: x = f } }
  }
  if (length(select_all(a.out)) == 0) { call lib.b { input: x = f } }
}
";
    let repo = Repo::new(&[
        (
            "lib.wdl",
            &format!("version 1.2\n{}{}", task("a"), task("b")),
        ),
        ("main.wdl", main),
        (
            "main.yaml",
            "w:
  - name: some
    inputs: {f: [f], names: [[p, x, p]]}
  - name: others
    inputs: {f: [f], names: [[p, q]]}
",
        ),
    ]);
    let of = |name, answer| reaching(&repo, &["impact", name], answer);
    assert_eq!(of("a", "yes"), ["some"]);
    assert_eq!(of("a", "no"), ["others"]);
    // what a loop collects is only known as far as its items are alike
    assert_eq!(of("b", "maybe"), ["some", "others"]);
}

#[test]
fn coverage_shows_what_tests_leave_out() {
    let main = "version 1.2
import \"lib.wdl\"
import \"sub.wdl\"
workflow w {
  input {
    File f
    Boolean fast = true
    Boolean strict
    Array[File] more = []
    String? label
    Int threads = 2
  }
  if (fast) { call sub.inner { input: f = f, n = 1 } }
  scatter (m in more) { call lib.a { input: x = m } }
  if (length(more) > 5) {
    if (strict) { call lib.b { input: x = f } }
  }
  if (read_string(f) == \"x\") { call lib.b as late { input: x = f } }
  if (true) { call lib.b as always { input: x = f } }
  if (fast) { call lib.b as again { input: x = f } }
  output {
    File one = always.out
    File two = always.log
  }
}
";
    let sub = "version 1.2
import \"lib.wdl\"
workflow inner {
  input { File f
    Int n }
  if (n > 0) { call lib.a { input: x = f } }
}
";
    let lib = ["a", "b", "c"].map(task).concat();
    let tests = "w:
  - name: plain
    inputs: {f: [x], strict: [true], more: [[], [y]]}
    assertions:
      outputs: {one: [{Defined: true}], two: []}
      custom: {look: [one]}
  - name: slow
    inputs: {f: [x], strict: [true], fast: [false]}
";
    let repo = Repo::new(&[
        ("lib.wdl", &format!("version 1.2\n{lib}")),
        ("sub.wdl", sub),
        ("main.wdl", main),
        ("main.yaml", tests),
    ]);
    let all = || repo.json(&["tests", "--coverage"]);
    let of = |all: &Value, name: &str| {
        let mut defs = all.as_array().unwrap().iter();
        defs.find(|d| d["name"] == name).unwrap()["coverage"].clone()
    };
    let v = all();
    let w = of(&v, "w");
    let branches: Vec<(String, Value)> = w["branches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| (s(&b["expression"]), b["covered"].clone()))
        .collect();
    let covered = |yes, no| serde_json::json!({"true": yes, "false": no});
    assert_eq!(
        branches,
        [
            // repeated, but one condition; `if (true)` has no other way to go
            ("fast".to_string(), covered("yes", "yes")),
            (
                "more".to_string(),
                serde_json::json!({"empty": "yes", "one item": "yes", "several items": "no"})
            ),
            ("length(more) > 5".to_string(), covered("no", "yes")),
            ("strict".to_string(), covered("no", "no")),
            (
                "read_string(f) == \"x\"".to_string(),
                covered("maybe", "maybe")
            ),
        ]
    );
    assert_eq!(
        w["outputs"],
        serde_json::json!({"checked": ["one"], "unchecked": ["two"], "testsWithCustomChecks": 1})
    );
    assert_eq!(
        w["inputs"],
        serde_json::json!({"neverSet": ["label", "threads"], "oneValue": {"strict": true}})
    );
    // run only through `w`
    let inner = of(&v, "inner");
    assert_eq!(inner["runs"], "yes");
    assert_eq!(inner["branches"][0]["covered"], covered("yes", "no"));
    assert_eq!(of(&v, "a")["runs"], "yes");
    assert_eq!(of(&v, "c")["runs"], "no");

    let out = repo.text(&["tests", "--coverage"]);
    for part in [
        "  branches: 5 of 11 covered, 2 unknown until run\n",
        "`more` is never several items  main.wdl:14\n",
        "`strict` is never reached  main.wdl:16\n",
        "`read_string(f) == \"x\"` can't be told without a run  main.wdl:18\n",
        "outputs checked: 1 of 2, not counting custom checks in 1 test\n    never checked: two\n",
        "inputs never set: label, threads\n",
        "inputs that never vary: strict = true\n",
        "task c  lib.wdl:18\n  no test runs it\n",
    ] {
        assert!(out.contains(part), "{part}\n{out}");
    }

    // one that should fail may stop before it gets anywhere
    repo.write(
        "main.yaml",
        &format!("{tests}    assertions: {{should_fail: true}}\n"),
    );
    let w = of(&all(), "w");
    assert_eq!(w["branches"][0]["covered"], covered("yes", "maybe"));
    let out = repo.run(&["tests", "--coverage", "--missing"]);
    assert_eq!(out.status.code(), Some(2));
}
