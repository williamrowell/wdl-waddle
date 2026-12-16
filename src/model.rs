//! One WDL document, reduced to what the commands need: its definitions,
//! their sections, and for each workflow the statements and the names each
//! one reads.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Result, bail};
use serde::Serialize;
use wdl_ast::v1::{self, ConditionalStatementClause, Decl, Expr, WorkflowStatement};
use wdl_ast::{AstNode, AstToken, Document as Wdl, Severity, SyntaxKind, SyntaxNode};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Task,
    Workflow,
    Struct,
    Enum,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Task => "task",
            Kind::Workflow => "workflow",
            Kind::Struct => "struct",
            Kind::Enum => "enum",
        }
    }

    /// Whether a `call` can target it.
    pub fn callable(self) -> bool {
        matches!(self, Kind::Task | Kind::Workflow)
    }
}

/// An input, output or struct member.
#[derive(Clone, Debug, Serialize)]
pub struct Port {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
    pub line: usize,
    /// An input the caller must supply.
    pub required: bool,
}

/// A part of a definition: `command`, `runtime`, `input`...
#[derive(Clone, Debug)]
pub struct Section {
    pub label: &'static str,
    pub start: usize,
    pub end: usize,
    /// Its named entries and their text without whitespace or comments.
    pub items: Vec<(String, String)>,
}

/// A use of a name: `call_or_variable` or `call.output`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ref {
    /// Index into [`Def::nodes`].
    pub node: usize,
    pub member: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Arg {
    pub name: String,
    /// Without whitespace or comments.
    pub text: String,
    /// `None` for `input: x`, short for `x = x`.
    pub expr: Option<Expr>,
    pub refs: Vec<Ref>,
}

#[derive(Clone, Debug)]
pub enum NodeKind {
    Input,
    Variable,
    /// The loop variable of a `scatter`.
    Scatter,
    Step {
        /// `[name]` or `[namespace, name]`
        target: Vec<String>,
        args: Vec<Arg>,
        /// Everything but the arguments, the headers around it included.
        head: String,
        /// Steps named by `after`: order only, no data.
        after: Vec<usize>,
    },
    Output,
}

