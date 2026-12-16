//! Whether a test runs the code that changed.
//!
//! The test's inputs are followed through the conditions and scatters of the
//! workflow it runs. What a task computes is not known, so neither is a
//! condition that depends on it: the answer is then "maybe", never "no".

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use serde::Serialize;
use serde_json::Value as Json;
use wdl_ast::v1::{Expr, LiteralExpr, StringPart};
use wdl_ast::{AstNode, AstToken};

use crate::coverage::Test;
use crate::diff::Touched;
use crate::model::{Guard, Kind, Node, NodeKind, Test as Condition};
use crate::repo::{DefId, Repo};

/// Arrays longer than this are not followed.
const LONGEST: usize = 256;
/// Loops are followed item by item up to this many ways through them, and
/// otherwise once, with what the items have in common.
const WAYS: usize = 64;
/// A test with more combinations of inputs than this is not followed.
const MOST: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Reach {
    No,
    Maybe,
    Yes,
}

/// A condition that keeps a test from the change, or may do.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Reason {
    pub file: String,
    pub line: usize,
    /// The condition, or what the `scatter` goes through.
    pub expression: String,
    /// `true`, `false`, `empty`, or `unknown` before the test runs.
    pub is: &'static str,
}

#[derive(Clone, Debug)]
pub struct Verdict {
    pub reach: Reach,
    /// What settles a [`Reach::No`], or leaves a [`Reach::Maybe`] open.
    pub reasons: Vec<Reason>,
}

/// One version of the repo and what changed in it.
pub struct Side<'a> {
    repo: &'a Repo,
    touched: &'a Touched,
    /// Definitions that changed or that can call one.
    on_the_way: HashSet<DefId>,
}

impl<'a> Side<'a> {
    pub fn new(repo: &'a Repo, touched: &'a Touched) -> Self {
        let changed = touched.defs.iter().chain(touched.nodes.keys()).copied();
        Side {
            repo,
            touched,
            on_the_way: repo.with_callers(changed),
        }
    }

    /// Whether `test`, run on `target`, gets to something that changed.
    pub fn verdict(&self, target: DefId, test: &Test) -> Verdict {
        let mut reasons = BTreeSet::new();
        let reach = if self.touched.defs.contains(&target) {
            Reach::Yes
        } else if !self.on_the_way.contains(&target) {
            Reach::No
        } else if let Some(runs) = combinations(&test.inputs) {
            let mut reached = runs.into_iter().map(|inputs| {
                self.follow(&Frame::of_test(self.repo, target, &inputs), &mut reasons)
            });
            let first = reached.next().unwrap_or(Reach::Maybe);
            reached.fold(first, |a, b| match (a, b) {
                (Reach::Yes, _) | (_, Reach::Yes) => Reach::Yes,
                (Reach::No, Reach::No) => Reach::No,
                _ => Reach::Maybe,
            })
        } else {
            Reach::Maybe
        };
        reasons.retain(|r| match reach {
            Reach::Yes => false,
            Reach::Maybe => r.is == "unknown",
            Reach::No => r.is != "unknown",
        });
        Verdict {
            reach,
            reasons: reasons.into_iter().collect(),
        }
    }

    fn follow(&self, frame: &Rc<Frame>, reasons: &mut BTreeSet<Reason>) -> Reach {
        if self.touched.defs.contains(&frame.def) {
            return Reach::Yes;
        }
        let edited = self.touched.nodes.get(&frame.def);
        let mut best = Reach::No;
        for (i, node) in frame.nodes().iter().enumerate() {
            let edited = edited.is_some_and(|e| e.contains(&i));
            let callee = self.repo.callee(frame.def, i);
            let callee = callee.filter(|c| self.on_the_way.contains(c));
            if !edited && callee.is_none() {
                continue;
            }
            for (frame, runs) in frame.ways(&node.guards, reasons) {
                let inner = if edited {
                    Reach::Yes
                } else {
                    match frame.inside(i) {
                        Some(inner) => self.follow(&inner, reasons),
                        None => Reach::Maybe,
                    }
                };
                best = best.max(runs.min(inner));
                if best == Reach::Yes {
                    return best;
                }
            }
        }
        best
    }
}

