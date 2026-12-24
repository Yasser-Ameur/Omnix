//! One mod's QuickJS environment (`docs/omnix.md` 4.18): its own runtime
//! with a 64 MiB memory limit and an interrupt handler for the budget, the
//! prelude's globals, the module loader that resolves only `claude-code`,
//! `omnix` and files inside the mod folder, and the natives through which
//! the module's `$`, `next` and settled answers reach the engine.
//!
//! Natives never run engine logic: each pushes a `Work` item on this
//! thread's queue and returns, and the engine takes the queue once the
//! JavaScript it entered has returned. So no environment is ever entered
//! twice at once, and no mod code runs inside another's call.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use rquickjs::loader::{Loader, Resolver};
use rquickjs::{
    Array, Context, Ctx, Function, Module, Object, Persistent, Runtime, Value, prelude::Opt,
};

use super::loader::{self, Resolved};
use super::transpile::transpile;

/// The prelude every environment runs first.
const PRELUDE: &str = include_str!("js/prelude.js");
/// The module `claude-code` and `omnix` resolve to.
const SHIM: &str = include_str!("js/shim.js");
/// A runtime's memory limit.
pub const MEMORY_LIMIT: usize = 64 * 1024 * 1024;
/// The module names the shim and the test harness are loaded under.
const SHIM_NAME: &str = "omnix:shim";
/// The test harness `omnix mods test` gives `omnix/test`.
const HARNESS: &str = include_str!("js/harness.js");
const TEST_NAME: &str = "omnix:test";

/// A JavaScript function the engine keeps between entries.
pub type Kept = Persistent<Function<'static>>;
/// A JavaScript value the engine keeps between entries.
pub type KeptValue = Persistent<Value<'static>>;

/// What a native asked the engine for, taken once the entry returns.
pub enum Work {
    /// A call on `$`: `op` with its arguments as JSON, answered through the
    /// promise's `res` or `rej`.
    Op {
        env: u64,
        caller: Caller,
        op: String,
        args: String,
        res: Kept,
        rej: Kept,
    },
    /// `next(e)` from invocation `inv`.
    Next {
        env: u64,
        inv: u64,
        e: String,
        res: Kept,
        rej: Kept,
    },
    /// Invocation `inv` settled: `ok` with its answer as JSON (`None` for
    /// `undefined`), or failed with the thrown value described.
    Settled {
        inv: u64,
        ok: bool,
        payload: Option<String>,
    },
    /// A timer `$.clock.after` or `every` made.
    Timer {
        env: u64,
        id: u64,
        ms: f64,
        every: bool,
    },
    CancelTimer {
        env: u64,
        id: u64,
    },
    /// A `console` line.
    Log {
        env: u64,
        text: String,
    },
}

/// Who is running when a native is called: a hook invocation, or a timer or
/// handler of a mod (no invocation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caller {
    Inv(u64),
    Env(u64),
    None,
}

thread_local! {
    static QUEUE: RefCell<VecDeque<Work>> = const { RefCell::new(VecDeque::new()) };
    static CURRENT: Cell<Caller> = const { Cell::new(Caller::None) };
    static IDS: Cell<u64> = const { Cell::new(1) };
}

/// A fresh id, unique on this thread.
pub fn fresh_id() -> u64 {
    IDS.with(|c| {
        let id = c.get();
        c.set(id + 1);
        id
    })
}

/// The work natives pushed since the last take.
pub fn take_work() -> Option<Work> {
    QUEUE.with(|q| q.borrow_mut().pop_front())
}

/// Drops every queued item `keep` refuses (an environment being torn down
/// must not outlive its kept functions).
pub fn retain_work(mut keep: impl FnMut(&Work) -> bool) {
    QUEUE.with(|q| q.borrow_mut().retain(|w| keep(w)));
}

fn push(work: Work) {
    QUEUE.with(|q| q.borrow_mut().push_back(work));
}

/// Sets who runs for the natives called until the next set.
pub fn set_current(caller: Caller) {
    CURRENT.with(|c| c.set(caller));
}

fn current() -> Caller {
    CURRENT.with(Cell::get)
}

/// One mod's environment. Field order is drop order: every value kept from
/// the runtime goes before the context and the runtime themselves.
pub struct Env {
    pub id: u64,
    internal: Persistent<Object<'static>>,
    dollar: Option<Persistent<Object<'static>>>,
    exports: Option<Persistent<Object<'static>>>,
    ctx: Context,
    /// Kept alive until everything above is dropped.
    _rt: Runtime,
    /// When the code now running must stop; the interrupt handler reads it.
    deadline: Rc<Cell<Option<Instant>>>,
    /// Set by the interrupt handler when it stopped the code.
    tripped: Rc<Cell<bool>>,
    /// How long any one entry into the environment may run.
    budget: Duration,
}