/// An `if` or `scatter` around a statement.
#[derive(Clone, Debug)]
pub struct Guard {
    pub test: Test,
    pub expr: Expr,
    pub line: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Test {
    /// The statement runs if the condition is this. It is `false` for the
    /// earlier clauses when the statement is in an `else`.
    If(bool),
    /// Runs once for each item, under this name.
    Scatter(String),
}

impl Guard {
    /// The expression on one line.
    pub fn text(&self) -> String {
        let text = self.expr.inner().text().to_string();
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// Whether two statements of one workflow are in the same clause or loop.
    pub fn same(&self, other: &Guard) -> bool {
        let at = |g: &Guard| g.expr.inner().text_range();
        self.test == other.test && at(self) == at(other)
    }
}

/// A named statement in a workflow.
#[derive(Clone, Debug)]
pub struct Node {
    pub name: String,
    pub kind: NodeKind,
    pub line: usize,
    /// Empty for steps and `scatter`s.
    pub ty: String,
    /// What it is inside of, outermost first.
    pub guards: Vec<Guard>,
    /// What its value is, or what a `scatter` goes through.
    pub expr: Option<Expr>,
    /// It is in an `if`, so it may have no value.
    pub conditional: bool,
    /// Names its value is computed from. Empty for steps: see [`Arg::refs`].
    pub refs: Vec<Ref>,
    /// Names read by the `if` and `scatter` headers around it.
    pub control: Vec<Ref>,
    /// `call.output` where no call or value has that name.
    pub unresolved: Vec<String>,
    /// Its text and those headers', without whitespace or comments.
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct Def {
    pub kind: Kind,
    pub name: String,
    pub file: String,
    pub line: usize,
    pub end_line: usize,
    pub start: usize,
    pub end: usize,
    pub inputs: Vec<Port>,
    pub outputs: Vec<Port>,
    pub sections: Vec<Section>,
    /// Struct and enum names it mentions, as written.
    pub types: Vec<String>,
    /// Workflows only.
    pub nodes: Vec<Node>,
    /// Tasks only: variables and inputs that do nothing but set resources.
    pub resource_only: HashSet<String>,
    /// Tasks only: what its inputs and variables are set to.
    pub values: HashMap<String, Expr>,
    /// Tasks only: each `docker` or `container` setting, and its line.
    pub containers: Vec<(Expr, usize)>,
    /// Tasks only: its command can see the resources it was given.
    pub reads_resources: bool,
    /// Inputs and variables set to a map literal and only ever looked up by
    /// key: their type and entries.
    pub lookups: HashMap<String, Lookup>,
}

/// A map that is only looked up by key, so that adding entries to it cannot
/// change a run that worked before.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lookup {
    pub ty: String,
    /// Keys and values without whitespace or comments.
    pub entries: BTreeMap<String, String>,
    /// Each key as written.
    pub written: HashMap<String, String>,
}

#[derive(Clone, Debug)]
pub enum ImportNames {
    /// `import "x"`: structs and enums, with `alias`es as `(original, local)`.
    Types(Vec<(String, String)>),
    /// `import * from "x"`
    All,
    /// `import { a as b } from "x"`, as `(original, local)`.
    Members(Vec<(String, String)>),
}

#[derive(Clone, Debug)]
pub struct Import {
    /// The URI or module path as written.
    pub source: String,
    /// Path in the repo; `None` for URLs and symbolic module paths.
    pub file: Option<String>,
    pub namespace: Option<String>,
    pub names: ImportNames,
}

#[derive(Clone, Debug)]
pub struct Document {
    pub source: String,
    pub imports: Vec<Import>,
    pub defs: Vec<Def>,
    /// Byte ranges of comments, in order.
    pub comments: Vec<(usize, usize)>,
    line_starts: Vec<usize>,
}

impl Document {
    pub fn parse(file: &str, source: String) -> Result<Self> {
        let (doc, diagnostics) = Wdl::<SyntaxNode>::parse(&source, None);
        let line_starts: Vec<usize> = std::iter::once(0)
            .chain(source.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        if let Some(d) = diagnostics.iter().find(|d| d.severity() == Severity::Error) {
            let line = d
                .labels()
                .next()
                .map(|l| line_of(&line_starts, l.span().start()));
            match line {
                Some(line) => bail!("line {line}: {}", d.message()),
                None => bail!("{}", d.message()),
            }
        }
        let ast = doc.ast();
        let Some(ast) = ast.as_v1() else {
            bail!("unsupported WDL version");
        };
        let cx = Cx {
            file,
            lines: &line_starts,
        };
        let mut defs = Vec::new();
        defs.extend(ast.structs().map(|d| cx.structure(&d)));
        defs.extend(ast.enums().map(|d| cx.enumeration(&d)));
        defs.extend(ast.tasks().map(|d| cx.task(&d)));
        defs.extend(ast.workflows().map(|d| cx.workflow(&d)));
        defs.sort_by_key(|d| d.start);
        let comments = tokens(doc.inner())
            .filter(|t| t.kind() == SyntaxKind::Comment)
            .map(|t| range(t.text_range()))
            .collect();
        let imports = ast.imports().map(|i| read_import(file, &i)).collect();
        Ok(Document {
            source,
            imports,
            defs,
            comments,
            line_starts,
        })
    }

    pub fn line_of(&self, offset: usize) -> usize {
        line_of(&self.line_starts, offset)
    }

    /// The text of a 1-based line, without its newline.
    pub fn line(&self, line: usize) -> &str {
        let start = self.line_starts[line - 1];
        self.source[start..].lines().next().unwrap_or("")
    }

    /// The comment on a 1-based line, without its `#`.
    pub fn comment_on(&self, line: usize) -> Option<String> {
        let (start, end) = *self
            .comments
            .iter()
            .find(|(start, _)| self.line_of(*start) == line)?;
        let text = self.source[start..end].trim_start_matches('#').trim();
        (!text.is_empty()).then(|| text.to_string())
    }

    pub fn text(&self, def: &Def) -> &str {
        &self.source[def.start..def.end]
    }
}

fn line_of(starts: &[usize], offset: usize) -> usize {
    starts.partition_point(|s| *s <= offset)
}

fn range(r: impl Into<std::ops::Range<usize>>) -> (usize, usize) {
    let r = r.into();
    (r.start, r.end)
}

fn tokens(node: &SyntaxNode) -> impl Iterator<Item = wdl_ast::SyntaxToken> {
    node.descendants_with_tokens()
        .filter_map(|e| e.into_token())
}

/// The declarations in a task or workflow that are set to a map literal and
/// used only as `name[key]`. A map that is an output, passed whole to a call,
/// or given to a function such as `keys` could show its new entries.
fn lookups(def: &SyntaxNode) -> HashMap<String, Lookup> {
    let mut found: HashMap<String, Option<Lookup>> = HashMap::new();
    for decl in def.descendants().filter_map(v1::BoundDecl::cast) {
        let output = decl
            .inner()
            .ancestors()
            .any(|a| a.kind() == SyntaxKind::OutputSectionNode);
        let entries = match decl.expr() {
            Expr::Literal(v1::LiteralExpr::Map(map)) if !output => {
                let mut written = HashMap::new();
                let pairs: Vec<(String, String)> = map
                    .items()
                    .map(|i| {
                        let (k, v) = i.key_value();
                        let key = normalized(k.inner());
                        written
                            .insert(key.clone(), k.inner().text().to_string().trim().to_string());
                        (key, normalized(v.inner()))
                    })
                    .collect();
                let entries: BTreeMap<String, String> = pairs.iter().cloned().collect();
                (entries.len() == pairs.len()).then(|| Lookup {
                    ty: normalized(decl.ty().inner()),
                    entries,
                    written,
                })
            }
            _ => None,
        };
        // a name declared twice, as in both clauses of an `if`, is left out
        let name = decl.name().text().to_string();
        let twice = found.contains_key(&name);
        found.insert(name, entries.filter(|_| !twice));
    }
    for name in def.descendants().filter_map(v1::NameRefExpr::cast) {
        let looked_up = name
            .inner()
            .parent()
            .and_then(v1::IndexExpr::cast)
            .is_some_and(|i| i.operands().0.inner() == name.inner());
        if !looked_up {
            found.insert(name.name().text().to_string(), None);
        }
    }
    for input in def.descendants().filter_map(v1::CallInputItem::cast) {
        if input.expr().is_none() {
            found.insert(input.name().text().to_string(), None);
        }
    }
    // undeclared names were added as None above
    found
        .into_iter()
        .filter_map(|(n, l)| Some((n, l?)))
        .collect()
}

/// The text of `node` with whitespace and comments dropped, so that two
/// nodes compare equal exactly when only formatting differs.
fn normalized(node: &SyntaxNode) -> String {
    let parts: Vec<String> = tokens(node)
        .filter(|t| !matches!(t.kind(), SyntaxKind::Whitespace | SyntaxKind::Comment))
        .map(|t| t.text().to_string())
        .collect();
    parts.join(" ")
}

/// A type as it is usually written: `Map[String, File]?`.
fn type_text(decl: &Decl) -> String {
    normalized(decl.ty().inner())
        .replace(' ', "")
        .replace(',', ", ")
}

fn read_import(file: &str, import: &v1::ImportStatement) -> Import {
    let (source, path) = match import.source() {
        v1::ImportSource::Uri(uri) => {
            let uri = uri.text().map(|t| t.text().to_string()).unwrap_or_default();
            let path = relative_path(file, &uri);
            (uri, path)
        }
        v1::ImportSource::ModulePath(path) => (path.text().to_string(), None),
    };
    let names = match import.form() {
        v1::ImportForm::Namespace => ImportNames::Types(
            import
                .aliases()
                .map(|a| {
                    let (original, local) = a.names();
                    (original.text().to_string(), local.text().to_string())
                })
                .collect(),
        ),
        _ => match import.members() {
            Some(members) => ImportNames::Members(
                members
                    .members()
                    .map(|m| {
                        let name = m.name().text().to_string();
                        let local = m.alias().map_or(name.clone(), |a| a.text().to_string());
                        (name, local)
                    })
                    .collect(),
            ),
            None => ImportNames::All,
        },
    };
    Import {
        source,
        file: path,
        namespace: import.namespace().map(|(name, _)| name),
        names,
    }
}

/// `uri` as imported from `file`, as a repo path.
fn relative_path(file: &str, uri: &str) -> Option<String> {
    if uri.contains("://") || uri.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = file.split('/').collect();
    parts.pop();
    for part in uri.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// A name read by an expression, before the workflow's names are known.
struct RawRef {
    name: String,
    /// Set when the name is the variable of an enclosing `scatter`.
    scatter: Option<usize>,
    member: Option<String>,
}

struct RawNode {
    node: Node,
    refs: Vec<RawRef>,
    control: Vec<RawRef>,
    args: Vec<Vec<RawRef>>,
    after: Vec<String>,
}

/// Where a statement sits: the enclosing `scatter` variables and the
/// headers it is under.
#[derive(Clone, Default)]
struct Place {
    scatters: Vec<(String, usize)>,
    headers: Vec<SyntaxNode>,
    header_text: String,
    guards: Vec<Guard>,
    /// One of them is an `if`.
    conditional: bool,
}

struct Cx<'a> {
    file: &'a str,
    lines: &'a [usize],
}

impl Cx<'_> {
    fn line(&self, node: &SyntaxNode) -> usize {
        // a node's range can start with the trivia before it
        let first = tokens(node)
            .find(|t| !matches!(t.kind(), SyntaxKind::Whitespace | SyntaxKind::Comment));
        let offset = first.map_or(node.text_range().start(), |t| t.text_range().start());
        line_of(self.lines, offset.into())
    }

