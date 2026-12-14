//! Which image each task runs in, worked out from the text of the workflows.
//!
//! Every call is followed from the workflows nothing calls, with inputs at
//! their defaults. An expression can have several possible values, as when it
//! depends on an `if`, and all of them are kept. What cannot be worked out
//! stays in the image as `~{...}`.

use std::collections::BTreeMap;
use std::rc::Rc;

use wdl_ast::v1::{Expr, LiteralExpr, StringPart};
use wdl_ast::{AstNode, AstToken};

use crate::model::{Kind, NodeKind};
use crate::repo::{DefId, Repo};

/// Past this many possible values, an expression is left as written.
const MOST: usize = 50;

#[derive(Debug)]
pub struct Image {
    pub name: String,
    /// Nothing in it is left to find out at run time.
    pub complete: bool,
    pub tasks: Vec<Use>,
}

#[derive(Debug)]
pub struct Use {
    pub task: DefId,
    pub line: usize,
    /// The comment after the setting, which often names the version.
    pub note: Option<String>,
    /// How many images the task can run in.
    pub options: usize,
    /// It depends on an input of the whole workflow that a run can set.
    pub by_default: bool,
    /// Something in the repo calls it.
    pub called: bool,
}

/// Images by name, and the tasks that set none.
pub fn all(repo: &Repo) -> (Vec<Image>, Vec<DefId>) {
    let mut runs: BTreeMap<DefId, Vec<Rc<Frame>>> = BTreeMap::new();
    let called: Vec<DefId> = repo.calls.iter().filter_map(|c| c.to).collect();
    for id in 0..repo.defs.len() {
        if repo.defs[id].kind.callable() && !called.contains(&id) {
            let top = Rc::new(Frame {
                def: id,
                caller: None,
            });
            visit(repo, top, &mut runs);
        }
    }
    let mut images: BTreeMap<String, Image> = BTreeMap::new();
    let mut without = Vec::new();
    let eval = Eval { repo };
    for (task, frames) in runs {
        let def = &repo.defs[task];
        if def.containers.is_empty() {
            without.push(task);
        }
        let doc = &repo.docs[&def.file];
        for (expr, line) in &def.containers {
            let mut found: BTreeMap<String, Known> = BTreeMap::new();
            for frame in &frames {
                for value in eval.expr(expr, frame, 0) {
                    flatten(value, expr, &mut found);
                }
            }
            for (name, known) in &found {
                let image = images.entry(name.clone()).or_insert_with(|| Image {
                    name: name.clone(),
                    complete: *known != Known::No,
                    tasks: Vec::new(),
                });
                image.tasks.push(Use {
                    task,
                    line: *line,
                    note: doc.comment_on(*line),
                    options: found.len(),
                    by_default: *known == Known::Default,
                    called: called.contains(&task),
                });
            }
        }
    }
    (images.into_values().collect(), without)
}

/// One run of a task or workflow.
struct Frame {
    def: DefId,
    /// Where it was called from, and the step there.
    caller: Option<(Rc<Frame>, usize)>,
}

fn visit(repo: &Repo, frame: Rc<Frame>, runs: &mut BTreeMap<DefId, Vec<Rc<Frame>>>) {
    let def = &repo.defs[frame.def];
    if def.kind == Kind::Task {
        runs.entry(frame.def).or_default().push(frame);
        return;
    }
    for (i, _) in def.nodes.iter().enumerate() {
        let Some(callee) = repo.callee(frame.def, i) else {
            continue;
        };
        // recursion, which WDL does not allow
        let mut above = Some(&frame);
        let mut again = false;
        while let Some(f) = above {
            again |= f.def == callee;
            above = f.caller.as_ref().map(|(f, _)| f);
        }
        if !again {
            let inner = Frame {
                def: callee,
                caller: Some((frame.clone(), i)),
            };
            visit(repo, Rc::new(inner), runs);
        }
    }
}

/// How sure a text is, least first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Known {
    /// It has `~{...}` in it.
    No,
    /// It depends on an input of the whole workflow, which a run can set.
    Default,
    Yes,
}

#[derive(Clone, Debug, PartialEq)]
enum Value {
    Text(String, Known),
    List(Vec<Vec<Value>>),
    /// A map, struct or object.
    Fields(Vec<(Vec<Value>, Vec<Value>)>),
    /// An optional value that was not given.
    Nothing,
}

fn unknown(what: &str) -> Vec<Value> {
    vec![Value::Text(format!("~{{{what}}}"), Known::No)]
}