/// A registration read back from `register(on, options)`.
pub struct Reg {
    pub pattern: String,
    pub matcher: KeptValue,
    pub hook: Kept,
    pub handler: Option<Kept>,
}

/// The loader of one mod: names are absolute file paths, plus the shim.
struct ModLoader {
    root: PathBuf,
    /// Whether `omnix/test` may load (`omnix mods test`).
    tests: bool,
}

impl Resolver for ModLoader {
    fn resolve<'js>(
        &mut self,
        _ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<rquickjs::loader::ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        let from = Path::new(base);
        match loader::resolve(&self.root, from, name) {
            Ok(Resolved::Shim) => Ok(SHIM_NAME.into()),
            Ok(Resolved::TestShim) if self.tests => Ok(TEST_NAME.into()),
            Ok(Resolved::TestShim) => Err(rquickjs::Error::new_resolving_message(
                base,
                name,
                "the test harness loads only under `omnix mods test`",
            )),
            Ok(Resolved::File(path)) => Ok(path.to_string_lossy().into_owned()),
            Err(reason) => Err(rquickjs::Error::new_resolving_message(base, name, reason)),
        }
    }
}

impl Loader for ModLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<rquickjs::loader::ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, rquickjs::module::Declared>> {
        if name == SHIM_NAME {
            return Module::declare(ctx.clone(), name, SHIM);
        }
        if name == TEST_NAME {
            return Module::declare(ctx.clone(), name, HARNESS);
        }
        let path = PathBuf::from(name);
        let source = std::fs::read_to_string(&path)
            .map_err(|e| rquickjs::Error::new_loading_message(name, e.to_string()))?;
        let js = module_source(&path, &source)
            .map_err(|e| rquickjs::Error::new_loading_message(name, e))?;
        Module::declare(ctx.clone(), name, js)
    }
}

/// A module file as QuickJS runs it: refused when it holds `import()`
/// (checked here as well as by `validate`, so no file the loader reaches
/// ever imports at run time), else transpiled.
fn module_source(path: &Path, source: &str) -> Result<String, String> {
    if super::validate::holds_import_expression(path, source) {
        return Err(format!(
            "{} holds import() (a module holding import() does not load)",
            path.display()
        ));
    }
    transpile(path, source)
}

/// What a mod's environment needs to start.
pub struct EnvSpec<'a> {
    pub root: &'a Path,
    pub module: &'a Path,
    /// How long any one entry into the environment may run: the module's
    /// top level, `register`, a matcher, a continuation.
    pub budget: Duration,
    /// Whether `omnix/test` may load (`omnix mods test`).
    pub tests: bool,
}

/// Runs `f` with `deadline` set `budget` ahead (`Env::guarded`, and the
/// prelude's run before the environment exists); the mods thread's
/// heartbeat beats on the way in and out, so a long load is never taken for
/// a wedged thread.
fn guard<R>(
    deadline: &Cell<Option<Instant>>,
    tripped: &Cell<bool>,
    budget: Duration,
    f: impl FnOnce() -> Result<R, String>,
) -> Result<R, String> {
    super::beat_now();
    tripped.set(false);
    deadline.set(Some(Instant::now() + budget));
    let out = f();
    deadline.set(None);
    super::beat_now();
    if tripped.replace(false) {
        return Err(format!("ran past {} ms", budget.as_millis()));
    }
    out
}

impl Env {
    /// A fresh runtime and context with the prelude run and the module
    /// evaluated; `Err` says why it did not load.
    pub fn start(spec: &EnvSpec) -> Result<Env, String> {
        let rt = Runtime::new().map_err(|e| format!("the runtime could not start: {e}"))?;
        rt.set_memory_limit(MEMORY_LIMIT);
        rt.set_max_stack_size(1024 * 1024);
        let deadline: Rc<Cell<Option<Instant>>> = Rc::default();
        let tripped: Rc<Cell<bool>> = Rc::default();
        {
            let deadline = deadline.clone();
            let tripped = tripped.clone();
            rt.set_interrupt_handler(Some(Box::new(move || {
                let over = deadline.get().is_some_and(|d| Instant::now() >= d);
                if over {
                    tripped.set(true);
                }
                over
            })));
        }
        rt.set_loader(
            ModLoader {
                root: spec.root.to_path_buf(),
                tests: spec.tests,
            },
            ModLoader {
                root: spec.root.to_path_buf(),
                tests: spec.tests,
            },
        );
        let ctx = Context::full(&rt).map_err(|e| format!("the context could not start: {e}"))?;
        let id = fresh_id();
        let internal = guard(&deadline, &tripped, spec.budget, || {
            ctx.with(|ctx| -> Result<_, String> {
                install_host(&ctx, id).map_err(|e| describe(&ctx, e))?;
                let internal: Object = ctx.eval(PRELUDE).map_err(|e| describe(&ctx, e))?;
                Ok(Persistent::save(&ctx, internal))
            })
        })?;
        let mut env = Env {
            id,
            internal,
            dollar: None,
            exports: None,
            ctx,
            _rt: rt,
            deadline,
            tripped,
            budget: spec.budget,
        };
        env.evaluate(spec.module)?;
        Ok(env)
    }

