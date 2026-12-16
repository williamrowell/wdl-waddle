//! What the tests of a repo exercise: the branches they take, the outputs
//! they check, and the inputs they set.
//!
//! The tests are not run. Their inputs are followed as in [`crate::reach`],
//! and what can't be told without running them is kept apart.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

use crate::coverage::Test;
use crate::model::{Guard, Kind, NodeKind, Test as Condition};
use crate::reach::{Frame, Reach, Value, combinations, plain};
use crate::repo::{DefId, Repo};

/// What tests exercise of a task or workflow.
#[derive(Debug)]
pub struct Exercise {
    /// Whether a test runs it, by itself or through a workflow.
    pub runs: Reach,
    pub branches: Vec<Branch>,
    /// Outputs that its own tests have assertions about.
    pub checked: BTreeSet<String>,
    /// How many of its own tests have assertions that are programs, which may
    /// look at any output.
    pub custom: usize,
    /// Inputs it can do without that no test sets, other than those that only
    /// set resources.
    pub never_set: Vec<String>,
    /// Boolean inputs that have the same value in every test.
    pub one_value: BTreeMap<String, bool>,
}

/// An `if` or `scatter`, unless it goes the same way whatever the inputs are.
#[derive(Debug)]
pub struct Branch {
    pub line: usize,
    /// `if` or `scatter`
    pub kind: &'static str,
    pub expression: String,
    /// The ways it can go, and whether a test takes each one.
    pub outcomes: Vec<(&'static str, Reach)>,
    guard: Guard,
    around: Vec<Guard>,
}

impl Branch {
    fn add(&mut self, outcome: Option<&str>, sure: Reach) {
        for (name, reach) in &mut self.outcomes {
            let sure = match outcome {
                Some(o) if o == *name => sure,
                Some(_) => continue,
                None => Reach::Maybe,
            };
            *reach = sure.max(*reach);
        }
    }
}

/// What was seen of an input.
struct Input {
    set: Reach,
    /// Whether it can have been `false` and `true`.
    values: [bool; 2],
}

struct Collector<'a> {
    repo: &'a Repo,
    found: Vec<Exercise>,
    inputs: Vec<HashMap<&'a str, Input>>,
}

/// For every definition, what `tests` exercise of it.
pub fn all(repo: &Repo, tests: &[Test]) -> Vec<Exercise> {
    let ids = 0..repo.defs.len();
    let mut all = Collector {
        repo,
        found: ids.clone().map(|id| empty(repo, id)).collect(),
        inputs: ids.map(|_| HashMap::new()).collect(),
    };
    for test in tests {
        let sure = if test.fails && repo.defs[test.target].kind == Kind::Workflow {
            Reach::Maybe
        } else {
            Reach::Yes
        };
        match combinations(&test.inputs) {
            Some(runs) => {
                for inputs in runs {
                    all.run(&Frame::of_test(repo, test.target, &inputs), sure);
                }
            }
            None => all.run(&Frame::blank(repo, test.target), Reach::Maybe),
        }
        // the target itself runs, whatever its inputs are
        let target = &mut all.found[test.target];
        target.runs = Reach::Yes;
        let outputs = &repo.defs[test.target].outputs;
        let real = |name: &&String| outputs.iter().any(|o| o.name == **name);
        target
            .checked
            .extend(test.checks.iter().filter(real).cloned());
        target.custom += usize::from(test.custom);
    }
    all.finish()
}