/// An expression on one line.
fn written(expr: &Expr) -> String {
    let text = expr.inner().text().to_string();
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn add(all: &mut Vec<Value>, more: Vec<Value>) {
    for v in more {
        if !all.contains(&v) {
            all.push(v);
        }
    }
}

/// The images a value stands for. A list is a choice between them.
fn flatten(value: Value, expr: &Expr, found: &mut BTreeMap<String, Known>) {
    match value {
        Value::Text(text, complete) => {
            found.insert(text, complete);
        }
        Value::List(items) => {
            for v in items.into_iter().flatten() {
                flatten(v, expr, found);
            }
        }
        Value::Fields(_) | Value::Nothing => {
            found.insert(format!("~{{{}}}", written(expr)), Known::No);
        }
    }
}

struct Eval<'a> {
    repo: &'a Repo,
}

impl Eval<'_> {
    /// Every value `expr` can have, at least one.
    fn expr(&self, expr: &Expr, frame: &Rc<Frame>, depth: usize) -> Vec<Value> {
        let as_written = || unknown(&written(expr));
        if depth > 100 {
            return as_written();
        }
        let eval = |e: &Expr| self.expr(e, frame, depth + 1);
        let values = match expr {
            Expr::Parenthesized(e) => eval(&e.expr()),
            Expr::NameRef(n) => self.name(n.name().text(), frame, depth + 1),
            Expr::If(e) => {
                let (_, yes, no) = e.exprs();
                let mut all = eval(&yes);
                add(&mut all, eval(&no));
                all
            }
            Expr::Addition(e) => {
                let (a, b) = e.operands();
                match join(eval(&a), eval(&b)) {
                    Some(all) => all,
                    None => as_written(),
                }
            }
            Expr::Literal(LiteralExpr::String(s)) => {
                let mut all = vec![Value::Text(String::new(), Known::Yes)];
                for part in s.parts() {
                    let next = match part {
                        StringPart::Text(t) => vec![Value::Text(t.text().to_string(), Known::Yes)],
                        StringPart::Placeholder(p) if p.option().is_none() => eval(&p.expr()),
                        StringPart::Placeholder(p) => unknown(&written(&p.expr())),
                    };
                    match join(all, next) {
                        Some(joined) => all = joined,
                        None => return as_written(),
                    }
                }
                all
            }
            Expr::Literal(LiteralExpr::Integer(_) | LiteralExpr::Float(_)) => {
                vec![Value::Text(written(expr), Known::Yes)]
            }
            Expr::Literal(LiteralExpr::None(_)) => vec![Value::Nothing],
            Expr::Literal(LiteralExpr::Array(a)) => {
                vec![Value::List(a.elements().map(|e| eval(&e)).collect())]
            }
            Expr::Literal(LiteralExpr::Map(m)) => {
                let items = m.items().map(|i| i.key_value());
                vec![Value::Fields(
                    items.map(|(k, v)| (eval(&k), eval(&v))).collect(),
                )]
            }
            Expr::Literal(LiteralExpr::Object(o)) => {
                let items = o.items().map(|i| i.name_value());
                vec![Value::Fields(
                    items.map(|(k, v)| (key(k.text()), eval(&v))).collect(),
                )]
            }
            Expr::Literal(LiteralExpr::Struct(s)) => {
                let items = s.items().map(|i| i.name_value());
                vec![Value::Fields(
                    items.map(|(k, v)| (key(k.text()), eval(&v))).collect(),
                )]
            }
            Expr::Call(c) if c.target().text() == "select_first" => {
                let args: Vec<Expr> = c.arguments().collect();
                let mut all = Vec::new();
                for list in eval(&args[0]) {
                    match list {
                        Value::List(items) => add(&mut all, first(items)),
                        _ => return as_written(),
                    }
                }
                if let Some(default) = args.get(1)
                    && all.contains(&Value::Nothing)
                {
                    all.retain(|v| *v != Value::Nothing);
                    add(&mut all, eval(default));
                }
                all
            }
            Expr::Index(e) => {
                let (of, at) = e.operands();
                let at = eval(&at);
                let mut all = Vec::new();
                for v in eval(&of) {
                    match v {
                        Value::Fields(items) => add(&mut all, pick(&items, &at)),
                        Value::List(items) => {
                            let index = match at.as_slice() {
                                [Value::Text(i, Known::Yes)] => i.parse::<usize>().ok(),
                                _ => None,
                            };
                            for (i, item) in items.into_iter().enumerate() {
                                if index.is_none_or(|want| want == i) {
                                    add(&mut all, item);
                                }
                            }
                        }
                        _ => return as_written(),
                    }
                }
                all
            }
            Expr::Access(e) => {
                let (of, member) = e.operands();
                if let Expr::NameRef(n) = &of
                    && let Some(found) = self.output(n.name().text(), member.text(), frame, depth)
                {
                    return found;
                }
                let mut all = Vec::new();
                for v in eval(&of) {
                    match v {
                        Value::Fields(items) => add(&mut all, pick(&items, &key(member.text()))),
                        // `if` without `else` around it
                        Value::Nothing => {}
                        _ => return as_written(),
                    }
                }
                all
            }
            _ => as_written(),
        };
        if values.is_empty() || values.len() > MOST {
            return as_written();
        }
        values
    }

    /// What a name stands for in a run of a task or workflow.
    fn name(&self, name: &str, frame: &Rc<Frame>, depth: usize) -> Vec<Value> {
        let def = &self.repo.defs[frame.def];
        let input = def.inputs.iter().find(|p| p.name == name);
        if let (Some(_), Some((caller, step))) = (input, &frame.caller) {
            let node = &self.repo.defs[caller.def].nodes[*step];
            if let NodeKind::Step { args, .. } = &node.kind
                && let Some(arg) = args.iter().find(|a| a.name == name)
            {
                let given = match &arg.expr {
                    Some(e) => self.expr(e, caller, depth + 1),
                    None => self.name(name, caller, depth + 1),
                };
                return given;
            }
        }
        let mut all = Vec::new();
        if let Some(expr) = def.values.get(name) {
            add(&mut all, self.expr(expr, frame, depth + 1));
        }
        for node in def.nodes.iter().filter(|n| n.name == name) {
            let Some(expr) = &node.expr else { continue };
            let values = self.expr(expr, frame, depth + 1);
            if matches!(node.kind, NodeKind::Scatter) {
                for v in values {
                    match v {
                        Value::List(items) => add(&mut all, items.into_iter().flatten().collect()),
                        _ => return unknown(name),
                    }
                }
            } else {
                add(&mut all, values);
            }
            if node.conditional {
                add(&mut all, vec![Value::Nothing]);
            }
        }
        if input.is_some() && frame.caller.is_none() {
            all.iter_mut().for_each(limit);
        }
        if !all.is_empty() {
            return all;
        }
        match input {
            Some(p) if p.ty.ends_with('?') => vec![Value::Nothing],
            _ => unknown(name),
        }
    }

    /// `call.output`, where `call` is a sub-workflow.
    fn output(
        &self,
        step: &str,
        output: &str,
        frame: &Rc<Frame>,
        depth: usize,
    ) -> Option<Vec<Value>> {
        let nodes = &self.repo.defs[frame.def].nodes;
        let is_step = |n: &NodeKind| matches!(n, NodeKind::Step { .. });
        let i = nodes
            .iter()
            .position(|n| n.name == step && is_step(&n.kind))?;
        let what = format!("{step}.{output}");
        let Some(callee) = self.repo.callee(frame.def, i) else {
            return Some(unknown(&what));
        };
        let inner = Rc::new(Frame {
            def: callee,
            caller: Some((frame.clone(), i)),
        });
        let mut outputs = self.repo.defs[callee].nodes.iter();
        let node = outputs.find(|n| n.name == output && matches!(n.kind, NodeKind::Output));
        Some(match node.and_then(|n| n.expr.as_ref()) {
            Some(e) => self.expr(e, &inner, depth + 1),
            None => unknown(&what),
        })
    }
}

