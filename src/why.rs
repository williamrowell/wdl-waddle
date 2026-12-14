//! What an output depends on: the question [`crate::flow`] answers, asked
//! backwards.
//!
//! Every call under the workflow is laid out as its own copy, so a shared
//! sub-workflow keeps its callers apart, and the values are joined into one
//! graph to walk from the output.

use std::collections::{BTreeSet, HashMap, VecDeque};

use crate::model::{Kind, NodeKind, Ref};
use crate::repo::{DefId, Repo};

/// One value or step in the laid-out workflow.
#[derive(Debug)]
pub struct Point {
    /// Names of the calls it is in, outermost first; a step ends with its own.
    pub path: Vec<String>,
    /// What each call in `path` runs, where that is in the repo.
    pub runs: Vec<Option<DefId>>,
    pub what: What,
    /// Its place among the statements, and those of the calls around it.
    order: Vec<usize>,
    pub line: usize,
    /// What it is computed from, and how.
    from: Vec<(usize, Via)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum What {
    /// A task, or a call to something outside the repo.
    Step,
    /// An input of the outermost workflow; index into its nodes.
    Input(usize),
    Value,
}

/// How one point reaches the next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Via {
    /// Through this input of a step.
    Input(String),
    /// Through an `if` or `scatter` around it.
    Control,
    Value,
}

pub struct Layout<'a> {
    repo: &'a Repo,
    workflow: DefId,
    pub points: Vec<Point>,
    outputs: HashMap<String, usize>,
}

/// The calls around a workflow being laid out; see [`Point`].
#[derive(Clone, Default)]
struct Place {
    path: Vec<String>,
    runs: Vec<Option<DefId>>,
    order: Vec<usize>,
}

/// The points that stand for a workflow's nodes: for a sub-workflow call, one
/// for each output.
enum At {
    Point(usize),
    Outputs(HashMap<String, usize>),
}

impl<'a> Layout<'a> {
    pub fn new(repo: &'a Repo, workflow: DefId) -> Self {
        let mut layout = Layout {
            repo,
            workflow,
            points: Vec::new(),
            outputs: HashMap::new(),
        };
        layout.outputs = layout.add(workflow, &Place::default(), &HashMap::new());
        layout
    }

    /// Lay out one run of `workflow`, given what each input passed to it is
    /// computed from. Returns its outputs.
    fn add(
        &mut self,
        workflow: DefId,
        place: &Place,
        given: &HashMap<String, Vec<(usize, Via)>>,
    ) -> HashMap<String, usize> {
        let repo = self.repo;
        let nodes = &repo.defs[workflow].nodes;
        // a point for every node first, as statements can come in any order
        let mut at: Vec<At> = Vec::new();
        for (i, node) in nodes.iter().enumerate() {
            let mut point = Point {
                path: place.path.clone(),
                runs: place.runs.clone(),
                order: place.order.iter().copied().chain([i]).collect(),
                what: What::Value,
                line: node.line,
                from: Vec::new(),
            };
            match node.kind {
                NodeKind::Input if place.path.is_empty() => point.what = What::Input(i),
                NodeKind::Step { .. } => {
                    let callee = repo.callee(workflow, i);
                    if let Some(c) = callee.filter(|c| repo.defs[*c].kind == Kind::Workflow) {
                        let mut outputs = HashMap::new();
                        for p in &repo.defs[c].outputs {
                            outputs.insert(p.name.clone(), self.points.len());
                            self.points.push(Point {
                                from: Vec::new(),
                                path: place.path.clone(),
                                runs: place.runs.clone(),
                                order: point.order.clone(),
                                ..point
                            });
                        }
                        at.push(At::Outputs(outputs));
                        continue;
                    }
                    point.what = What::Step;
                    point.path.push(node.name.clone());
                    point.runs.push(callee);
                }
                _ => {}
            }
            at.push(At::Point(self.points.len()));
            self.points.push(point);
        }
        let points = |refs: &[Ref]| -> Vec<usize> {
            refs.iter()
                .flat_map(|r| match (&at[r.node], &r.member) {
                    (At::Point(p), _) => vec![*p],
                    (At::Outputs(all), Some(m)) => all.get(m).copied().into_iter().collect(),
                    (At::Outputs(all), None) => all.values().copied().collect(),
                })
                .collect()
        };
        let mut outputs = HashMap::new();
        for (i, node) in nodes.iter().enumerate() {
            let control: Vec<(usize, Via)> = points(&node.control)
                .into_iter()
                .map(|p| (p, Via::Control))
                .collect();
            let callee = repo.callee(workflow, i);
            let args = |name_point: &dyn Fn(&str) -> Via| -> Vec<(String, Vec<(usize, Via)>)> {
                let NodeKind::Step { args, .. } = &node.kind else {
                    return Vec::new();
                };
                args.iter()
                    .filter(|a| callee.is_none_or(|c| !repo.only_resources(c, &a.name)))
                    .map(|a| {
                        let from = points(&a.refs).into_iter();
                        (
                            a.name.clone(),
                            from.map(|p| (p, name_point(&a.name))).collect(),
                        )
                    })
                    .collect()
            };
            match &at[i] {
                At::Point(p) => {
                    let from = &mut self.points[*p].from;
                    from.extend(points(&node.refs).into_iter().map(|p| (p, Via::Value)));
                    for (_, refs) in args(&|name| Via::Input(name.to_string())) {
                        from.extend(refs);
                    }
                    if matches!(node.kind, NodeKind::Input) {
                        from.extend(given.get(&node.name).cloned().unwrap_or_default());
                    }
                    from.extend(control);
                    if matches!(node.kind, NodeKind::Output) {
                        outputs.insert(node.name.clone(), *p);
                    }
                }
                At::Outputs(all) => {
                    let c = callee.expect("only resolved calls have outputs");
                    for p in all.values() {
                        self.points[*p].from.extend(control.iter().cloned());
                    }
                    if c == workflow || place.runs.contains(&Some(c)) {
                        continue; // recursion, which WDL does not allow
                    }
                    let mut inputs: HashMap<String, Vec<(usize, Via)>> =
                        args(&|_| Via::Value).into_iter().collect();
                    for from in inputs.values_mut() {
                        from.extend(control.iter().cloned());
                    }
                    let mut inside = place.clone();
                    inside.path.push(node.name.clone());
                    inside.runs.push(callee);
                    inside.order.push(i);
                    let inner = self.add(c, &inside, &inputs);
                    for (name, p) in all {
                        if let Some(q) = inner.get(name) {
                            self.points[*p].from.push((*q, Via::Value));
                        }
                    }
                }
            }
        }
        outputs
    }