fn empty(repo: &Repo, id: DefId) -> Exercise {
    let mut branches: Vec<Branch> = Vec::new();
    let blank = Frame::blank(repo, id);
    for node in &repo.defs[id].nodes {
        for (i, guard) in node.guards.iter().enumerate() {
            let around = &node.guards[..i];
            // the same condition in the same place always goes the same way,
            // so one that is repeated counts once
            let repeated = branches.iter().any(|b| {
                let pairs = b.around.iter().zip(around);
                b.expression == guard.text()
                    && b.around.len() == around.len()
                    && pairs.into_iter().all(|(a, b)| a.same(b))
            });
            if repeated {
                continue;
            }
            if let Value::Bool(_) | Value::Array(_) = blank.eval(&guard.expr, around) {
                continue;
            }
            let (kind, outcomes) = match guard.test {
                Condition::If(_) => ("if", &["true", "false"][..]),
                Condition::Scatter(_) => ("scatter", &["empty", "one item", "several items"][..]),
            };
            branches.push(Branch {
                line: guard.line,
                kind,
                expression: guard.text(),
                outcomes: outcomes.iter().map(|o| (*o, Reach::No)).collect(),
                guard: guard.clone(),
                around: around.to_vec(),
            });
        }
    }
    branches.sort_by_key(|b| b.line);
    Exercise {
        runs: Reach::No,
        branches,
        checked: BTreeSet::new(),
        custom: 0,
        never_set: Vec::new(),
        one_value: BTreeMap::new(),
    }
}

impl<'a> Collector<'a> {
    fn run(&mut self, frame: &Rc<Frame<'a>>, sure: Reach) {
        self.note_inputs(frame, sure);
        let found = &mut self.found[frame.def];
        found.runs = found.runs.max(sure);
        // what is in the way shows in the conditions themselves
        let ways = |guards: &[Guard]| {
            let ways = frame.ways(guards, &mut BTreeSet::new()).into_iter();
            ways.map(|(f, s)| (f, s.min(sure)))
        };
        for branch in &mut found.branches {
            for (frame, sure) in ways(&branch.around) {
                let outcome = match frame.eval(&branch.guard.expr, &branch.around) {
                    Value::Bool(true) => Some("true"),
                    Value::Bool(false) => Some("false"),
                    Value::Array(items) => Some(match items.len() {
                        0 => "empty",
                        1 => "one item",
                        _ => "several items",
                    }),
                    _ => None,
                };
                branch.add(outcome, sure);
            }
        }
        for (i, node) in self.repo.defs[frame.def].nodes.iter().enumerate() {
            if self.repo.callee(frame.def, i).is_none() {
                continue;
            }
            for (frame, sure) in ways(&node.guards) {
                if let Some(inner) = frame.inside(i) {
                    self.run(&inner, sure);
                }
            }
        }
    }

    fn note_inputs(&mut self, frame: &Frame, sure: Reach) {
        let def = &self.repo.defs[frame.def];
        for port in &def.inputs {
            let given = frame.given.get(&port.name);
            let set = match given {
                None | Some(Value::None) => Reach::No,
                Some(Value::Unknown) => Reach::Maybe,
                Some(_) => sure,
            };
            let input =
                |n: &crate::model::Node| n.name == port.name && matches!(n.kind, NodeKind::Input);
            let value = match (def.nodes.iter().position(input), def.values.get(&port.name)) {
                (Some(i), _) => frame.value(i),
                // a task's input at its default
                (None, Some(default)) if set == Reach::No => frame.eval(default, &[]),
                (None, _) => given.cloned().unwrap_or(Value::None),
            };
            let values = match value {
                Value::Bool(b) => [!b, b],
                Value::None => [false, false],
                _ => [true, true],
            };
            let seen = self.inputs[frame.def].entry(&port.name).or_insert(Input {
                set: Reach::No,
                values: [false, false],
            });
            seen.set = seen.set.max(set);
            seen.values[0] |= values[0];
            seen.values[1] |= values[1];
        }
    }

    fn finish(mut self) -> Vec<Exercise> {
        for (id, seen) in self.inputs.iter().enumerate() {
            let found = &mut self.found[id];
            for port in &self.repo.defs[id].inputs {
                let Some(input) = seen.get(port.name.as_str()) else {
                    continue;
                };
                if self.repo.only_resources(id, &port.name) {
                    continue;
                }
                if input.set == Reach::No && !port.required {
                    found.never_set.push(port.name.clone());
                } else if plain(&port.ty) == "Boolean" && input.values[0] != input.values[1] {
                    found.one_value.insert(port.name.clone(), input.values[1]);
                }
            }
        }
        self.found
    }
}
