//! `omnix mods validate <dir>` (`docs/omnix.md` 4.18): a mod read the way
//! the engine will load it, before any session does. The manifest is
//! checked, the module and every file it imports are parsed with oxc, and
//! what the module hooks, calls on `$`, reads and writes in `$.state` and
//! names in `$.env` is listed, with every refusal the load would meet.
//!
//! The same analysis gates every load (`chain::Engine::load`) and is what a
//! `plugin.register` hook reads as `uses`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use oxc_allocator::Allocator;
use oxc_ast::AstKind;
use oxc_ast::ast::{
    Argument, BindingPattern, Expression, ImportOrExportKind, ObjectPropertyKind, PropertyKey,
    Statement,
};
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_span::{GetSpan, SourceType};
use serde_json::{Value, json};

use super::events;
use super::loader::{self, Manifest, Resolved};

/// One `on(...)` the module makes.
#[derive(Debug, Clone, PartialEq)]
pub struct Hook {
    /// The event pattern, as written.
    pub event: String,
    /// The matcher's source text, when one is given.
    pub matcher: Option<String>,
    /// Whether the registration carries a `.catch` handler.
    pub catch: bool,
    /// Whether the hook or its `.catch` reads `next` in its body.
    pub uses_next: bool,
}

impl Hook {
    /// The command a `command.run` matcher names by one literal
    /// (`{ command: 'x' }`).
    pub fn command_named(&self) -> Option<String> {
        if self.event != "command.run" {
            return None;
        }
        let m = one_line(self.matcher.as_deref()?);
        let inner = m.trim().strip_prefix('{')?.strip_suffix('}')?.trim();
        let v = inner
            .strip_prefix("command:")?
            .trim()
            .trim_end_matches(',')
            .trim();
        let quoted = v.len() >= 2
            && (v.starts_with('\'') && v.ends_with('\'') || v.starts_with('"') && v.ends_with('"'));
        if !quoted {
            return None;
        }
        let name = &v[1..v.len() - 1];
        (!name.contains([',', '\'', '"'])).then(|| name.to_string())
    }
}

/// What `validate` found.
#[derive(Debug, Clone, Default)]
pub struct Analysis {
    /// The mod folder read.
    pub dir: PathBuf,
    /// The manifest, when it read.
    pub manifest: Option<Manifest>,
    /// The module `hooks.json` names, when it resolved.
    pub module: Option<PathBuf>,
    /// Every module file reached from it through its imports.
    pub files: Vec<PathBuf>,
    /// Every `on(...)`, in source order.
    pub hooks: Vec<Hook>,
    /// Every `$.noun.method` called, as `noun.method`.
    pub calls: BTreeSet<String>,
    /// The command names `$.command.register` is given literally.
    pub registered: BTreeSet<String>,
    /// The `$.state` references read, as `plugin/key`.
    pub reads: BTreeSet<String>,
    /// The `$.state` references written (`$.state.set`, `update`), as
    /// `plugin/key`.
    pub writes: BTreeSet<String>,
    /// The `$.env` names read.
    pub env_reads: BTreeSet<String>,
    /// The `$.env` names written with `$.env.set`.
    pub env_writes: BTreeSet<String>,
    /// What loads but does not do what it reads as (an unraised event).
    pub warnings: Vec<String>,
    /// What the engine refuses to load; any one fails `validate`.
    pub refusals: Vec<String>,
}

/// The most module files a mod may reach through its imports.
pub const MAX_FILES: usize = 500;