fn key(name: &str) -> Vec<Value> {
    vec![Value::Text(name.to_string(), Known::Yes)]
}

/// Every way to put `a` before `b`, if they are all text.
fn join(a: Vec<Value>, b: Vec<Value>) -> Option<Vec<Value>> {
    let mut all = Vec::new();
    for x in &a {
        for y in &b {
            match (x, y) {
                (Value::Text(x, p), Value::Text(y, q)) => {
                    add(&mut all, vec![Value::Text(format!("{x}{y}"), *p.min(q))]);
                }
                // not how it runs, if another value is possible
                (Value::Nothing, _) | (_, Value::Nothing) => {}
                _ => return None,
            }
        }
    }
    (!all.is_empty() && all.len() <= MOST).then_some(all)
}

/// Mark a value as one that a run can change.
fn limit(value: &mut Value) {
    if let Value::Text(_, known) = value {
        *known = Known::Default.min(*known);
    }
}

/// `select_first`: each item counts only if those before it can be absent.
fn first(items: Vec<Vec<Value>>) -> Vec<Value> {
    let mut all = Vec::new();
    for item in items {
        let optional = item.contains(&Value::Nothing);
        add(
            &mut all,
            item.into_iter().filter(|v| *v != Value::Nothing).collect(),
        );
        if !optional {
            return all;
        }
    }
    if all.is_empty() {
        all.push(Value::Nothing);
    }
    all
}

/// The entries of a map that `at` can mean: all of them if it is not known.
fn pick(items: &[(Vec<Value>, Vec<Value>)], at: &[Value]) -> Vec<Value> {
    let known = |values: &[Value]| {
        values
            .iter()
            .all(|v| matches!(v, Value::Text(_, Known::Yes)))
    };
    let mut all = Vec::new();
    for (k, v) in items {
        if !known(at) || !known(k) || k.iter().any(|k| at.contains(k)) {
            add(&mut all, v.clone());
        }
    }
    if !known(at) {
        all.iter_mut().for_each(limit);
    }
    all
}