/// Every set of inputs a test runs with: one value from each list, where
/// lists in a `$group` go together. `None` if they can't be worked out.
pub(crate) fn combinations(inputs: &Json) -> Option<Vec<HashMap<&str, &Json>>> {
    let mut all = vec![HashMap::new()];
    if inputs.is_null() {
        return Some(all);
    }
    for (name, values) in inputs.as_object()? {
        let lists: Vec<(&str, &Vec<Json>)> = if name.starts_with('$') {
            let group = values.as_object()?.iter();
            group
                .map(|(n, v)| Some((n.as_str(), v.as_array()?)))
                .collect::<Option<_>>()?
        } else {
            vec![(name.as_str(), values.as_array()?)]
        };
        let Some(count) = lists.first().map(|(_, l)| l.len()) else {
            continue;
        };
        // `call.input` sets an input further in, which is not followed
        let odd = |(n, l): &(&str, &Vec<Json>)| n.contains('.') || l.len() != count;
        if count == 0 || all.len() * count > MOST || lists.iter().any(odd) {
            return None;
        }
        all = all
            .iter()
            .flat_map(|run| {
                let lists = &lists;
                (0..count).map(move |i| {
                    let mut run = run.clone();
                    run.extend(lists.iter().map(|(n, l)| (*n, &l[i])));
                    run
                })
            })
            .collect();
    }
    Some(all)
}

/// What is known of a value.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Value {
    /// Nothing, not even that there is one.
    Unknown,
    /// There is a value.
    Some,
    None,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    Array(Vec<Value>),
    /// A struct, object, map with text keys, or pair.
    Fields(Vec<(String, Value)>),
}

impl Value {
    fn or(self, other: Value) -> Value {
        match (self, other) {
            (a, b) if a == b => a,
            (Value::Unknown | Value::None, _) | (_, Value::Unknown | Value::None) => Value::Unknown,
            (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
                Value::Array(a.into_iter().zip(b).map(|(a, b)| a.or(b)).collect())
            }
            (Value::Fields(a), Value::Fields(b))
                if a.iter().map(|(n, _)| n).eq(b.iter().map(|(n, _)| n)) =>
            {
                let pairs = a.into_iter().zip(b);
                Value::Fields(pairs.map(|((n, a), (_, b))| (n, a.or(b))).collect())
            }
            _ => Value::Some,
        }
    }

    fn field(&self, name: &str) -> Value {
        let Value::Fields(fields) = self else {
            return Value::Unknown;
        };
        let found = fields.iter().find(|(n, _)| n == name);
        found.map_or(Value::Unknown, |(_, v)| v.clone())
    }

    /// As declared with type `ty`.
    pub fn declared(self, ty: &str) -> Value {
        match self {
            Value::Unknown | Value::None if !ty.ends_with('?') => Value::Some,
            Value::Int(i) if plain(ty) == "Float" => Value::Float(i as f64),
            Value::Text(_) if is_path(ty) => Value::Some,
            v => v,
        }
    }

    /// Its text inside a string.
    fn text(&self) -> Option<String> {
        match self {
            Value::None => Some(String::new()),
            Value::Bool(b) => Some(b.to_string()),
            Value::Int(i) => Some(i.to_string()),
            Value::Text(t) => Some(t.clone()),
            _ => None,
        }
    }
}

fn start(guard: &Guard) -> usize {
    guard.expr.inner().text_range().start().into()
}

/// Any one of several values.
fn any(values: impl IntoIterator<Item = Value>) -> Value {
    values
        .into_iter()
        .reduce(Value::or)
        .unwrap_or(Value::Unknown)
}

pub(crate) fn plain(ty: &str) -> &str {
    ty.trim_end_matches(['?', '+'])
}

/// Sprocket makes the paths in a test absolute, so their text isn't known.
fn is_path(ty: &str) -> bool {
    matches!(plain(ty), "File" | "Directory")
}