    /// Runs `f`, an entry into the environment outside any hook, under a
    /// fresh budget: past it the code is stopped and the answer is
    /// `ran past <budget> ms`.
    fn guarded<R>(&self, f: impl FnOnce() -> Result<R, String>) -> Result<R, String> {
        guard(&self.deadline, &self.tripped, self.budget, f)
    }

    /// Evaluates the module and keeps its namespace.
    fn evaluate(&mut self, module: &Path) -> Result<(), String> {
        let name = module.to_string_lossy().into_owned();
        let source = std::fs::read_to_string(module)
            .map_err(|e| format!("{} could not be read: {e}", module.display()))?;
        let js = module_source(module, &source)?;
        let exports = self.guarded(|| {
            self.ctx.with(|ctx| -> Result<_, String> {
                let declared = Module::declare(ctx.clone(), name.clone(), js)
                    .map_err(|e| describe(&ctx, e))?;
                let (module, promise) = declared.eval().map_err(|e| describe(&ctx, e))?;
                run_jobs(&ctx);
                if let Some(Err(e)) = promise.result::<Value>() {
                    return Err(describe(&ctx, e));
                }
                let ns = module.namespace().map_err(|e| describe(&ctx, e))?;
                Ok(Persistent::save(&ctx, ns))
            })
        })?;
        self.exports = Some(exports);
        Ok(())
    }

    /// Runs `register(on, options)` and reads the registrations back.
    pub fn register(&self, options: &serde_json::Value) -> Result<Vec<Reg>, String> {
        let exports = self.exports.clone().ok_or("the module did not evaluate")?;
        let options = options.to_string();
        self.guarded(|| {
            self.ctx.with(|ctx| -> Result<Vec<Reg>, String> {
                let internal = self
                    .internal
                    .clone()
                    .restore(&ctx)
                    .map_err(|e| e.to_string())?;
                let register: Function = internal.get("register").map_err(|e| e.to_string())?;
                let exports = exports.restore(&ctx).map_err(|e| e.to_string())?;
                let regs: Array = register
                    .call((exports, options))
                    .map_err(|e| describe(&ctx, e))?;
                run_jobs(&ctx);
                let mut out = Vec::new();
                for reg in regs.iter::<Object>() {
                    let reg = reg.map_err(|e| e.to_string())?;
                    let pattern: String = reg.get("pattern").map_err(|e| e.to_string())?;
                    let matcher: Value = reg.get("matcher").map_err(|e| e.to_string())?;
                    let hook: Function = reg.get("hook").map_err(|e| e.to_string())?;
                    let handler: Option<Function> =
                        reg.get("handler").map_err(|e| e.to_string())?;
                    out.push(Reg {
                        pattern,
                        matcher: Persistent::save(&ctx, matcher),
                        hook: Persistent::save(&ctx, hook),
                        handler: handler.map(|h| Persistent::save(&ctx, h)),
                    });
                }
                Ok(out)
            })
        })
    }

    /// Builds the frozen `$` this mod's hooks receive.
    pub fn build_dollar(&mut self, info: &serde_json::Value) -> Result<(), String> {
        let info = info.to_string();
        let dollar = self.guarded(|| {
            self.ctx.with(|ctx| -> Result<_, String> {
                let internal = self
                    .internal
                    .clone()
                    .restore(&ctx)
                    .map_err(|e| e.to_string())?;
                let make: Function = internal.get("makeDollar").map_err(|e| e.to_string())?;
                let dollar: Object = make.call((info,)).map_err(|e| describe(&ctx, e))?;
                Ok(Persistent::save(&ctx, dollar))
            })
        })?;
        self.dollar = Some(dollar);
        Ok(())
    }