    fn def(&self, kind: Kind, name: &str, node: &SyntaxNode) -> Def {
        let (start, end) = range(node.text_range());
        let mut seen = HashSet::new();
        let types = node
            .descendants()
            .filter_map(|n| match n.kind() {
                SyntaxKind::TypeRefNode => {
                    v1::TypeRef::cast(n).map(|t| t.name().text().to_string())
                }
                SyntaxKind::LiteralStructNode => {
                    v1::LiteralStruct::cast(n).map(|t| t.name().text().to_string())
                }
                // `Color.Red`: kept only if the name turns out to be an enum
                SyntaxKind::AccessExprNode => {
                    v1::AccessExpr::cast(n).and_then(|a| match a.operands().0 {
                        Expr::NameRef(r) => Some(format!(".{}", r.name().text())),
                        _ => None,
                    })
                }
                _ => None,
            })
            .filter(|t| seen.insert(t.clone()))
            .collect();
        Def {
            kind,
            name: name.to_string(),
            file: self.file.to_string(),
            line: self.line(node),
            end_line: line_of(self.lines, end.saturating_sub(1)),
            start,
            end,
            inputs: Vec::new(),
            outputs: Vec::new(),
            sections: Vec::new(),
            types,
            nodes: Vec::new(),
            resource_only: HashSet::new(),
            lookups: lookups(node),
            values: HashMap::new(),
            containers: Vec::new(),
            reads_resources: false,
        }
    }