/// A value from a test file, for an input of type `ty` in `file`.
fn read(repo: &Repo, file: &str, json: &Json, ty: &str) -> Value {
    let ty = plain(ty);
    let of = |outer: &str| ty.strip_prefix(outer)?.strip_prefix('[')?.strip_suffix(']');
    match json {
        Json::Null => Value::None,
        Json::Bool(b) if ty == "Boolean" => Value::Bool(*b),
        Json::Number(n) => match (ty, n.as_i64(), n.as_f64()) {
            ("Int", Some(i), _) => Value::Int(i),
            ("Float", _, Some(f)) => Value::Float(f),
            _ => Value::Some,
        },
        Json::String(s) if ty == "String" => Value::Text(s.clone()),
        Json::Array(items) if items.len() <= LONGEST => match of("Array") {
            Some(item) => Value::Array(items.iter().map(|i| read(repo, file, i, item)).collect()),
            None => Value::Some,
        },
        Json::Object(fields) => {
            let value = of("Map").and_then(|m| m.strip_prefix("String,"));
            if let Some(value) = value {
                let read =
                    |(n, v): (&String, &Json)| (n.clone(), read(repo, file, v, value.trim()));
                return Value::Fields(fields.iter().map(read).collect());
            }
            let found = repo.type_named(file, ty).map(|id| &repo.defs[id]);
            let Some(def) = found.filter(|d| d.kind == Kind::Struct) else {
                return Value::Some;
            };
            let members = def.inputs.iter().map(|p| {
                let json = fields.get(&p.name).unwrap_or(&Json::Null);
                let value = read(repo, &def.file, json, &p.ty).declared(&p.ty);
                (p.name.clone(), value)
            });
            Value::Fields(members.collect())
        }
        _ => Value::Some,
    }
}

/// One run of a task or workflow.
pub(crate) struct Frame<'a> {
    repo: &'a Repo,
    pub def: DefId,
    /// What called it, to notice recursion.
    above: Vec<DefId>,
    pub given: HashMap<String, Value>,
    /// The item that a `scatter` is at, by where its expression starts. Used
    /// only for statements inside it.
    items: HashMap<usize, Value>,
    /// What each statement's value is where it stands.
    values: RefCell<HashMap<usize, Value>>,
    inside: RefCell<HashMap<usize, Rc<Frame<'a>>>>,
}

impl<'a> Frame<'a> {
    /// One run of a test.
    pub fn of_test(repo: &'a Repo, target: DefId, inputs: &HashMap<&str, &Json>) -> Rc<Self> {
        let def = &repo.defs[target];
        let given = def.inputs.iter().filter_map(|p| {
            let json = inputs.get(p.name.as_str())?;
            Some((p.name.clone(), read(repo, &def.file, json, &p.ty)))
        });
        Rc::new(Frame::new(repo, target, Vec::new(), given.collect()))
    }

    /// A run with inputs that nothing is known of.
    pub fn blank(repo: &'a Repo, def: DefId) -> Rc<Self> {
        let inputs = repo.defs[def].inputs.iter();
        let given = inputs.map(|p| (p.name.clone(), Value::Unknown)).collect();
        Rc::new(Frame::new(repo, def, Vec::new(), given))
    }