    /// Whether `matcher` takes `e` (a JSON object); `Err` when matching ran
    /// past the budget (a getter that loops). A matcher that throws takes
    /// nothing.
    pub fn matches(&self, matcher: &KeptValue, e: &str) -> Result<bool, String> {
        self.guarded(|| {
            Ok(self.ctx.with(|ctx| {
                let run = || -> rquickjs::Result<bool> {
                    let internal = self.internal.clone().restore(&ctx)?;
                    let matches: Function = internal.get("matches")?;
                    let m = matcher.clone().restore(&ctx)?;
                    matches.call((m, e))
                };
                run().unwrap_or(false)
            }))
        })
    }

    /// Runs the test file `path` against this mod's `register`
    /// (`omnix mods test`): the harness's results as JSON, `[{name, ok,
    /// message?}]`. The whole file gets `limit`.
    pub fn run_tests(&self, name: &str, path: &Path, limit: Duration) -> Result<String, String> {
        let exports = self.exports.clone().ok_or("the module did not evaluate")?;
        let source = std::fs::read_to_string(path)
            .map_err(|e| format!("{} could not be read: {e}", path.display()))?;
        let js = module_source(path, &source)?;
        let module_name = path.to_string_lossy().into_owned();
        self.tripped.set(false);
        self.deadline.set(Some(Instant::now() + limit));
        let out = self.ctx.with(|ctx| -> Result<String, String> {
            let exports = exports.restore(&ctx).map_err(|e| e.to_string())?;
            let register: Function = exports.get("register").map_err(|e| describe(&ctx, e))?;
            let test = Object::new(ctx.clone()).map_err(|e| e.to_string())?;
            test.set("register", register).map_err(|e| e.to_string())?;
            test.set("name", name).map_err(|e| e.to_string())?;
            test.set(
                "root",
                path.parent().map(|p| p.to_string_lossy().into_owned()),
            )
            .map_err(|e| e.to_string())?;
            ctx.globals()
                .set("__omnix_test", test.clone())
                .map_err(|e| e.to_string())?;
            let declared =
                Module::declare(ctx.clone(), module_name, js).map_err(|e| describe(&ctx, e))?;
            let (_, promise) = declared.eval().map_err(|e| describe(&ctx, e))?;
            run_jobs(&ctx);
            if let Some(Err(e)) = promise.result::<Value>() {
                return Err(describe(&ctx, e));
            }
            let run: Function = test
                .get("run")
                .map_err(|_| "the test file never imported omnix/test".to_string())?;
            let results: rquickjs::Promise = run.call(()).map_err(|e| describe(&ctx, e))?;
            loop {
                match results.finish::<String>() {
                    Ok(text) => return Ok(text),
                    Err(rquickjs::Error::WouldBlock) => {
                        return Err("a test awaits a promise nothing settles".into());
                    }
                    // A job on the way threw: drop its exception, as
                    // `run_jobs` does, and go on to the harness's answer.
                    Err(_) if results.state() == rquickjs::promise::PromiseState::Pending => {
                        ctx.catch();
                    }
                    Err(e) => return Err(describe(&ctx, e)),
                }
            }
        });
        self.deadline.set(None);
        if self.tripped.replace(false) {
            return Err(format!("ran past {} ms", limit.as_millis()));
        }
        out
    }

    /// The budget of one entry.
    pub fn budget(&self) -> Duration {
        self.budget
    }

    /// Enters the environment as `caller` until `deadline`, runs `f`, then
    /// every job its promises queued. `Err` holds what an uncaught exception
    /// said; `tripped` tells whether the deadline stopped the code. Every
    /// entry has one: no mod code runs unbounded.
    pub fn enter<R>(
        &self,
        caller: Caller,
        deadline: Instant,
        f: impl for<'js> FnOnce(&Ctx<'js>, &Object<'js>) -> rquickjs::Result<R>,
    ) -> Entered<R> {
        super::beat_now();
        self.tripped.set(false);
        self.deadline.set(Some(deadline));
        set_current(caller);
        let started = Instant::now();
        let result = self.ctx.with(|ctx| {
            let run = || -> rquickjs::Result<R> {
                let internal = self.internal.clone().restore(&ctx)?;
                f(&ctx, &internal)
            };
            let out = run().map_err(|e| describe(&ctx, e));
            run_jobs(&ctx);
            out
        });
        set_current(Caller::None);
        self.deadline.set(None);
        super::beat_now();
        Entered {
            result,
            elapsed: started.elapsed(),
            tripped: self.tripped.replace(false),
        }
    }

    /// The `$` object, when built.
    pub fn dollar(&self) -> Option<&Persistent<Object<'static>>> {
        self.dollar.as_ref()
    }
}

