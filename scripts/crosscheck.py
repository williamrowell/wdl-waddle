# /// script
# dependencies = ["miniwdl"]
# ///
"""Compare waddle with answers worked out from miniwdl's reading of the same files.

    cargo build && uv run scripts/crosscheck.py DIR

1. Within each workflow: what is downstream of each step?
2. Across sub-workflows: which final outputs does each task reach, according to
   `impact` and to `why`?

Neither check shares code with waddle. miniwdl reads WDL up to 1.2. Exits 1 on
any difference.
"""

import json
import pathlib
import subprocess
import sys

import WDL

root = pathlib.Path(sys.argv[1]).resolve()
waddle = pathlib.Path(__file__).parent.parent / "target/debug/waddle"
graph = json.loads(subprocess.check_output([waddle, "-C", root, "graph", "--json"]))


def reach(edges, start):
    seen, todo = set(), [start]
    while todo:
        for node in edges.get(todo.pop(), ()):
            if node not in seen:
                seen.add(node)
                todo.append(node)
    return seen - {start}


def ours(flow):
    edges = {}
    for e in flow["edges"]:
        if e["kind"] != "order":
            edges.setdefault(e["from"], set()).add(e["to"])
    nodes = {n["id"]: (n["kind"], n["name"]) for n in flow["nodes"]}
    return {
        name: {nodes[i] for i in reach(edges, id) if nodes[i][0] in ("step", "output")}
        for id, (kind, name) in nodes.items()
        if kind == "step"
    }


def theirs(workflow):
    nodes = {}

    def walk(items, parents, output=False):
        for n in items or []:
            nodes[n.workflow_node_id] = (n, parents, output)
            if isinstance(n, WDL.Tree.WorkflowSection):
                for g in n.gathers.values():
                    nodes[g.workflow_node_id] = (g, [], False)
                walk(n.body, parents + [n.workflow_node_id])

    walk(workflow.inputs, [])
    walk(workflow.body, [])
    walk(workflow.outputs, [], output=True)
    edges = {}
    for id, (n, parents, _) in nodes.items():
        for dep in [*n.workflow_node_dependencies, *parents]:
            edges.setdefault(dep, set()).add(id)

    def label(id):
        n, _, output = nodes[id]
        if isinstance(n, WDL.Tree.Call):
            return ("step", n.name)
        return ("output", n.name) if output else None

    return {
        n.name: {label(i) for i in reach(edges, id)} - {None}
        for id, (n, _, _) in nodes.items()
        if isinstance(n, WDL.Tree.Call)
    }


steps = bad = 0
for flow in graph["dataFlow"]:
    file = flow["workflow"].split("::")[0]
    a, b = ours(flow), theirs(WDL.load(str(root / file)).workflow)
    for step in sorted(a.keys() | b.keys()):
        steps += 1
        x, y = a.get(step, set()), b.get(step, set())
        if x != y:
            bad += 1
            print(f"{file} {step}: only waddle {sorted(x - y)}, only miniwdl {sorted(y - x)}")
print(f"{steps} steps in {len(graph['dataFlow'])} workflows, {bad} differ")


def names(node):
    """Every name an expression or declaration reads."""
    if isinstance(node, WDL.Expr.Ident):
        yield node.name
    for child in node.children:
        yield from names(child)


def only_resources(task, memo={}):
    """Inputs of a task that nothing but its memory, disk and so on depends on."""
    if id(task) in memo:
        return memo[id(task)]
    decls = {d.name: d for d in [*(task.inputs or []), *task.postinputs]}
    command = "".join(str(p) for p in task.command.parts)
    special = ("docker", "container", "gpu", "fpga", "accelerator", "nvidia")
    resources, data = set(), set()
    for key, expr in task.runtime.items():
        (data if any(w in key.lower() for w in special) else resources).update(names(expr))
    for node in [*task.outputs, *(p for p in task.command.parts if not isinstance(p, str))]:
        data.update(names(node))

    def close(found):
        todo = list(found)
        while todo:
            d = decls.get(todo.pop())
            for n in set(names(d)) - found if d else ():
                found.add(n)
                todo.append(n)
        return found

    visible = "task.cpu" in command or "nproc" in command or "cpu_count" in command
    result = set() if visible else (close(resources) - close(data)) & decls.keys()
    memo[id(task)] = result
    return result