    fn new(
        repo: &'a Repo,
        def: DefId,
        above: Vec<DefId>,
        given: HashMap<String, Value>,
    ) -> Frame<'a> {
        Frame {
            repo,
            def,
            above,
            given,
            items: HashMap::new(),
            values: RefCell::default(),
            inside: RefCell::default(),
        }
    }

    /// The same run, at one item of a `scatter`.
    fn at(&self, scatter: &Guard, item: Value) -> Rc<Self> {
        let mut frame = Frame::new(self.repo, self.def, self.above.clone(), self.given.clone());
        frame.items.clone_from(&self.items);
        frame.items.insert(start(scatter), item);
        Rc::new(frame)
    }

    fn nodes(&self) -> &'a [Node] {
        &self.repo.defs[self.def].nodes
    }

    /// Each way to get to a place inside `guards`, and how sure it is: one for
    /// every different item of the `scatter`s. Adds what is in the way.
    pub fn ways(
        self: &Rc<Self>,
        guards: &[Guard],
        reasons: &mut BTreeSet<Reason>,
    ) -> Vec<(Rc<Self>, Reach)> {
        let mut ways = vec![(self.clone(), Reach::Yes)];
        for (i, guard) in guards.iter().enumerate() {
            let around = &guards[..i];
            let mut next = Vec::new();
            for (frame, sure) in ways {
                let passes = frame.passes(guard, around);
                if passes != Reach::Yes {
                    reasons.insert(frame.reason(guard, passes));
                }
                if passes == Reach::No {
                    continue;
                }
                let sure = sure.min(passes);
                let mut items: Vec<Value> = Vec::new();
                if let Condition::Scatter(_) = guard.test
                    && let Value::Array(all) = frame.eval(&guard.expr, around)
                {
                    for item in all {
                        if !items.contains(&item) {
                            items.push(item);
                        }
                    }
                }
                if items.len() < 2 || next.len() + items.len() > WAYS {
                    next.push((frame, sure));
                } else {
                    next.extend(items.into_iter().map(|v| (frame.at(guard, v), sure)));
                }
            }
            ways = next;
        }
        ways
    }

    fn passes(&self, guard: &Guard, around: &[Guard]) -> Reach {
        match &guard.test {
            Condition::If(wanted) => match self.eval(&guard.expr, around) {
                Value::Bool(b) if b == *wanted => Reach::Yes,
                Value::Bool(_) => Reach::No,
                _ => Reach::Maybe,
            },
            Condition::Scatter(_) => match self.eval(&guard.expr, around) {
                Value::Array(items) if items.is_empty() => Reach::No,
                Value::Array(_) => Reach::Yes,
                _ => Reach::Maybe,
            },
        }
    }

    fn reason(&self, guard: &Guard, passes: Reach) -> Reason {
        Reason {
            file: self.repo.defs[self.def].file.clone(),
            line: guard.line,
            expression: guard.text(),
            is: match guard.test {
                _ if passes == Reach::Maybe => "unknown",
                Condition::If(true) => "false",
                Condition::If(false) => "true",
                Condition::Scatter(_) => "empty",
            },
        }
    }

    /// The run of what a step calls. `None` outside the repo.
    pub fn inside(&self, step: usize) -> Option<Rc<Frame<'a>>> {
        if let Some(frame) = self.inside.borrow().get(&step) {
            return Some(frame.clone());
        }
        let callee = self.repo.callee(self.def, step)?;
        if callee == self.def || self.above.contains(&callee) {
            return None; // recursion, which WDL does not allow
        }
        let node = &self.nodes()[step];
        let NodeKind::Step { args, .. } = &node.kind else {
            return None;
        };
        let given = args.iter().map(|a| {
            let value = match &a.expr {
                Some(e) => self.eval(e, &node.guards),
                None => self.name(&a.name, &node.guards),
            };
            (a.name.clone(), value)
        });
        let given = given.collect();
        let above = [&self.above[..], &[self.def]].concat();
        let frame = Rc::new(Frame::new(self.repo, callee, above, given));
        self.inside.borrow_mut().insert(step, frame.clone());
        Some(frame)
    }

    /// The value of an input, variable or output where it is declared.
    pub fn value(&self, i: usize) -> Value {
        if let Some(v) = self.values.borrow().get(&i) {
            return v.clone();
        }
        // also ends a declaration that depends on itself
        self.values.borrow_mut().insert(i, Value::Unknown);
        let node = &self.nodes()[i];
        let default = || node.expr.as_ref().map(|e| self.eval(e, &node.guards));
        let optional = node.ty.ends_with('?');
        let value = match (&node.kind, self.given.get(&node.name)) {
            // absent for an input that can't be means its default
            (NodeKind::Input, Some(Value::None)) if !optional => default(),
            // and it may be absent
            (NodeKind::Input, Some(Value::Unknown)) if !optional && node.expr.is_some() => None,
            (NodeKind::Input, Some(v)) => Some(v.clone()),
            (NodeKind::Input, None) if optional => Some(default().unwrap_or(Value::None)),
            _ => default(),
        };
        let value = value.unwrap_or(Value::Unknown).declared(&node.ty);
        self.values.borrow_mut().insert(i, value.clone());
        value
    }

    /// How `value`, made by `node`, looks from a statement inside `around`:
    /// optional from outside an `if`, an array from outside a `scatter`.
    fn seen(&self, node: &Node, around: &[Guard], mut value: Value) -> Value {
        let pairs = node.guards.iter().zip(around);
        let shared = pairs.take_while(|(a, b)| a.same(b)).count();
        for i in (shared..node.guards.len()).rev() {
            let (guard, outer) = (&node.guards[i], &node.guards[..i]);
            value = match &guard.test {
                Condition::If(_) => match self.passes(guard, outer) {
                    Reach::Yes => value,
                    Reach::No => Value::None,
                    Reach::Maybe => value.or(Value::None),
                },
                Condition::Scatter(_) => match self.eval(&guard.expr, outer) {
                    Value::Array(items) => Value::Array(vec![value; items.len()]),
                    _ => Value::Some,
                },
            };
        }
        value
    }

    /// One value from several statements with the same name, as in the
    /// clauses of an `if`, of which only one runs.
    fn one_of(values: impl Iterator<Item = Value>) -> Option<Value> {
        values.reduce(|a, b| match (a, b) {
            (Value::None, v) | (v, Value::None) => v,
            (a, b) if a == b => a,
            _ => Value::Unknown,
        })
    }

    fn name(&self, name: &str, around: &[Guard]) -> Value {
        for (i, guard) in around.iter().enumerate().rev() {
            if let Condition::Scatter(variable) = &guard.test
                && variable == name
            {
                if let Some(item) = self.items.get(&start(guard)) {
                    return item.clone();
                }
                return match self.eval(&guard.expr, &around[..i]) {
                    Value::Array(items) => any(items),
                    _ => Value::Unknown,
                };
            }
        }
        let is_value = |n: &Node| {
            matches!(
                n.kind,
                NodeKind::Input | NodeKind::Variable | NodeKind::Output
            )
        };
        let nodes = self.nodes().iter().enumerate();
        let named = nodes.filter(|(_, n)| n.name == name && is_value(n));
        Self::one_of(named.map(|(i, n)| self.seen(n, around, self.value(i))))
            .unwrap_or(Value::Unknown)
    }

    /// `call.output`, if there is such a call.
    fn output(&self, step: &str, output: &str, around: &[Guard]) -> Option<Value> {
        let nodes = self.nodes().iter().enumerate();
        let steps =
            nodes.filter(|(_, n)| n.name == step && matches!(n.kind, NodeKind::Step { .. }));
        Self::one_of(steps.map(|(i, node)| {
            let value = match self.inside(i) {
                Some(inner) => inner.result(output),
                None => Value::Unknown,
            };
            self.seen(node, around, value)
        }))
    }

    /// The value of an output of this run.
    fn result(&self, name: &str) -> Value {
        let def = &self.repo.defs[self.def];
        let is_it = |n: &Node| n.name == name && matches!(n.kind, NodeKind::Output);
        if let Some(i) = def.nodes.iter().position(is_it) {
            return self.value(i);
        }
        // a task: only its type is known
        let port = def.outputs.iter().find(|p| p.name == name);
        port.map_or(Value::Unknown, |p| Value::Unknown.declared(&p.ty))
    }

    /// The value of `expr` in a statement inside `around`.
    pub fn eval(&self, expr: &Expr, around: &[Guard]) -> Value {
        let eval = |e: &Expr| self.eval(e, around);
        let both = |(a, b): (Expr, Expr)| (eval(&a), eval(&b));
        match expr {
            Expr::Parenthesized(e) => eval(&e.expr()),
            Expr::NameRef(n) => self.name(n.name().text(), around),
            Expr::Literal(literal) => self.literal(literal, around),
            Expr::If(e) => {
                let (condition, yes, no) = e.exprs();
                match eval(&condition) {
                    Value::Bool(true) => eval(&yes),
                    Value::Bool(false) => eval(&no),
                    _ => eval(&yes).or(eval(&no)),
                }
            }
            Expr::LogicalNot(e) => match eval(&e.operand()) {
                Value::Bool(b) => Value::Bool(!b),
                _ => Value::Some,
            },
            Expr::LogicalAnd(e) => match both(e.operands()) {
                (Value::Bool(false), _) | (_, Value::Bool(false)) => Value::Bool(false),
                (Value::Bool(true), Value::Bool(true)) => Value::Bool(true),
                _ => Value::Some,
            },
            Expr::LogicalOr(e) => match both(e.operands()) {
                (Value::Bool(true), _) | (_, Value::Bool(true)) => Value::Bool(true),
                (Value::Bool(false), Value::Bool(false)) => Value::Bool(false),
                _ => Value::Some,
            },
            Expr::Equality(e) => truth(equal(both(e.operands()))),
            Expr::Inequality(e) => truth(equal(both(e.operands())).map(|b| !b)),
            Expr::Less(e) => compare(both(e.operands()), |o| o.is_lt()),
            Expr::LessEqual(e) => compare(both(e.operands()), |o| o.is_le()),
            Expr::Greater(e) => compare(both(e.operands()), |o| o.is_gt()),
            Expr::GreaterEqual(e) => compare(both(e.operands()), |o| o.is_ge()),
            Expr::Addition(e) => match both(e.operands()) {
                (Value::Int(a), Value::Int(b)) => int(a.checked_add(b)),
                (a @ Value::Text(_), b) | (a, b @ Value::Text(_))
                    if a != Value::None && b != Value::None =>
                {
                    match (a.text(), b.text()) {
                        (Some(a), Some(b)) => Value::Text(a + &b),
                        _ => Value::Unknown,
                    }
                }
                _ => Value::Unknown,
            },
            Expr::Subtraction(e) => match both(e.operands()) {
                (Value::Int(a), Value::Int(b)) => int(a.checked_sub(b)),
                _ => Value::Unknown,
            },
            Expr::Multiplication(e) => match both(e.operands()) {
                (Value::Int(a), Value::Int(b)) => int(a.checked_mul(b)),
                _ => Value::Unknown,
            },
            Expr::Negation(e) => match eval(&e.operand()) {
                Value::Int(i) => int(i.checked_neg()),
                Value::Float(f) => Value::Float(-f),
                _ => Value::Unknown,
            },
            Expr::Index(e) => match both(e.operands()) {
                (Value::Array(items), Value::Int(i)) => usize::try_from(i)
                    .ok()
                    .and_then(|i| items.get(i).cloned())
                    .unwrap_or(Value::Unknown),
                (Value::Array(items), _) => any(items),
                (fields @ Value::Fields(_), Value::Text(key)) => fields.field(&key),
                _ => Value::Unknown,
            },
            Expr::Access(e) => {
                let (of, member) = e.operands();
                if let Expr::NameRef(n) = &of
                    && let Some(v) = self.output(n.name().text(), member.text(), around)
                {
                    return v;
                }
                eval(&of).field(member.text())
            }
            Expr::Call(c) => {
                let args: Vec<Value> = c.arguments().map(|a| eval(&a)).collect();
                call(c.target().text(), args)
            }
            _ => Value::Unknown,
        }
    }

    fn literal(&self, literal: &LiteralExpr, around: &[Guard]) -> Value {
        let eval = |e: &Expr| self.eval(e, around);
        match literal {
            LiteralExpr::Boolean(b) => Value::Bool(b.value()),
            LiteralExpr::Integer(i) => int(i.value()),
            LiteralExpr::Float(f) => f.value().map_or(Value::Some, Value::Float),
            LiteralExpr::None(_) => Value::None,
            LiteralExpr::String(s) => {
                let parts = s.parts().map(|part| match part {
                    StringPart::Text(t) if t.text().contains('\\') => None,
                    StringPart::Text(t) => Some(t.text().to_string()),
                    StringPart::Placeholder(p) if p.option().is_none() => eval(&p.expr()).text(),
                    StringPart::Placeholder(_) => None,
                });
                let text: Option<String> = parts.collect();
                text.map_or(Value::Some, Value::Text)
            }
            LiteralExpr::Array(a) => Value::Array(a.elements().map(|e| eval(&e)).collect()),
            LiteralExpr::Pair(p) => {
                let (left, right) = p.exprs();
                Value::Fields(vec![
                    ("left".to_string(), eval(&left)),
                    ("right".to_string(), eval(&right)),
                ])
            }
            LiteralExpr::Map(m) => {
                let items = m.items().map(|i| {
                    let (key, value) = i.key_value();
                    match eval(&key) {
                        Value::Text(key) => Some((key, eval(&value))),
                        _ => None,
                    }
                });
                let fields: Option<Vec<_>> = items.collect();
                fields.map_or(Value::Some, Value::Fields)
            }
            LiteralExpr::Object(o) => {
                let items = o.items().map(|i| i.name_value());
                Value::Fields(
                    items
                        .map(|(n, v)| (n.text().to_string(), eval(&v)))
                        .collect(),
                )
            }
            LiteralExpr::Struct(s) => {
                let items = s.items().map(|i| i.name_value());
                Value::Fields(
                    items
                        .map(|(n, v)| (n.text().to_string(), eval(&v)))
                        .collect(),
                )
            }
            _ => Value::Unknown,
        }
    }
}

