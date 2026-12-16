---
name: waddle
description: Navigate WDL workflows and trace what a change affects, using the `waddle` command. Use when working in a repository with .wdl files to find or read tasks and workflows, see what calls them, work out which downstream steps and final outputs an edit can change, explain where a workflow output comes from or why it changed, review a WDL diff or branch, list the container images tasks run in, or choose which sprocket tests to run.
---

# waddle

`waddle` reads every WDL file in the current git repository, follows imports
and calls between them, and answers questions about the whole. It only reads
files. Prefer it to text search for questions about structure: it knows that
`call align_tasks.align as realign` runs the task `align`, and which
section of a task each line is in.

## Which command

| Question | Command |
|---|---|
| What is in this repo or file? | `waddle list [PATH]`, `--long` for inputs and outputs |
| Where is X defined, and what does it say? | `waddle find X --show` |
| Which commands use this tool or flag? | `waddle grep --in command REGEX` |
| What calls this task? What uses this struct? | `waddle callers X` |
| What could change if I edit this task? | `waddle impact X` |
| What did these edits change, and what do they break? | `waddle diff` |
| What do these edits affect? | `waddle impact --diff --summary` |
| Where does this final output come from? | `waddle why OUTPUT` |
| An output changed. Which edits could have done it? | `waddle blame OUTPUT` |
| How does this task reach that output? | `waddle why OUTPUT --from X` |
| Which image does this task use? Which tasks use this image? | `waddle containers REGEX` |
| Which tests should I run? | `waddle impact --diff --tests` |
| What has no tests? | `waddle tests --missing` |
| What do the tests leave out? | `waddle tests --coverage` |

Where a shared library has many tasks that this repository doesn't use,
`--called` leaves them out of `list`, `diff`, `impact --diff`, `containers` and
`tests`. Don't use it when working on the library itself.

If a name is defined in more than one file, use `file.wdl:name`. For outputs,
use `workflow.output`.

`diff` and `impact --diff` compare the files on disk with `HEAD`. Give them
`REV`, `A..B`, or `main...` for what the current branch changed since it left
`main`.

## Editing a task

1. Before: `waddle impact X`, to see which steps and final outputs depend on it.
2. After: `waddle impact --diff`. Fix anything under "this breaks". Check that
   the affected outputs are the ones you meant to change.
3. `waddle impact --diff --tests` prints the relevant `sprocket test` commands,
   and nothing if there are none. Look at them before running them: they run
   the workflow's tasks, which can be slow and need containers. Each one runs
   every test of its target, even those that skip the change. To run only some,
   pick tests from `waddle impact --diff --tests --json` and run the `command`
   of each: `reaches` is `no` if the test's inputs keep it from the change,
   `maybe` if that depends on what a task computes, and `because` gives the
   conditions. For a `maybe`, read the condition and the test. If it is
   the same as `targetCommand`, it runs the whole target. If the commands don't
   work in this repository, see [Settings](#settings).
4. `sprocket check` for types and syntax, which waddle doesn't check.

## Adding tests

1. `waddle tests --missing` lists tasks and workflows without any.
2. `waddle tests --coverage` lists branches that no test takes, outputs that no
   test checks, and inputs that no test varies. It reads the test files and
   doesn't run them, so it can't say whether they pass.
3. Treat the list as places to look, not a target. A branch that is "never
   reached" or "never true" is usually worth a test; an empty `scatter` or an
   unset tuning option often isn't. Say which gaps you chose to leave.

## Reviewing a branch

1. `waddle diff main... --min results` lists what can change results, without
   documentation and resource edits.
2. `waddle impact --diff main... --summary` adds how many final outputs each
   change reaches.
3. For a surprising result, `waddle why OUTPUT --from X` shows the route.

## Explaining a changed output

1. `waddle blame OUTPUT REV`, where `REV` made the old result. `A..B` compares
   two versions. It lists only the edits that can reach the output, nearest
   first, with the commits that made each one and the route it takes.
2. Read those edits with `git show COMMIT -- FILE`, or `git diff` if no commits
   are listed. They are suspects, not proof: a list of one
   still doesn't show that the edit did it.
3. If it lists none, look outside the WDL: the input files, the values passed to
   the workflow, and the tools behind container tags that can move.

## Reading the answers

- "Affected" means it could differ, not that it will. waddle doesn't read shell
  commands, so a changed input is assumed to affect every output of a task.
  Report it as "can affect", and read the command if it matters.
- "Not affected" is only as good as what waddle could see. Pass on any
  `not compared`, `incomplete` or `not traced` message, and don't report a
  change as safe when there is one.
- A submodule that isn't checked out hides everything inside it, and waddle warns
  about it. Ask before running `git submodule update --init --recursive`, which
  downloads it.
- "Resources only" (memory, disk, retries) is not traced downstream, but too
  little memory can still make the task fail.
- "Only adds map entries" means existing runs are unchanged; runs that use a
  new key take paths that weren't possible before. waddle doesn't read input
  JSON files, so it can't tell which keys a given run uses.
- Images from `waddle containers` assume workflow inputs at their defaults. One
  with `~{...}` in it is only known at run time. Prefer this to searching for
  `docker:`, which often holds only a variable.
- Calls to imports outside the repository appear as steps, but nothing inside
  them is visible.

## Settings

`.waddle.toml` at the root of the repository can change the test commands that
`impact` prints: one for all tests of a target, one for a single test. `{file}`
becomes the path of the WDL file, `{target}` the task or workflow, and `{test}`
the name of the test. For example, with fixtures somewhere other than `test/fixtures`:

```toml
test-command = 'sprocket test {file} --exact --target {target} --fixtures-dir "$PWD/tests/fixtures"'
single-test-command = 'sprocket test {file} --exact --target {target} --filter {test} --fixtures-dir "$PWD/tests/fixtures"'
```

or through `make`:

```toml
test-command = "make wdl-test WDL={file} TARGET={target}"
single-test-command = "make wdl-test WDL={file} TARGET={target} TEST={test}"
```

Don't put quotes around the placeholders: waddle quotes a name when it needs it.
Suggest one that fits the repository, and ask before adding the file.

The commands come from the repository's `.waddle.toml`. On a branch you or the
user didn't write, read that file before running them. Tests in a submodule
run inside it and use the `.waddle.toml` there.
`waddle --help` lists the other settings.

## JSON

Every command except `skill` takes `--json`. Use it to
count, filter or compare. `graph` is the whole repository and can be very
large, so filter it rather than printing it.

```sh
# final outputs that a task can affect
waddle impact X --json | jq -r '.entryPoints[] | .workflow, "  " + .affectedOutputs[]'

# changes that can affect results, and the outputs each one reaches
waddle impact --diff --json | jq '.changes[] | select(.effect == "results") | {id, reaches}'

# problems the edits introduce, and gaps in the answer
waddle impact --diff --json | jq '{broken, notCompared, skipped}'
```

An `id` is `file::kind::name`. `effect` is `formatting`, `docs`, `resources`,
`type` or `results`.

Exit codes: 0 for an answer, even if it lists broken calls; 1 when `list`,
`find`, `grep` or `containers` matches nothing, `why --from` finds no route, or `blame` finds no edit; 2 for errors,
such as an unknown name.
