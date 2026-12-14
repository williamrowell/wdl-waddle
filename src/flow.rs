//! Which steps and outputs a change can reach.
//!
//! A workflow is evaluated with "might differ" in place of values. A changed
//! task makes its outputs differ wherever it is called; a step given a
//! differing input has differing outputs. Sub-workflows are evaluated per
//! call, with just the inputs that differ there, so a change does not leak
//! from one call of a shared workflow into another.

use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

use crate::model::{Kind, NodeKind, Ref};
use crate::repo::{DefId, Repo};

/// Which outputs of a step may differ.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Taint {
    #[default]
    None,
    Some(BTreeSet<String>),
    All,
}

impl Taint {
    fn hits(&self, member: Option<&str>) -> bool {
        match self {
            Taint::None => false,
            Taint::All => true,
            Taint::Some(names) => member.is_none_or(|m| names.contains(m)),
        }
    }

    fn add(&mut self, other: &Taint) {
        match (&mut *self, other) {
            (_, Taint::None) | (Taint::All, _) => {}
            (Taint::Some(a), Taint::Some(b)) => a.extend(b.iter().cloned()),
            (_, b) => *self = b.clone(),
        }
    }
}

/// What changed.
#[derive(Clone, Debug, Default)]
pub struct Seeds {
    /// Tasks and workflows whose outputs may differ for the same inputs.
    pub defs: HashMap<DefId, Taint>,
    /// Edited statements inside workflows.
    pub nodes: HashMap<DefId, HashMap<usize, Edit>>,
}

/// What was edited in a workflow statement.
#[derive(Clone, Debug)]
pub enum Edit {
    Whole,
    /// Only these arguments of a call.
    Args(BTreeSet<String>),
}

/// The effect of a change on one run of a workflow.
#[derive(Debug, Default)]
pub struct Flow {
    pub steps: Vec<Step>,
    pub outputs: Vec<String>,
}

/// A step the change reaches.
#[derive(Debug)]
pub struct Step {
    /// Index into the workflow's nodes.
    pub node: usize,
    /// It runs a definition that changed.
    pub changed: bool,
    /// The call statement itself was edited.
    pub edited: bool,
    /// Its inputs that may differ when it runs, other than those that only
    /// set resources.
    pub inputs: Vec<String>,
    /// An `if` or `scatter` around it depends on something that may differ.
    pub gated: bool,
    /// For a sub-workflow: what happens inside.
    pub inner: Option<Rc<Flow>>,
}

pub struct Tracer<'a> {
    repo: &'a Repo,
    seeds: &'a Seeds,
    memo: HashMap<(DefId, BTreeSet<String>), Rc<Flow>>,
    running: Vec<DefId>,
}

impl<'a> Tracer<'a> {
    pub fn new(repo: &'a Repo, seeds: &'a Seeds) -> Self {
        Tracer {
            repo,
            seeds,
            memo: HashMap::new(),
            running: Vec::new(),
        }
    }

    /// Evaluate `workflow` when `inputs` may differ.
    pub fn run(&mut self, workflow: DefId, inputs: BTreeSet<String>) -> Rc<Flow> {
        let key = (workflow, inputs);
        if let Some(flow) = self.memo.get(&key) {
            return flow.clone();
        }
        if self.running.contains(&workflow) {
            return Rc::default(); // recursion, which WDL does not allow
        }
        self.running.push(workflow);
        let flow = Rc::new(self.evaluate(workflow, &key.1));
        self.running.pop();
        self.memo.insert(key, flow.clone());
        flow
    }

    fn evaluate(&mut self, workflow: DefId, inputs: &BTreeSet<String>) -> Flow {
        let repo = self.repo;
        let nodes = &repo.defs[workflow].nodes;
        let edited = self.seeds.nodes.get(&workflow);
        let edit = |i: usize| edited.and_then(|e| e.get(&i));
        let mut taints = vec![Taint::None; nodes.len()];
        let mut steps: Vec<Option<Step>> = nodes.iter().map(|_| None).collect();
        // WDL statements can come in any order, so repeat until stable
        loop {
            let before = taints.clone();
            for (i, node) in nodes.iter().enumerate() {
                let hit = |refs: &[Ref]| {
                    refs.iter()
                        .any(|r| taints[r.node].hits(r.member.as_deref()))
                };
                let gated = hit(&node.control);
                let taint = match &node.kind {
                    NodeKind::Step { args, .. } => {
                        let mut inputs: BTreeSet<String> = args
                            .iter()
                            .filter(|a| hit(&a.refs))
                            .map(|a| a.name.clone())
                            .collect();
                        match edit(i) {
                            Some(Edit::Whole) => inputs.extend(args.iter().map(|a| a.name.clone())),
                            Some(Edit::Args(names)) => inputs.extend(names.iter().cloned()),
                            None => {}
                        }
                        if let Some(c) = repo.callee(workflow, i) {
                            inputs.retain(|name| !repo.only_resources(c, name));
                        }
                        let (step, taint) = self.step(workflow, i, inputs, edit(i), gated);
                        steps[i] = step;
                        taint
                    }
                    kind => {
                        let given = matches!(kind, NodeKind::Input) && inputs.contains(&node.name);
                        if given || edit(i).is_some() || gated || hit(&node.refs) {
                            Taint::All
                        } else {
                            Taint::None
                        }
                    }
                };
                taints[i].add(&taint);
            }
            if taints == before {
                break;
            }
        }
        Flow {
            steps: steps.into_iter().flatten().collect(),
            outputs: nodes
                .iter()
                .zip(&taints)
                .filter(|(n, t)| matches!(n.kind, NodeKind::Output) && **t != Taint::None)
                .map(|(n, _)| n.name.clone())
                .collect(),
        }
    }

    fn step(
        &mut self,
        workflow: DefId,
        node: usize,
        inputs: BTreeSet<String>,
        edit: Option<&Edit>,
        gated: bool,
    ) -> (Option<Step>, Taint) {
        // an argument that only sets resources does not count as an edit
        let edited = match edit {
            Some(Edit::Whole) => true,
            Some(Edit::Args(names)) => names.iter().any(|n| inputs.contains(n)),
            None => false,
        };
        let callee = self.repo.callee(workflow, node);
        let mut taint = Taint::None;
        let seeded = callee.and_then(|c| self.seeds.defs.get(&c));
        if let Some(seed) = seeded {
            taint.add(seed);
        }
        if gated || matches!(edit, Some(Edit::Whole)) {
            taint = Taint::All;
        }
        let mut inner = None;
        match callee {
            Some(c) if self.repo.defs[c].kind == Kind::Workflow => {
                let mut given = inputs.clone();
                if gated
                    && let NodeKind::Step { args, .. } = &self.repo.defs[workflow].nodes[node].kind
                {
                    given.extend(args.iter().map(|a| a.name.clone()));
                }
                let flow = self.run(c, given);
                if !flow.outputs.is_empty() {
                    taint.add(&Taint::Some(flow.outputs.iter().cloned().collect()));
                }
                if !flow.steps.is_empty() || !flow.outputs.is_empty() {
                    inner = Some(flow);
                }
            }
            // a task's outputs can depend on any of its inputs
            _ if !inputs.is_empty() => taint = Taint::All,
            _ => {}
        }
        let reached = seeded.is_some() || edited || gated || !inputs.is_empty() || inner.is_some();
        let step = reached.then(|| Step {
            node,
            changed: seeded.is_some(),
            edited,
            inputs: inputs.into_iter().collect(),
            gated,
            inner,
        });
        (step, taint)
    }
}