fn int(i: Option<i64>) -> Value {
    i.map_or(Value::Some, Value::Int)
}

fn truth(b: Option<bool>) -> Value {
    b.map_or(Value::Some, Value::Bool)
}

fn equal(values: (Value, Value)) -> Option<bool> {
    match values {
        (Value::Unknown, _) | (_, Value::Unknown) => None,
        (Value::None, Value::None) => Some(true),
        (Value::None, _) | (_, Value::None) => Some(false),
        (Value::Bool(a), Value::Bool(b)) => Some(a == b),
        (a, b) => order(&a, &b).map(|o| o.is_eq()),
    }
}

fn order(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    match (a, b) {
        (Value::Int(a), Value::Int(b)) => Some(a.cmp(b)),
        (Value::Int(a), Value::Float(b)) => (*a as f64).partial_cmp(b),
        (Value::Float(a), Value::Int(b)) => a.partial_cmp(&(*b as f64)),
        (Value::Float(a), Value::Float(b)) => a.partial_cmp(b),
        (Value::Text(a), Value::Text(b)) => Some(a.cmp(b)),
        _ => None,
    }
}

fn compare((a, b): (Value, Value), holds: impl Fn(std::cmp::Ordering) -> bool) -> Value {
    truth(order(&a, &b).map(holds))
}