    fn section(
        &self,
        label: &'static str,
        node: &SyntaxNode,
        items: Vec<(String, String)>,
    ) -> Section {
        let (start, end) = range(node.text_range());
        Section {
            label,
            start,
            end,
            items,
        }
    }

    fn port(&self, decl: &Decl) -> Port {
        let ty = type_text(decl);
        Port {
            name: decl.name().text().to_string(),
            line: self.line(decl.inner()),
            required: decl.expr().is_none() && !ty.ends_with('?'),
            ty,
        }
    }

    fn structure(&self, d: &v1::StructDefinition) -> Def {
        let mut def = self.def(Kind::Struct, d.name().text(), d.inner());
        def.inputs = d.members().map(|m| self.port(&Decl::Unbound(m))).collect();
        def.sections = vec![self.whole("members", d.inner())];
        def
    }

    fn enumeration(&self, d: &v1::EnumDefinition) -> Def {
        let mut def = self.def(Kind::Enum, d.name().text(), d.inner());
        def.sections = vec![self.whole("choices", d.inner())];
        def
    }

    /// A section with one entry: all of it.
    fn whole(&self, label: &'static str, node: &SyntaxNode) -> Section {
        self.section(label, node, vec![(String::new(), normalized(node))])
    }

    fn input(&self, def: &mut Def, s: &v1::InputSection) {
        def.inputs = s.declarations().map(|d| self.port(&d)).collect();
        let mut items: Vec<_> = s
            .declarations()
            .map(|d| (d.name().text().to_string(), normalized(d.inner())))
            .collect();
        items.extend(
            s.validation()
                .map(|v| ("validation".to_string(), normalized(v.inner()))),
        );
        def.sections.push(self.section("input", s.inner(), items));
    }

