# wdl-waddle

Find, search, diff and trace the impact of changes in
[WDL](https://openwdl.org) workflows.

```console
$ waddle impact mark_duplicates
task mark_duplicates  tasks/align.wdl:13
  called by workflow germline  main.wdl:13

affected in workflow germline  main.wdl:6
  mark_duplicates  (starts here)
  call_variants  (via bam)
  annotate  (via vcf)
  outputs affected: 3 of 4
    bam, duplicate_metrics, variants

$ waddle why variants --from align
output variants  in workflow germline  main.wdl:21
  align
  mark_duplicates  (via bam)
  call_variants  (via bam)
  annotate  (via vcf)
```

## Install

```sh
cargo install --path .
```

This installs the command as `waddle`.

## Commands

Run these anywhere in a git repository.

| Command | Shows |
|---|---|
| `waddle list [PATH]` | Tasks, workflows, structs and enums. `--long` adds inputs and outputs |
| `waddle find NAME...` | Definitions, steps, inputs and outputs by name. `*` is a wildcard, `--kind` filters, `--show` prints the source |
| `waddle grep REGEX` | Matching lines, with the task and section each is in. `--in command` searches only commands |
| `waddle callers NAME` | What calls a task or workflow, or uses a struct or enum |
| `waddle diff [REVISIONS]` | What changed, whether it can change results, and the calls it breaks |
| `waddle impact NAME` | Downstream steps, affected final outputs, and the tests that cover it |
| `waddle impact --diff [REVISIONS]` | The same, for everything that changed. `--summary` leaves out the steps |
| `waddle why OUTPUT` | The steps and workflow inputs a final output depends on. `--from NAME` shows the shortest way there from one task |
| `waddle blame OUTPUT [REVISIONS]` | The edits that can have changed a final output, the commits that made them, and how each one reaches it |
| `waddle containers [REGEX]` | Every image and the tasks that run in it. `REGEX` picks images, version comments or tasks |
| `waddle tests` | Which tasks and workflows have `sprocket test` definitions. `--missing` lists those without, `--coverage` what the tests leave out |
| `waddle graph` | All definitions, calls, type uses, data flow and tests, as JSON |
| `waddle skill` | Instructions for AI agents |

`list`, `diff`, `impact --diff`, `containers` and `tests` take `--called`, which
leaves out tasks that nothing in the repository calls, as in a shared library
that holds more than one pipeline needs. A note on stderr says how many. In a
diff, a task stays if either version calls it. Workflows always stay, and so do
the tasks they call, even if nothing calls the workflow.

When two files define the same name, use `file.wdl:name`.

`REVISIONS` is one of:

- `REV`: the files on disk compared with `REV`. This is the default, with `HEAD`.
- `A..B`: `B` compared with `A`.
- `A...B`: what `B` changed since it left `A`, as in a pull request. `main...`
  means the current branch.

Every command except `skill` takes `--json`. Output is coloured in a
terminal; `--color never` or `NO_COLOR=1` turns that off.

`list`, `find`, `grep` and `containers` exit with 1 when nothing matches, as do
`why --from` when the output doesn't depend on that task and `blame` when no edit
can affect the output. Errors exit with 2.

## What counts as a change

`diff` gives each change its strongest effect:

| Effect | Changed |
|---|---|
| can change results | commands, outputs, workflow steps, the container, GPU and other accelerator settings, and any input or variable not listed below |
| type definition | a struct or enum |
| only adds map entries | a map literal that gained keys, where the others kept their values and the map is only used as `map[key]` |
| resources only | memory, CPU, disk, retries and other `runtime`, `requirements` and `hints` entries, and the inputs and variables that only feed them |
| documentation only | `meta`, `parameter_meta` |
| formatting or comments only | whitespace and WDL comments |

`--min resources` hides the last two. `--min results` hides resources as well.

`impact --diff` follows changes to results through the workflows. The others
are listed but not followed:

- A resource change can still make its own task fail, by running out of memory
  for example, so the task's tests are listed. If the command can see the
  resources it was given, through `~{task.cpu}`, `nproc` or `cpu_count`, the
  change can affect results.
- For a struct or enum, waddle names the tasks and workflows that use it.
- New entries in a map that is only looked up by key, such as a container per
  reference, can't change a run that worked before: that run looked up a key
  that was already there. waddle names the new keys and lists the tests, which
  may use one. A map that is an output, passed whole to a call, or given to a
  function such as `keys()` is traced like any other change.

### Renamed tasks

A removed and an added task or workflow count as one that was renamed if enough
of their lines are the same, so `diff` can show what else changed:

```
renamed task call_variants_germline  tasks/variants.wdl:3
  was tasks/variants.wdl:call_variants (93% the same)
  command
  input: phasing
  => can change results
```

The line is drawn at 70%, or 50% for one that kept its name and changed file.
[Settings](#settings) can move it.

### Finding what changed an output

```console
$ waddle blame variants main...
output variants  in workflow germline  main.wdl:21
  2 of 3 changes can affect it, nearest first

modified task call_variants  tasks/variants.wdl:3
  runtime: docker
  changed in
    4e1f0c2  2026-03-09  Update DeepVariant to 1.9
  reaches it through
    call_variants
    annotate  (via vcf)

modified workflow germline  main.wdl:6
  body: align
  changed in
    b07d95a  2026-03-11  Pass read groups to the aligner
    91c3e6f  2026-03-04  Align with minimap2
  reaches it through
    align
    mark_duplicates  (via bam)
    call_variants  (via bam)
    annotate  (via vcf)
```

`blame` leaves out edits that can't reach the output, and shows only the parts
of each definition that can. It narrows down the suspects; it can't tell which
one did it. Data, inputs and tools outside the WDL can change an output too.

`changed in` lists every commit in the range that touched those parts, newest
first, and is left out when all the edits have one source. Tasks are followed
through moves and renames. Merge commits are skipped, so an edit made while
resolving a conflict isn't listed. If `A..B` have diverged,
commits that only `A` has are marked `only in the old version`.

### Broken calls

`diff` and `impact --diff` also report calls that the change breaks: a missing
task, workflow or import, an output or input that no longer exists, or a
required input that isn't passed. They don't check types; `sprocket check` does.

### Tests

`impact` lists [`sprocket test`](https://sprocket.bio) tests that target the
changed definition or anything that calls it. It follows each test's inputs
through the `if`s and `scatter`s on the way, and says which tests never get to
the change:

```
tests that cover this: 2
  sprocket test main.wdl --exact --target germline
    trio
    gpu [slow]
    1 doesn't reach it: cpu
      `use_gpu` is false  main.wdl:31
```

A condition that depends on what a task computes is only known when the test
runs. Tests that it decides about are marked `may not reach it`, with the
condition. With `--diff`, a test counts if it gets to the change in either
version, so removing a step doesn't hide the tests that ran it.

To run the tests after an edit:

```sh
waddle impact --diff --tests | sh
```

Targets where no test reaches the change are left out. Each command runs every
test of its target. To run fewer, take the `command` of single tests from
`--tests --json`, where `reaches` is `yes`, `maybe` or `no` and `because` holds
the conditions:

```sh
waddle impact --diff --tests --json | jq -r '.[] | select(.reaches != "no") | .command'
waddle impact --diff --tests --json | jq -r '.[] | select(.tags | index("quick")) | .command'
```

Or add `--filter NAME` or `--include-tag TAG` to the `sprocket test` command
yourself. `--exact` applies to both `--target` and `--filter`, so give the
test's full name. Leave `--exact` out to match part of a name, but then
`--target` also runs the tests of any other task or workflow in the file whose
name contains it.

#### What the tests leave out

```console
$ waddle tests --coverage
workflow germline  main.wdl:6
  branches: 5 of 9 covered, 2 unknown until run
    `use_gpu` is never false  main.wdl:31
    `length(bams) > 1` can't be told without a run  main.wdl:44
    `samples` is never empty  main.wdl:52
  outputs checked: 2 of 4
    never checked: duplicate_metrics, phase_stats
  inputs never set: regions_bed
  inputs that never vary: phase = true
```

waddle works this out from the test files, without running anything. It says
nothing about whether the tests pass, or what happens inside commands.

- **Branches**: the ways each `if` and `scatter` can go, in any test that gets
  there, also through a workflow that calls this one. An `if` has two, a
  `scatter` three: no items, one, or several. One that goes the same way
  whatever the inputs are is left out. Ways that depend on what a task computes,
  or come after the point where a test may fail on purpose, are unknown.
- **Outputs checked**: those with an assertion in a test of that task or
  workflow itself. `Defined: true` counts, though it only shows that there is an
  output. Programs under `custom` may check others, which waddle can't see.
- **Inputs**: those that can be left out and always are, and Booleans with one
  value in every test. Inputs that only set resources are left out.

Not every gap needs a test. `--json` has the same for each task and workflow,
under `coverage`, including those without gaps.

#### Tests in submodules

The tests of a submodule run inside it, as in `(cd lib && sprocket test ...)`,
so that sprocket finds their fixtures, and with the submodule's own
[settings](#settings). In JSON, `submodule` says which one a test is in.

## Containers

```console
$ waddle containers deepvariant
google/deepvariant:1.10.0
  task make_examples  tasks/deepvariant.wdl:3  # CPU build
  task call_variants  tasks/deepvariant.wdl:6  (one of 2)

google/deepvariant:1.10.0-gpu
  task call_variants  tasks/deepvariant.wdl:6  (one of 2)
```

waddle follows variables, structs, maps and call inputs to find each image,
starting from the workflows that nothing calls, with their inputs at the
defaults.

- `(one of N)`: the task can run in several images, for example because of an
  `if`. waddle lists them all without working out which conditions are true.
- `(by default)`: a workflow input can change it.
- `(not called)`: nothing in the repository calls the task, so inputs without a
  default are unknown.
- `~{...}` in an image: only known at run time, such as a value read from a file.

The comment after the setting is shown too, as it often gives the version of an
image pinned by digest.

## What "affected" means

Affected means *could* differ, not *will*. waddle doesn't look inside commands,
so a task given a changed input is assumed to change all its outputs, and a
changed default counts even where every call passes its own value.
Sub-workflows are followed output by output, separately for each call.

Some things are out of sight:

- Imports from URLs and WDL 1.4 module paths. A step that calls one is treated
  like a task. The exception is a `raw.githubusercontent.com` URL for a branch
  of the repository you are in, going by its git remotes: that means the local
  file.
- [Submodules](#submodules) that your clone doesn't have in full.
- Files that don't parse. `diff` refuses to compare them; `impact NAME`, `why`
  and `containers` say that the answer is incomplete.

## Submodules

WDL files in a checked-out submodule are treated like the rest of the
repository: calls into them are followed, and searches include them.

When comparing versions, waddle reads each submodule at the commit that version
pins, so a bump shows up as changes to individual tasks. Uncommitted edits in a
submodule are included when you compare with the files on disk.

waddle never fetches anything. What your clone lacks is left out:

- If a submodule isn't checked out, calls into it appear as steps, but nothing
  inside them is visible. Commands that read the files on disk warn about it;
  `git submodule update --init --recursive` gets the files.
- If a pinned commit is missing, `diff`, `impact --diff` and `blame` leave out
  that submodule and say `not compared`. `git -C path/to/submodule fetch`
  usually gets the commit.
- A submodule that has since been removed, or replaced by ordinary files, can't
  be compared with versions from before that.

`blame` names the commit that bumped the submodule, not the ones inside it. From
inside a submodule, waddle sees only that submodule; `waddle -C path/to/parent`
includes the workflows that call it.

## Settings

Put a `.waddle.toml` at the root of a repository to change these. The values
shown are the defaults.

```toml
# what `impact` prints to run the tests of one target, from the root.
# {file} is the path of the WDL file, {target} the task or workflow
test-command = "sprocket test {file} --exact --target {target}"

# what `impact --tests --json` gives to run one test, named {test}. If only
# test-command is set, that is used here too
single-test-command = "sprocket test {file} --exact --target {target} --filter {test}"

# how much of two definitions must be the same, from 0 to 1, for one to be the
# other renamed, or moved to another file under the same name
rename-similarity = 0.7
move-similarity = 0.5
```

Set both commands if your tests need more options or run through something like
`make`:

```toml
test-command = 'sprocket test {file} --exact --target {target} --fixtures-dir "$PWD/tests/fixtures"'
single-test-command = 'sprocket test {file} --exact --target {target} --filter {test} --fixtures-dir "$PWD/tests/fixtures"'
```

The fixtures path must be absolute: sprocket 0.35 looks for a relative one
beside each WDL file. That is also why setting `fixtures_dir` in `sprocket.toml`
doesn't work for a path you can commit.

waddle quotes the file, target and test names it fills in, so a name with spaces
or shell characters stays one word; don't put quotes around the placeholders
yourself. The rest of the command is printed as
written: treat a `.waddle.toml` like a Makefile, and read it before running
commands from a branch you don't trust. That goes for the one in a submodule
too, which sets the commands for the submodule's tests.

## Agents

`waddle skill` prints a [skill](skills/waddle/SKILL.md) that tells an agent when
and how to use waddle. Point an agent at the command, or install the skill. For
Claude Code:

```sh
mkdir -p ~/.claude/skills/waddle
waddle skill > ~/.claude/skills/waddle/SKILL.md
```

Run the second line again after updating waddle. The printed skill names the
version and commit that it came from, as in `waddle --version`, so an agent can
tell when it is out of date.

## Graph JSON

`dataFlow` has one entry per workflow. Its `edges` join `nodes` by `id`, and
each has a `kind`:

- `data`: the value is used. `fromOutput` and `toInput` name the call output
  and input, where there is one.
- `control`: an `if` or `scatter` around the target reads the value.
- `order`: `after`, which passes no data.

A call whose `to` is `null` goes to a definition waddle can't see.

## Development

```sh
cargo test
cargo build && uv run scripts/crosscheck.py tests/crosscheck
```

The second compares the answers of `impact` and `why` with ones worked out
separately from [miniwdl](https://github.com/chanzuckerberg/miniwdl)'s reading
of the same files. It takes any directory of WDL up to 1.2. Parsing is by
sprocket's [`wdl-ast`](https://crates.io/crates/wdl-ast).

## License

[MIT](LICENSE)