/// The standard functions that conditions tend to use.
fn call(name: &str, args: Vec<Value>) -> Value {
    match (name, args.as_slice()) {
        ("defined", [Value::Unknown]) => Value::Some,
        ("defined", [v]) => Value::Bool(*v != Value::None),
        ("length", [Value::Array(items)]) => Value::Int(items.len() as i64),
        ("range", [Value::Int(n)]) if (0..=LONGEST as i64).contains(n) => {
            Value::Array((0..*n).map(Value::Int).collect())
        }
        ("flatten", [Value::Array(items)]) => {
            let mut all = Vec::new();
            for item in items {
                match item {
                    Value::Array(inner) => all.extend(inner.iter().cloned()),
                    _ => return Value::Some,
                }
            }
            if all.len() > LONGEST {
                return Value::Some;
            }
            Value::Array(all)
        }
        ("select_first", [Value::Array(items), default @ ..]) => {
            let mut items = items.iter().chain(default).filter(|v| **v != Value::None);
            match items.next() {
                Some(Value::Unknown) | None => Value::Some,
                Some(v) => v.clone(),
            }
        }
        ("select_all", [Value::Array(items)]) if !items.contains(&Value::Unknown) => {
            let there = items.iter().filter(|v| **v != Value::None);
            Value::Array(there.cloned().collect())
        }
        ("select_first" | "select_all" | "length" | "range" | "flatten", _) => Value::Some,
        _ => Value::Unknown,
    }
}