    fn output(&self, def: &mut Def, s: &v1::OutputSection) {
        def.outputs = s
            .declarations()
            .map(|d| Port {
                required: false,
                ..self.port(&Decl::Bound(d))
            })
            .collect();
        let mut items: Vec<_> = s
            .declarations()
            .map(|d| (d.name().text().to_string(), normalized(d.inner())))
            .collect();
        items.extend(
            s.validation()
                .map(|v| ("validation".to_string(), normalized(v.inner()))),
        );
        def.sections.push(self.section("output", s.inner(), items));
    }

    fn task(&self, d: &v1::TaskDefinition) -> Def {
        let mut def = self.def(Kind::Task, d.name().text(), d.inner());
        for item in d.items() {
            let section = match &item {
                v1::TaskItem::Input(s) => {
                    self.input(&mut def, s);
                    continue;
                }
                v1::TaskItem::Output(s) => {
                    self.output(&mut def, s);
                    continue;
                }
                v1::TaskItem::Command(s) => self.whole("command", s.inner()),
                v1::TaskItem::Runtime(s) => self.section(
                    "runtime",
                    s.inner(),
                    s.items()
                        .map(|i| (i.name().text().to_string(), normalized(i.inner())))
                        .collect(),
                ),
                v1::TaskItem::Requirements(s) => self.section(
                    "requirements",
                    s.inner(),
                    s.items()
                        .map(|i| (i.name().text().to_string(), normalized(i.inner())))
                        .collect(),
                ),
                v1::TaskItem::Hints(s) => self.section(
                    "hints",
                    s.inner(),
                    s.items()
                        .map(|i| (i.name().text().to_string(), normalized(i.inner())))
                        .collect(),
                ),
                v1::TaskItem::Metadata(s) => self.whole("meta", s.inner()),
                v1::TaskItem::ParameterMetadata(s) => self.whole("parameter_meta", s.inner()),
                v1::TaskItem::Declaration(s) => self.section(
                    "variables",
                    s.inner(),
                    vec![(s.name().text().to_string(), normalized(s.inner()))],
                ),
            };
            def.sections.push(section);
        }
        for item in d.items() {
            let mut setting = |name: &str, expr: Expr, node: &SyntaxNode| {
                if is_container(name) {
                    def.containers.push((expr, self.line(node)));
                }
            };
            match item {
                v1::TaskItem::Runtime(s) => s
                    .items()
                    .for_each(|i| setting(i.name().text(), i.expr(), i.inner())),
                v1::TaskItem::Requirements(s) => s
                    .items()
                    .for_each(|i| setting(i.name().text(), i.expr(), i.inner())),
                v1::TaskItem::Declaration(d) => {
                    def.values.insert(d.name().text().to_string(), d.expr());
                }
                v1::TaskItem::Input(s) => def.values.extend(
                    s.declarations()
                        .filter_map(|d| Some((d.name().text().to_string(), d.expr()?))),
                ),
                _ => {}
            }
        }
        def.reads_resources = reads_resources(d);
        if !def.reads_resources {
            def.resource_only = resource_only(d);
        }
        def
    }