/// Runs every queued job. A drain stops at a job that throws, so it drains
/// again: that exception is dropped and the jobs behind it still run.
fn run_jobs(ctx: &Ctx) {
    while ctx.drain_jobs().is_err() {}
}

/// What one entry into an environment came to.
pub struct Entered<R> {
    pub result: Result<R, String>,
    pub elapsed: std::time::Duration,
    pub tripped: bool,
}

/// The pending exception (or the error itself) as one line of text.
pub fn describe(ctx: &Ctx, error: rquickjs::Error) -> String {
    if error.is_exception() {
        let value = ctx.catch();
        if let Some(obj) = value.as_object() {
            let message: Option<String> = obj.get("message").ok();
            let name: Option<String> = obj.get("name").ok();
            if let Some(message) = message {
                return match name {
                    Some(name) if !name.is_empty() => format!("{name}: {message}"),
                    _ => message,
                };
            }
        }
        if let Some(s) = value.as_string() {
            return s.to_string().unwrap_or_default();
        }
        return format!("{value:?}");
    }
    error.to_string()
}

/// The natives the prelude takes from `globalThis.__omnix_host`.
fn install_host(ctx: &Ctx, env: u64) -> rquickjs::Result<()> {
    let host = Object::new(ctx.clone())?;
    host.set("call", Function::new(ctx.clone(), call_native(env))?)?;
    host.set("next", Function::new(ctx.clone(), next_native(env))?)?;
    host.set(
        "settle",
        Function::new(
            ctx.clone(),
            move |inv: f64, ok: bool, payload: Opt<Value>| {
                push(Work::Settled {
                    inv: inv as u64,
                    ok,
                    payload: payload.0.as_ref().and_then(text),
                });
            },
        )?,
    )?;
    host.set(
        "log",
        Function::new(ctx.clone(), move |level: String, text: String| {
            let text = if level == "log" || level == "info" {
                text
            } else {
                format!("{level}: {text}")
            };
            push(Work::Log { env, text });
        })?,
    )?;
    host.set(
        "sync",
        Function::new(ctx.clone(), move |op: String, args: String| -> String {
            let args: serde_json::Value = serde_json::from_str(&args).unwrap_or_default();
            match op.as_str() {
                "pattern" => {
                    let pattern = args[0].as_str().unwrap_or_default();
                    let event = args[1].as_str().unwrap_or_default();
                    super::events::pattern_matches(pattern, event).to_string()
                }
                "clock.after" | "clock.every" => {
                    let id = fresh_id();
                    push(Work::Timer {
                        env,
                        id,
                        ms: args[0].as_f64().unwrap_or(0.0),
                        every: op == "clock.every",
                    });
                    id.to_string()
                }
                "clock.cancel" => {
                    push(Work::CancelTimer {
                        env,
                        id: args[0].as_u64().unwrap_or(0),
                    });
                    String::new()
                }
                _ => String::new(),
            }
        })?,
    )?;
    ctx.globals().set("__omnix_host", host)?;
    Ok(())
}

/// A JavaScript string's text; `None` for anything else (`undefined`).
fn text(value: &Value) -> Option<String> {
    value.as_string().and_then(|s| s.to_string().ok())
}

/// `host.call(op, args, res, rej)`: a call on `$`.
fn call_native<'js>(
    env: u64,
) -> impl Fn(Ctx<'js>, String, String, Function<'js>, Function<'js>) + 'js {
    move |ctx, op, args, res, rej| {
        push(Work::Op {
            env,
            caller: current(),
            op,
            args,
            res: Persistent::save(&ctx, res),
            rej: Persistent::save(&ctx, rej),
        });
    }
}

/// `host.next(inv, e, res, rej)`: a hook's `next(e)`.
fn next_native<'js>(
    env: u64,
) -> impl Fn(Ctx<'js>, f64, String, Function<'js>, Function<'js>) + 'js {
    move |ctx, inv, e, res, rej| {
        push(Work::Next {
            env,
            inv: inv as u64,
            e,
            res: Persistent::save(&ctx, res),
            rej: Persistent::save(&ctx, rej),
        });
    }
}

/// Text of a JSON value as a JavaScript value in `ctx`.
pub fn json_value<'js>(ctx: &Ctx<'js>, json: &str) -> rquickjs::Result<Value<'js>> {
    ctx.json_parse(json.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_loader_itself_refuses_a_file_holding_import() {
        let path = Path::new("hooks/lib.ts");
        let err = module_source(
            path,
            "export const f = () => import('./x')
",
        )
        .unwrap_err();
        assert!(err.contains("holds import()"), "{err}");
        assert!(
            module_source(
                path,
                "export const f = 1
"
            )
            .is_ok()
        );
    }
}