/// Reads the mod in `dir` the way the engine loads it.
pub fn analyze(dir: &Path) -> Analysis {
    let mut out = Analysis {
        dir: dir.to_path_buf(),
        ..Analysis::default()
    };
    match loader::read_manifest(dir) {
        Ok(m) => out.manifest = Some(m),
        Err(refusals) => out.refusals.extend(refusals),
    }
    let module = match loader::module_path(dir) {
        Ok(m) => m,
        Err(e) => {
            out.refusals.push(e);
            return out;
        }
    };
    out.module = Some(module.clone());
    let mut queue = vec![module];
    let mut seen = BTreeSet::new();
    while let Some(file) = queue.pop() {
        if !seen.insert(file.clone()) {
            continue;
        }
        if seen.len() > MAX_FILES {
            out.refusals.push(format!(
                "the module reaches more than {MAX_FILES} files through its imports"
            ));
            break;
        }
        out.files.push(file.clone());
        let found = read_file(dir, &file, &mut out);
        queue.extend(found);
    }
    for hook in &out.hooks {
        if let Some(warning) = events::pattern_warning(&hook.event) {
            out.warnings.push(warning);
        }
    }
    out.warnings.dedup();
    out
}

/// Parses one file, records what it does, and returns the files it imports.
fn read_file(root: &Path, file: &Path, out: &mut Analysis) -> Vec<PathBuf> {
    let rel = file
        .strip_prefix(root)
        .unwrap_or(file)
        .to_string_lossy()
        .replace('\\', "/");
    let source = match std::fs::read_to_string(file) {
        Ok(s) => s,
        Err(e) => {
            out.refusals.push(format!("{rel} could not be read: {e}"));
            return Vec::new();
        }
    };
    let Ok(source_type) = SourceType::from_path(file) else {
        out.refusals
            .push(format!("{rel} is not a .ts, .tsx, .js, .mjs or .jsx file"));
        return Vec::new();
    };
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, &source, source_type.with_module(true)).parse();
    if let Some(error) = parsed.diagnostics.errors().next() {
        out.refusals.push(format!("{rel}: {error}"));
        return Vec::new();
    }
    let program = allocator.alloc(parsed.program);
    let semantic = SemanticBuilder::new().with_build_nodes(true).build(program);
    let nodes = semantic.semantic.nodes();
    let line = |offset: u32| {
        source[..(offset as usize).min(source.len())]
            .lines()
            .count()
            .max(1)
    };
    let consts = constants(program);
    let on_name = register_param(program).unwrap_or_else(|| "on".to_string());
    let mut imports = Vec::new();
    let mut resolve =
        |spec: &str, at: u32, out: &mut Analysis| match loader::resolve(root, file, spec) {
            Ok(Resolved::File(path)) => imports.push(path),
            Ok(Resolved::Shim) => {}
            Ok(Resolved::TestShim) => {
                if !rel.ends_with(".test.ts") && !rel.ends_with(".test.tsx") {
                    out.refusals.push(format!(
                        "{rel}:{}: `{spec}` imports only into a *.test.ts file",
                        line(at)
                    ));
                }
            }
            Err(reason) => out
                .refusals
                .push(format!("{rel}:{}: import {reason}", line(at))),
        };
    for node in nodes.iter() {
        match node.kind() {
            AstKind::ImportDeclaration(decl) => {
                let all_types = decl.import_kind == ImportOrExportKind::Type
                    || decl.specifiers.as_ref().is_some_and(|s| {
                        !s.is_empty()
                            && s.iter().all(|spec| match spec {
                                oxc_ast::ast::ImportDeclarationSpecifier::ImportSpecifier(i) => {
                                    i.import_kind == ImportOrExportKind::Type
                                }
                                _ => false,
                            })
                    });
                if !all_types {
                    resolve(decl.source.value.as_str(), decl.span.start, out);
                }
            }
            AstKind::ExportFromDeclaration(decl) => {
                if decl.export_kind != ImportOrExportKind::Type {
                    resolve(decl.source.value.as_str(), decl.span.start, out);
                }
            }
            AstKind::ExportAllDeclaration(decl) => {
                if decl.export_kind != ImportOrExportKind::Type {
                    resolve(decl.source.value.as_str(), decl.span.start, out);
                }
            }
            AstKind::ImportExpression(expr) => {
                out.refusals.push(format!(
                    "{rel}:{}: import() (a module holding import() does not load)",
                    line(expr.span.start)
                ));
            }
            AstKind::CallExpression(call) => {
                let at = line(call.span.start);
                // on(event, matcher?, hook)
                if let Expression::Identifier(id) = &call.callee
                    && id.name.as_str() == on_name
                {
                    let event = call.arguments.first().and_then(literal_arg);
                    let Some(event) = event else {
                        out.refusals.push(format!(
                            "{rel}:{at}: {on_name}() names its event other than literally"
                        ));
                        continue;
                    };
                    let matcher = (call.arguments.len() >= 3).then(|| {
                        let span = call.arguments[1].span();
                        one_line(&source[span.start as usize..span.end as usize])
                    });
                    let parent = nodes.parent_node(node.id());
                    let catch_call = match parent.kind() {
                        AstKind::StaticMemberExpression(m)
                            if m.property.name.as_str() == "catch" =>
                        {
                            match nodes.parent_kind(parent.id()) {
                                AstKind::CallExpression(c) => Some(c),
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    // `next` read in a hook's or its handler's body (its own
                    // parameter list left out).
                    // Whether a hook may call its `next`: its third
                    // parameter read in its body by whatever name, or a
                    // rest parameter or `arguments` that may hold it. A
                    // hook given by name or member (`on(e, handler)`) has
                    // its body elsewhere, so it is taken to.
                    let reads_next = |arg: Option<&Argument>| {
                        arg.and_then(Argument::as_expression).is_some_and(|f| {
                            let (params, body) = match unwrap_ts(f) {
                                Expression::ArrowFunctionExpression(a) => {
                                    (&a.params, a.body.span())
                                }
                                Expression::FunctionExpression(f) => {
                                    (&f.params, f.body.as_ref().map_or(f.span, |b| b.span))
                                }
                                _ => return true,
                            };
                            let text = &source[body.start as usize..body.end as usize];
                            if params.rest.is_some() || word_in(text, "arguments") {
                                return true;
                            }
                            match params.items.get(2).map(|p| &p.pattern) {
                                None => false,
                                Some(BindingPattern::BindingIdentifier(id)) => {
                                    word_in(text, id.name.as_str())
                                }
                                Some(_) => true,
                            }
                        })
                    };
                    let uses_next = reads_next(call.arguments.last())
                        || catch_call.is_some_and(|c| reads_next(c.arguments.first()));
                    out.hooks.push(Hook {
                        event,
                        matcher,
                        catch: catch_call.is_some(),
                        uses_next,
                    });
                    continue;
                }
                // $.noun.method(...)
                if let Some(path) = dollar_path(&call.callee) {
                    out.calls.insert(path.clone());
                    if path == "command.register"
                        && let Some(Expression::ObjectExpression(spec)) = call
                            .arguments
                            .first()
                            .and_then(Argument::as_expression)
                            .map(unwrap_ts)
                    {
                        for prop in &spec.properties {
                            if let oxc_ast::ast::ObjectPropertyKind::ObjectProperty(p) = prop
                                && p.key.static_name().is_some_and(|k| k == "name")
                                && let Some(name) = literal_expr(&p.value)
                            {
                                out.registered.insert(name);
                            }
                        }
                    }
                    match path.as_str() {
                        "state.get" | "state.set" => {
                            let refs = call
                                .arguments
                                .first()
                                .and_then(Argument::as_expression)
                                .map(|e| state_refs(e, &consts, 0));
                            let set = if path == "state.get" {
                                &mut out.reads
                            } else {
                                &mut out.writes
                            };
                            match refs {
                                Some(Ok(refs)) => set.extend(refs),
                                _ => out.refusals.push(format!(
                                    "{rel}:{at}: $.{path} names its reference other than literally"
                                )),
                            }
                        }
                        "env.get" | "env.set" => {
                            match call.arguments.first().and_then(literal_arg) {
                                Some(name) => {
                                    if path == "env.get" {
                                        out.env_reads.insert(name);
                                    } else {
                                        out.env_writes.insert(name);
                                    }
                                }
                                None => out.refusals.push(format!(
                                    "{rel}:{at}: $.{path} names its variable other than literally"
                                )),
                            }
                        }
                        _ => {}
                    }
                    continue;
                }
                // read($, ref), update($, ref, fn), atom(ref, ...)
                if let Expression::Identifier(id) = &call.callee {
                    let name = id.name.as_str();
                    let arg = |i: usize| call.arguments.get(i).and_then(Argument::as_expression);
                    match name {
                        "read" | "update" if is_dollar(arg(0)) => {
                            let refs = arg(1).map(|e| state_refs(e, &consts, 0));
                            match refs {
                                Some(Ok(refs)) => {
                                    out.calls.insert("state.get".into());
                                    out.reads.extend(refs.iter().cloned());
                                    if name == "update" {
                                        out.calls.insert("state.set".into());
                                        out.writes.extend(refs);
                                    }
                                }
                                _ => out.refusals.push(format!(
                                    "{rel}:{at}: {name}() names its state other than literally"
                                )),
                            }
                        }
                        "atom" => {
                            if let Some(Err(_)) = arg(0).map(|e| state_refs(e, &consts, 0)) {
                                out.refusals.push(format!(
                                    "{rel}:{at}: atom() names its reference other than literally"
                                ));
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    imports
}

/// Whether `source` (read from `path`) holds an `import()` expression; a
/// file that does not parse counts as holding none (the transpile refuses
/// it on its own).
pub fn holds_import_expression(path: &Path, source: &str) -> bool {
    let Ok(source_type) = SourceType::from_path(path) else {
        return false;
    };
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, source_type.with_module(true)).parse();
    let program = allocator.alloc(parsed.program);
    let semantic = SemanticBuilder::new().with_build_nodes(true).build(program);
    semantic
        .semantic
        .nodes()
        .iter()
        .any(|n| matches!(n.kind(), AstKind::ImportExpression(_)))
}

/// The name `register`'s first parameter binds (`on` in every example).
fn register_param(program: &oxc_ast::ast::Program) -> Option<String> {
    let first = |params: &oxc_ast::ast::FormalParameters| -> Option<String> {
        match &params.items.first()?.pattern {
            BindingPattern::BindingIdentifier(id) => Some(id.name.to_string()),
            _ => None,
        }
    };
    for stmt in &program.body {
        let decl = match stmt {
            Statement::ExportDeclaration(e) => Some(&e.declaration),
            _ => None,
        };
        match decl {
            Some(oxc_ast::ast::Declaration::FunctionDeclaration(f))
                if f.id.as_ref().is_some_and(|id| id.name == "register") =>
            {
                return first(&f.params);
            }
            Some(oxc_ast::ast::Declaration::VariableDeclaration(v)) => {
                for d in &v.declarations {
                    let named = matches!(&d.id, BindingPattern::BindingIdentifier(id) if id.name == "register");
                    if !named {
                        continue;
                    }
                    match d.init.as_ref().map(unwrap_ts) {
                        Some(Expression::ArrowFunctionExpression(a)) => return first(&a.params),
                        Some(Expression::FunctionExpression(f)) => return first(&f.params),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// Every `const name = <init>` of the file's top level, by name.
fn constants<'a>(program: &'a oxc_ast::ast::Program<'a>) -> BTreeMap<String, &'a Expression<'a>> {
    let mut out = BTreeMap::new();
    for stmt in &program.body {
        let decl = match stmt {
            Statement::VariableDeclaration(v) => Some(v),
            Statement::ExportDeclaration(e) => match &e.declaration {
                oxc_ast::ast::Declaration::VariableDeclaration(v) => Some(v),
                _ => None,
            },
            _ => None,
        };
        for d in decl.into_iter().flat_map(|v| v.declarations.iter()) {
            if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) {
                out.insert(id.name.to_string(), init);
            }
        }
    }
    out
}

fn unwrap_ts<'a>(e: &'a Expression<'a>) -> &'a Expression<'a> {
    match e {
        Expression::TSAsExpression(a) => unwrap_ts(&a.expression),
        Expression::TSSatisfiesExpression(s) => unwrap_ts(&s.expression),
        Expression::TSNonNullExpression(n) => unwrap_ts(&n.expression),
        Expression::ParenthesizedExpression(p) => unwrap_ts(&p.expression),
        other => other,
    }
}

/// The `plugin/key` pairs a state source names: a `{ plugin, key }`
/// literal, an `atom` or `memberOf` of one, a `derive` over several, or a
/// top level constant holding one of those.
fn state_refs(
    e: &Expression,
    consts: &BTreeMap<String, &Expression>,
    depth: u32,
) -> Result<Vec<String>, ()> {
    if depth > 8 {
        return Err(());
    }
    match unwrap_ts(e) {
        Expression::ObjectExpression(obj) => {
            let mut plugin = None;
            let mut key = None;
            for prop in &obj.properties {
                let ObjectPropertyKind::ObjectProperty(p) = prop else {
                    continue;
                };
                let PropertyKey::StaticIdentifier(name) = &p.key else {
                    continue;
                };
                let text = literal_expr(&p.value);
                match name.name.as_str() {
                    "plugin" => plugin = Some(text.ok_or(())?),
                    "key" => key = Some(text.ok_or(())?),
                    _ => {}
                }
            }
            match (plugin, key) {
                (Some(p), Some(k)) => Ok(vec![format!("{p}/{k}")]),
                _ => Err(()),
            }
        }
        Expression::Identifier(id) => match consts.get(id.name.as_str()) {
            Some(init) => state_refs(init, consts, depth + 1),
            None => Err(()),
        },
        Expression::CallExpression(call) => {
            let Expression::Identifier(id) = &call.callee else {
                return Err(());
            };
            let arg = |i: usize| call.arguments.get(i).and_then(Argument::as_expression);
            match id.name.as_str() {
                "atom" | "memberOf" => arg(0).map_or(Err(()), |a| state_refs(a, consts, depth + 1)),
                "derive" => {
                    let Some(Expression::ArrayExpression(list)) = arg(0).map(unwrap_ts) else {
                        return Err(());
                    };
                    let mut out = Vec::new();
                    for el in &list.elements {
                        let e = el.as_expression().ok_or(())?;
                        out.extend(state_refs(e, consts, depth + 1)?);
                    }
                    Ok(out)
                }
                _ => Err(()),
            }
        }
        _ => Err(()),
    }
}

fn is_dollar(e: Option<&Expression>) -> bool {
    matches!(e.map(unwrap_ts), Some(Expression::Identifier(id)) if id.name == "$")
}

/// `noun.method` for a callee spelled `$.noun.method`.
fn dollar_path(callee: &Expression) -> Option<String> {
    let Expression::StaticMemberExpression(method) = unwrap_ts(callee) else {
        return None;
    };
    let Expression::StaticMemberExpression(noun) = unwrap_ts(&method.object) else {
        return None;
    };
    let Expression::Identifier(root) = unwrap_ts(&noun.object) else {
        return None;
    };
    (root.name == "$").then(|| format!("{}.{}", noun.property.name, method.property.name))
}

fn literal_arg(arg: &Argument) -> Option<String> {
    literal_expr(arg.as_expression()?)
}

fn literal_expr(e: &Expression) -> Option<String> {
    match unwrap_ts(e) {
        Expression::StringLiteral(s) => Some(s.value.to_string()),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() => t
            .quasis
            .first()
            .and_then(|q| q.value.cooked.as_ref())
            .map(|c| c.to_string()),
        _ => None,
    }
}

/// Whether `word` stands alone in `text` (no letter, digit, `_` or `$`
/// beside it).
fn word_in(text: &str, word: &str) -> bool {
    let ident = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    text.match_indices(word).any(|(at, _)| {
        !text[..at].chars().next_back().is_some_and(ident)
            && !text[at + word.len()..].chars().next().is_some_and(ident)
    })
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Analysis {
    /// Gating hooks, each with whether its registration carries a `.catch`;
    /// a `command.run` hook answering its own command is none (it refuses
    /// nobody else's command: `answers_own`).
    pub fn gating(&self) -> Vec<&Hook> {
        self.hooks
            .iter()
            .filter(|h| events::is_gating(&h.event) && !self.answers_own(h))
            .collect()
    }

    /// The `command.run` hooks answering the mod's own command
    /// (`answers_own`), which Claude Code reports apart from the gating
    /// ones.
    pub fn own_commands(&self) -> Vec<&Hook> {
        self.hooks.iter().filter(|h| self.answers_own(h)).collect()
    }

    /// A `command.run` hook answering this mod's own command: matched to a
    /// name the module registers literally, not a built in one, and reading
    /// no `next` (it refuses nobody else's command), as Claude Code
    /// reports it.
    pub fn answers_own(&self, h: &Hook) -> bool {
        !h.uses_next
            && h.command_named().is_some_and(|name| {
                self.registered.contains(&name)
                    && !crate::mods::BUILT_IN_COMMANDS
                        .iter()
                        .any(|b| b.eq_ignore_ascii_case(&name))
            })
    }

    /// `plugin.register`'s `uses`: the events hooked, the calls made, the
    /// env names and the state refs read and written.
    pub fn uses(&self) -> Value {
        let refs = |set: &BTreeSet<String>| -> Vec<Value> {
            set.iter()
                .map(|r| {
                    let (plugin, key) = r.split_once('/').unwrap_or((r, ""));
                    json!({"plugin": plugin, "key": key})
                })
                .collect()
        };
        let events: BTreeSet<&str> = self.hooks.iter().map(|h| h.event.as_str()).collect();
        json!({
            "events": events,
            "calls": self.calls,
            "env": {"reads": self.env_reads, "writes": self.env_writes},
            "state": {"reads": refs(&self.reads), "writes": refs(&self.writes)},
        })
    }

    /// The same as one object (`--json`).
    pub fn json(&self) -> Value {
        json!({
            "name": self.manifest.as_ref().map(|m| m.name.clone()),
            "version": self.manifest.as_ref().and_then(|m| m.version.clone()),
            "module": self.module.as_ref().map(|m| self.relative(m)),
            "events": self.hooks.iter().map(|h| json!({"event": h.event, "matcher": h.matcher, "catch": h.catch})).collect::<Vec<_>>(),
            "calls": self.calls,
            "state": {"reads": self.reads, "writes": self.writes},
            "env": {"reads": self.env_reads, "writes": self.env_writes},
            "gatingHooks": self.gating().iter().map(|h| json!({"event": h.event, "matcher": h.matcher, "catch": h.catch})).collect::<Vec<_>>(),
            "warnings": self.warnings,
            "refusals": self.refusals,
        })
    }

    fn relative(&self, path: &Path) -> String {
        path.strip_prefix(&self.dir)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/")
    }

    /// The report `omnix mods validate` prints.
    pub fn text(&self) -> String {
        let mut out = String::new();
        let name = self
            .manifest
            .as_ref()
            .map_or("(no name)".to_string(), |m| match &m.version {
                Some(v) => format!("{} {v}", m.name),
                None => m.name.clone(),
            });
        out.push_str(&name);
        if let Some(module) = &self.module {
            out.push_str(&format!(": {}", self.relative(module)));
        }
        out.push('\n');
        let hook_line = |h: &Hook| match &h.matcher {
            Some(m) => format!("{} {m}", h.event),
            None => h.event.clone(),
        };
        if !self.hooks.is_empty() {
            out.push_str("hooks:\n");
            for h in &self.hooks {
                let catch = if h.catch { " (.catch)" } else { "" };
                out.push_str(&format!("  {}{catch}\n", hook_line(h)));
            }
        }
        let list = |label: &str, set: &BTreeSet<String>, out: &mut String| {
            if !set.is_empty() {
                let items: Vec<&str> = set.iter().map(String::as_str).collect();
                out.push_str(&format!("{label}: {}\n", items.join(", ")));
            }
        };
        let calls: BTreeSet<String> = self.calls.iter().map(|c| format!("$.{c}")).collect();
        list("calls", &calls, &mut out);
        list("state reads", &self.reads, &mut out);
        list("state writes", &self.writes, &mut out);
        list("env reads", &self.env_reads, &mut out);
        list("env writes", &self.env_writes, &mut out);
        for h in self.gating() {
            let with = if h.catch { "with" } else { "without" };
            out.push_str(&format!("gating hook {with} .catch: {}\n", hook_line(h)));
        }
        for h in self.own_commands() {
            out.push_str(&format!("answers its own command: {}\n", hook_line(h)));
        }
        for w in &self.warnings {
            out.push_str(&format!("warning: {w}\n"));
        }
        for r in &self.refusals {
            out.push_str(&format!("refused: {r}\n"));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, rel: &str, text: &str) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn folder(module: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            loader::MANIFEST,
            r#"{"name": "guard", "version": "1.0.0"}"#,
        );
        write(
            dir.path(),
            loader::HOOKS,
            r#"{"modules": ["./register.ts"]}"#,
        );
        write(dir.path(), "hooks/register.ts", module);
        dir
    }

    #[test]
    fn only_a_hook_answering_a_command_the_mod_registers_is_its_own() {
        let dir = folder(
            r#"
const handler = ($, e, next) => next(e)
const hooks = { run: ($, e, next) => next(e) }
export const register = on => {
  on('session.start', async ($, e, next) => {
    await $.command.register({ name: 'mine', description: 'x' }); await $.command.register({ name: 'passes', description: 'y' })
    await $.command.register({ name: 'help', description: 'z' }); await $.command.register({ name: 'byname', description: 'z' })
    await $.command.register({ name: 'member', description: 'z' }); await $.command.register({ name: 'rest', description: 'z' })
    await $.command.register({ name: 'args', description: 'z' }); await $.command.register({ name: 'renamed', description: 'z' })
    return next(e)
  })
  on('command.run', { command: 'mine' }, async $ => ({ text: 'ok' }))
  on('command.run', { command: 'theirs' }, async $ => ({ text: 'taken' }))
  on('command.run', { command: 'passes' }, async ($, e, next) => next(e))
  on('command.run', { command: 'help' }, async $ => ({ text: 'no' }))
  on('command.run', { command: 'byname' }, handler)
  on('command.run', { command: 'member' }, hooks.run)
  on('command.run', { command: 'rest' }, async (...a) => a[2](a[1]))
  on('command.run', { command: 'args' }, async function ($) { return arguments[2](arguments[1]) })
  on('command.run', { command: 'renamed' }, async ($, e, go) => go(e))
}
"#,
        );
        let text = analyze(dir.path()).text();
        assert!(
            text.contains("answers its own command: command.run { command: 'mine' }"),
            "{text}"
        );
        // Not its own: another's command, one passed on by `next` under
        // any name, through a rest parameter or `arguments`, a hook whose
        // body is elsewhere, and a built in one even when registered.
        for other in [
            "theirs", "passes", "help", "byname", "member", "rest", "args", "renamed",
        ] {
            assert!(
                text.contains(&format!(
                    "gating hook without .catch: command.run {{ command: '{other}' }}"
                )),
                "{other}: {text}"
            );
        }
    }

    #[test]
    fn hooks_calls_state_and_gating_lines_are_read() {
        let dir = folder(
            r#"
import { atom, read, update } from 'claude-code'
import type { Register } from 'claude-code'
const last = atom({ plugin: 'guard', key: 'last' } as const, null)
export const register: Register = on => {
  on('tool.call', { tool: 'Bash' }, async ($, e, next) => {
    await update($, last, () => e.command)
    $.ui.status('x')
    const v = await $.env.get('HOME')
    return next(e)
  }).catch(($, e, next) => ({ deny: 'failed' }))
  on('tool.check', ($, e, next) => next(e))
  on('turn.step', ($, e, next) => next(e))
}
"#,
        );
        let a = analyze(dir.path());
        assert!(a.refusals.is_empty(), "{:?}", a.refusals);
        assert_eq!(a.hooks.len(), 3);
        assert!(a.hooks[0].catch);
        assert_eq!(a.hooks[0].matcher.as_deref(), Some("{ tool: 'Bash' }"));
        assert!(a.calls.contains("ui.status"));
        assert!(a.writes.contains("guard/last"));
        assert!(a.env_reads.contains("HOME"));
        let text = a.text();
        assert!(
            text.contains("gating hook with .catch: tool.call { tool: 'Bash' }"),
            "{text}"
        );
        assert!(
            text.contains("gating hook without .catch: tool.check"),
            "{text}"
        );
        assert!(
            text.contains("warning: `turn.step` is not raised"),
            "{text}"
        );
    }

    #[test]
    fn a_module_reaching_more_than_five_hundred_files_is_refused() {
        let imports: String = (0..=MAX_FILES)
            .map(|i| {
                format!(
                    "import './f{i}.ts'
"
                )
            })
            .collect();
        let dir = folder(&format!(
            "{imports}export const register = on => {{}}
"
        ));
        for i in 0..=MAX_FILES {
            write(
                dir.path(),
                &format!("hooks/f{i}.ts"),
                "export {}
",
            );
        }
        let a = analyze(dir.path());
        assert!(
            a.refusals.iter().any(|r| r.contains("more than 500 files")),
            "{:?}",
            a.refusals
        );
    }

    #[test]
    fn import_expression_and_a_path_outside_are_refused() {
        let dir = folder(
            "import x from '../../elsewhere'\nexport const register = on => { void import('./a') }\n",
        );
        let a = analyze(dir.path());
        assert!(
            a.refusals.iter().any(|r| r.contains("import()")),
            "{:?}",
            a.refusals
        );
        assert!(
            a.refusals.iter().any(|r| r.contains("outside")),
            "{:?}",
            a.refusals
        );
    }

    #[test]
    fn a_non_literal_state_ref_or_env_name_is_refused() {
        let dir = folder(
            "export const register = on => { on('tool.call', async ($, e, next) => { const k = e.tool; await $.state.get({ plugin: 'guard', key: k }); await $.env.get(k); return next(e) }) }\n",
        );
        let a = analyze(dir.path());
        assert!(
            a.refusals.iter().any(|r| r.contains("$.state.get")),
            "{:?}",
            a.refusals
        );
        assert!(
            a.refusals.iter().any(|r| r.contains("$.env.get")),
            "{:?}",
            a.refusals
        );
    }

    #[test]
    fn a_missing_import_is_refused() {
        let dir = folder("import { x } from './nope'\nexport const register = on => {}\n");
        let a = analyze(dir.path());
        assert!(
            a.refusals.iter().any(|r| r.contains("./nope")),
            "{:?}",
            a.refusals
        );
    }

    #[test]
    fn type_only_imports_are_not_resolved() {
        let dir = folder("import type { T } from '../types'\nexport const register = on => {}\n");
        let a = analyze(dir.path());
        assert!(a.refusals.is_empty(), "{:?}", a.refusals);
    }
}