    fn workflow(&self, d: &v1::WorkflowDefinition) -> Def {
        let mut def = self.def(Kind::Workflow, d.name().text(), d.inner());
        let mut raw = Vec::new();
        if let Some(s) = d.input() {
            self.input(&mut def, &s);
            for decl in s.declarations() {
                raw.push(self.value(NodeKind::Input, &decl, &Place::default()));
            }
        }
        for s in d.statements() {
            self.statement(&s, &Place::default(), &mut raw);
        }
        if let Some(s) = d.output() {
            self.output(&mut def, &s);
            for decl in s.declarations() {
                raw.push(self.value(NodeKind::Output, &Decl::Bound(decl), &Place::default()));
            }
        }
        for (label, node) in [
            ("meta", d.metadata().map(|s| s.inner().clone())),
            (
                "parameter_meta",
                d.parameter_metadata().map(|s| s.inner().clone()),
            ),
            ("hints", d.hints().map(|s| s.inner().clone())),
        ] {
            def.sections.extend(node.map(|n| self.whole(label, &n)));
        }
        def.nodes = link(raw);
        def
    }

    fn value(&self, kind: NodeKind, decl: &Decl, place: &Place) -> RawNode {
        let refs = decl
            .expr()
            .map(|e| refs(e.inner(), &place.scatters))
            .unwrap_or_default();
        let mut raw = self.raw(decl.name().text(), kind, decl.inner(), refs, place);
        raw.node.expr = decl.expr();
        raw.node.ty = type_text(decl);
        raw
    }

    fn raw(
        &self,
        name: &str,
        kind: NodeKind,
        node: &SyntaxNode,
        refs_: Vec<RawRef>,
        place: &Place,
    ) -> RawNode {
        RawNode {
            node: Node {
                name: name.to_string(),
                kind,
                line: self.line(node),
                ty: String::new(),
                guards: place.guards.clone(),
                expr: None,
                conditional: place.conditional,
                refs: Vec::new(),
                control: Vec::new(),
                unresolved: Vec::new(),
                text: format!("{}{}", place.header_text, normalized(node)),
            },
            refs: refs_,
            control: place
                .headers
                .iter()
                .flat_map(|h| refs(h, &place.scatters))
                .collect(),
            args: Vec::new(),
            after: Vec::new(),
        }
    }

    fn statement(&self, s: &WorkflowStatement, place: &Place, out: &mut Vec<RawNode>) {
        match s {
            WorkflowStatement::Declaration(d) => {
                out.push(self.value(NodeKind::Variable, &Decl::Bound(d.clone()), place));
            }
            WorkflowStatement::Call(c) => out.push(self.call(c, place)),
            WorkflowStatement::Scatter(s) => {
                let expr = s.expr();
                let name = s.variable().text().to_string();
                let mut node = self.raw(
                    &name,
                    NodeKind::Scatter,
                    expr.inner(),
                    refs(expr.inner(), &place.scatters),
                    place,
                );
                node.node.line = self.line(s.inner());
                node.node.expr = Some(expr.clone());
                let mut inner = place.clone();
                inner.headers.push(expr.inner().clone());
                inner.header_text += &format!("scatter({name} in {}) ", normalized(expr.inner()));
                inner.guards.push(Guard {
                    test: Test::Scatter(name.clone()),
                    expr: expr.clone(),
                    line: self.line(s.inner()),
                });
                inner.scatters.push((name, out.len()));
                out.push(node);
                for s in s.statements() {
                    self.statement(&s, &inner, out);
                }
            }
            WorkflowStatement::Conditional(c) => {
                // each clause runs only if the conditions before it were false
                let mut inner = place.clone();
                inner.conditional = true;
                for clause in c.clauses() {
                    let ConditionalClause { header, body } = self.clause(&clause);
                    // the one before it, if any
                    if let Some(Guard { test, .. }) = inner
                        .guards
                        .get_mut(place.guards.len()..)
                        .and_then(|g| g.last_mut())
                    {
                        *test = Test::If(false);
                    }
                    if let Some(expr) = clause.expr() {
                        inner.guards.push(Guard {
                            test: Test::If(true),
                            line: self.line(expr.inner()),
                            expr,
                        });
                    }
                    if let Some(header) = header {
                        inner.header_text += &format!("if({}) ", normalized(&header));
                        inner.headers.push(header);
                    } else {
                        inner.header_text += "else ";
                    }
                    for s in body {
                        self.statement(&s, &inner, out);
                    }
                }
            }
        }
    }