def forward(workflow):
    """Final outputs reached from each task, by pushing a mark from each call.

    Marks are sets of task identities, carried through one evaluation of the
    whole workflow, so every task is answered at once."""

    def run(wf, given):
        values = {}

        def read(expr):
            marks = set()
            # miniwdl writes `call.output` as one dotted name
            for n in names(expr):
                marks |= values.get(n, set())
            return marks

        def walk(items, gate):
            for n in items or []:
                if isinstance(n, WDL.Tree.Decl):
                    own = read(n.expr) if n.expr else set()
                    # passed values and defaults both count, as in waddle
                    values[n.name] = own | gate | given.get(n.name, set())
                elif isinstance(n, WDL.Tree.Conditional):
                    walk(n.body, gate | read(n.expr))
                elif isinstance(n, WDL.Tree.Scatter):
                    marks = read(n.expr) | gate
                    values[n.variable] = marks
                    walk(n.body, marks)
                elif isinstance(n, WDL.Tree.Call):
                    args = {k: read(e) | gate for k, e in n.inputs.items()}
                    if isinstance(n.callee, WDL.Tree.Task):
                        skip = only_resources(n.callee)
                        marks = {(str(n.callee.pos.abspath), n.callee.name)} | gate
                        for k, m in args.items():
                            if k not in skip:
                                marks |= m
                        out = {o.name: marks for o in n.callee.outputs}
                    else:
                        inner = run(n.callee, args)
                        out = {k: m | gate for k, m in inner.items()}
                    for k, m in out.items():
                        values[f"{n.name}.{k}"] = m

        # statements can come in any order: repeat until nothing changes
        while True:
            before = dict(values)
            walk(wf.inputs, set())
            walk(wf.body, set())
            if values == before:
                break
        return {o.name: read(o.expr) for o in wf.outputs or []}

    return run(workflow, {})


def ask(*args):
    return json.loads(subprocess.run(
        [waddle, "-C", root, *args, "--json"], stdout=subprocess.PIPE, check=True
    ).stdout)


called = {c["to"] for c in graph["calls"]}
entries = [f["workflow"] for f in graph["dataFlow"] if f["workflow"] not in called]
tasks = [d for d in graph["definitions"] if d["kind"] == "task"]
expected = {}  # task id -> {(workflow id, output)}
feeding = {}  # (workflow id, output) -> task ids
for entry in entries:
    file, _, name = entry.split("::")
    for output, marks in forward(WDL.load(str(root / file)).workflow).items():
        ids = {f"{pathlib.Path(p).resolve().relative_to(root)}::task::{t}" for p, t in marks}
        feeding[entry, output] = ids
        for task in ids:
            expected.setdefault(task, set()).add((entry, output))

pairs = wrong = 0
for t in tasks:
    found = {
        (e["workflow"], o)
        for e in ask("impact", f"{t['file']}:{t['name']}")["entryPoints"]
        for o in e["affectedOutputs"]
    }
    want = expected.get(t["id"], set())
    pairs += len(found | want)
    for x in sorted(found ^ want):
        wrong += 1
        print(f"impact {t['id']}: {x} only in {'waddle' if x in found else 'miniwdl'}")
print(f"impact: {pairs} task-to-output links, {wrong} differ")

links = missed = 0
for (entry, output), want in feeding.items():
    file, _, name = entry.split("::")
    [answer] = ask("why", f"{file}:{name}.{output}")["outputs"]
    found = {s["runs"] for s in answer["steps"]}
    links += len(found | want)
    for x in sorted(found ^ want):
        missed += 1
        print(f"why {entry}.{output}: {x} only in {'waddle' if x in found else 'miniwdl'}")
print(f"why: {links} output-to-task links, {missed} differ")
sys.exit(bad + wrong + missed > 0)