    /// Everything `output` depends on, in the order it is written.
    pub fn feeding(&self, output: &str) -> Vec<usize> {
        let mut found = self.search(output, |_| false).0;
        found.sort_by_key(|p| &self.points[*p].order);
        found
    }

    /// The shortest way from something that runs `source` to `output`: the
    /// points on it in order, each with how the one before reaches it.
    pub fn path(&self, source: DefId, output: &str) -> Option<Vec<(usize, Via)>> {
        self.path_from(output, |p| {
            p.what == What::Step && p.runs.contains(&Some(source))
        })
    }

    /// The shortest way to `output` from any of some statements of a workflow.
    pub fn path_from_nodes(
        &self,
        workflow: DefId,
        nodes: &BTreeSet<usize>,
        output: &str,
    ) -> Option<Vec<(usize, Via)>> {
        self.path_from(output, |p| {
            let (node, calls) = p.order.split_last().expect("every point has a place");
            let inside = match calls.len() {
                0 => Some(self.workflow),
                depth => p.runs[depth - 1],
            };
            inside == Some(workflow) && nodes.contains(node)
        })
    }

    fn path_from(&self, output: &str, start: impl Fn(&Point) -> bool) -> Option<Vec<(usize, Via)>> {
        let (seen, next) = self.search(output, &start);
        let mut at = *seen.last()?;
        if !start(&self.points[at]) {
            return None;
        }
        let mut out = vec![(at, Via::Value)];
        while let Some((to, via)) = next.get(&at) {
            out.push((*to, via.clone()));
            at = *to;
        }
        Some(out)
    }

    /// Walk back from `output` until `stop`; also says, for each point found,
    /// which one it leads to.
    fn search(
        &self,
        output: &str,
        stop: impl Fn(&Point) -> bool,
    ) -> (Vec<usize>, HashMap<usize, (usize, Via)>) {
        let Some(start) = self.outputs.get(output) else {
            return Default::default();
        };
        let mut seen = vec![false; self.points.len()];
        seen[*start] = true;
        let mut next = HashMap::new();
        let mut order = Vec::new();
        let mut todo = VecDeque::from([*start]);
        while let Some(p) = todo.pop_front() {
            order.push(p);
            if stop(&self.points[p]) {
                break;
            }
            for (from, via) in &self.points[p].from {
                if !seen[*from] {
                    seen[*from] = true;
                    next.insert(*from, (p, via.clone()));
                    todo.push_back(*from);
                }
            }
        }
        (order, next)
    }
}

/// Workflow outputs called `selector`: `output`, `workflow.output` or
/// `file.wdl:workflow.output`. A bare name means the outputs of workflows
/// that nothing calls, if any has it.
pub fn outputs(repo: &Repo, selector: &str) -> Vec<(DefId, String)> {
    let (workflow, name) = match selector.rsplit_once('.') {
        Some((workflow, name)) => (Some(workflow), name),
        None => (None, selector),
    };
    let has = |id: &DefId| {
        let d = &repo.defs[*id];
        d.kind == Kind::Workflow && d.outputs.iter().any(|p| p.name == name)
    };
    let mut found: Vec<DefId> = match workflow {
        Some(w) => repo.named(w).into_iter().filter(has).collect(),
        None => repo.entry_points().into_iter().filter(has).collect(),
    };
    if found.is_empty() && workflow.is_none() {
        found = (0..repo.defs.len()).filter(has).collect();
    }
    found.into_iter().map(|w| (w, name.to_string())).collect()
}