    fn clause(&self, c: &ConditionalStatementClause) -> ConditionalClause {
        ConditionalClause {
            header: c.expr().map(|e| e.inner().clone()),
            body: c.statements().collect(),
        }
    }

    fn call(&self, c: &v1::CallStatement, place: &Place) -> RawNode {
        let target: Vec<String> = c.target().names().map(|n| n.text().to_string()).collect();
        let name = match c.alias() {
            Some(a) => a.name().text().to_string(),
            None => target.last().cloned().unwrap_or_default(),
        };
        let mut args = Vec::new();
        let mut arg_refs = Vec::new();
        for input in c.inputs() {
            let name = input.name().text().to_string();
            arg_refs.push(match input.expr() {
                Some(e) => refs(e.inner(), &place.scatters),
                // `input: x` means `x = x`
                None => vec![raw_ref(&name, None, &place.scatters)],
            });
            args.push(Arg {
                name,
                text: normalized(input.inner()),
                expr: input.expr(),
                refs: Vec::new(),
            });
        }
        let after: Vec<String> = c.after().map(|a| a.name().text().to_string()).collect();
        let kind = NodeKind::Step {
            head: format!(
                "{}{} as {name} after {}",
                place.header_text,
                target.join("."),
                after.join(" ")
            ),
            target,
            args,
            after: Vec::new(),
        };
        let mut raw = self.raw(&name, kind, c.inner(), Vec::new(), place);
        raw.args = arg_refs;
        raw.after = after;
        raw
    }
}

/// The variables and inputs of a task that do nothing but set resources.
fn resource_only(task: &v1::TaskDefinition) -> HashSet<String> {
    let mut variables: HashMap<String, Vec<RawRef>> = HashMap::new();
    let mut data: Vec<RawRef> = Vec::new();
    let mut resources: Vec<RawRef> = Vec::new();
    let mut setting = |name: &str, node: &SyntaxNode| {
        if sets_resources(name) {
            resources.extend(refs(node, &[]));
        } else {
            data.extend(refs(node, &[]));
        }
    };
    let mut other = Vec::new();
    for item in task.items() {
        match &item {
            v1::TaskItem::Runtime(s) => {
                s.items().for_each(|i| setting(i.name().text(), i.inner()));
            }
            v1::TaskItem::Requirements(s) => {
                s.items().for_each(|i| setting(i.name().text(), i.inner()));
            }
            v1::TaskItem::Hints(s) => {
                s.items().for_each(|i| setting(i.name().text(), i.inner()));
            }
            v1::TaskItem::Declaration(s) => {
                variables.insert(s.name().text().to_string(), refs(s.inner(), &[]));
            }
            v1::TaskItem::Input(s) => {
                for d in s.declarations() {
                    variables.insert(d.name().text().to_string(), refs(d.inner(), &[]));
                }
                other.extend(s.validation().iter().flat_map(|v| refs(v.inner(), &[])));
            }
            v1::TaskItem::Output(s) => other.extend(refs(s.inner(), &[])),
            v1::TaskItem::Command(s) => other.extend(refs(s.inner(), &[])),
            v1::TaskItem::Metadata(_) | v1::TaskItem::ParameterMetadata(_) => {}
        }
    }
    data.extend(other);
    let reach = |from: &[RawRef]| {
        let mut into = HashSet::new();
        let mut todo: Vec<&RawRef> = from.iter().collect();
        while let Some(r) = todo.pop() {
            if let Some(inner) = variables.get(&r.name)
                && into.insert(r.name.clone())
            {
                todo.extend(inner);
            }
        }
        into
    };
    &reach(&resources) - &reach(&data)
}

/// Whether a task can see the resources it was given: `~{task.cpu}`, or a
/// command that counts processors.
fn reads_resources(task: &v1::TaskDefinition) -> bool {
    refs(task.inner(), &[]).iter().any(|r| {
        r.name == "task"
            && matches!(
                r.member.as_deref(),
                None | Some("cpu" | "memory" | "gpu" | "fpga" | "disks")
            )
    }) || task.command().is_some_and(|c| {
        let text = c.inner().text().to_string();
        text.split(|c: char| !c.is_alphanumeric() && c != '_')
            .any(|word| matches!(word, "nproc" | "cpu_count"))
    })
}

fn is_container(entry: &str) -> bool {
    matches!(entry, "docker" | "container")
}

/// Whether a `runtime`, `requirements` or `hints` entry only decides how much
/// a task gets to run with. The container and accelerators can change what
/// it computes.
pub fn sets_resources(entry: &str) -> bool {
    let entry = entry.to_lowercase();
    !is_container(&entry)
        && !["gpu", "fpga", "accelerator", "nvidia"]
            .iter()
            .any(|word| entry.contains(word))
}

struct ConditionalClause {
    header: Option<SyntaxNode>,
    body: Vec<WorkflowStatement>,
}

fn raw_ref(name: &str, member: Option<String>, scatters: &[(String, usize)]) -> RawRef {
    RawRef {
        name: name.to_string(),
        scatter: scatters
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .map(|(_, i)| *i),
        member,
    }
}

/// Every name an expression reads, including inside string placeholders.
fn refs(expr: &SyntaxNode, scatters: &[(String, usize)]) -> Vec<RawRef> {
    expr.descendants()
        .filter_map(v1::NameRefExpr::cast)
        .map(|name| {
            let member = name
                .inner()
                .parent()
                .and_then(v1::AccessExpr::cast)
                .map(|a| a.operands().1.text().to_string());
            raw_ref(name.name().text(), member, scatters)
        })
        .collect()
}

/// Turn names into node indexes. A name can have several nodes (the clauses
/// of an `if`/`else`); names that are not nodes (enums) are dropped.
fn link(raw: Vec<RawNode>) -> Vec<Node> {
    let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, r) in raw.iter().enumerate() {
        if !matches!(r.node.kind, NodeKind::Scatter) {
            by_name.entry(r.node.name.clone()).or_default().push(i);
        }
    }
    let find = |r: &RawRef| -> Vec<Ref> {
        let nodes = match r.scatter {
            Some(i) => vec![i],
            None => by_name.get(&r.name).cloned().unwrap_or_default(),
        };
        nodes
            .into_iter()
            .map(|node| Ref {
                node,
                member: r.member.clone(),
            })
            .collect()
    };
    let find_all = |refs: &[RawRef]| -> Vec<Ref> {
        let mut out: Vec<Ref> = Vec::new();
        for r in refs.iter().flat_map(&find) {
            if !out.contains(&r) {
                out.push(r);
            }
        }
        out
    };
    raw.iter()
        .map(|r| {
            let mut node = r.node.clone();
            node.refs = find_all(&r.refs);
            node.control = find_all(&r.control);
            node.unresolved = r
                .refs
                .iter()
                .chain(&r.control)
                .chain(r.args.iter().flatten())
                .filter(|r| r.scatter.is_none() && !by_name.contains_key(&r.name))
                .filter_map(|r| Some(format!("{}.{}", r.name, r.member.as_ref()?)))
                .collect();
            if let NodeKind::Step { args, after, .. } = &mut node.kind {
                for (arg, refs) in args.iter_mut().zip(&r.args) {
                    arg.refs = find_all(refs);
                }
                *after = r
                    .after
                    .iter()
                    .flat_map(|n| by_name.get(n).cloned().unwrap_or_default())
                    .collect();
            }
            node
        })
        .collect()
}
