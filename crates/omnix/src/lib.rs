//! Omnix's agent loop as a library. One message model (`model`), three
//! wire formats (`providers`), a capability router with cooldown (`router`),
//! a price table (`prices`), two schema normalisers (`schema`), the tool
//! loop (`run`, `tools`) and a run log (`log`). The `omnix` binary
//! (`apps/omnix`) is built over it, and so is a plugin in its own
//! repository (`plugin`).

pub mod comfyui;
// The context budget and its compaction (`docs/omnix.md` 1b, 4.7): the
// loop's own token estimate and threshold math, Anthropic's two betas live
// in `providers::anthropic` instead since they are wire shape, and Omnix's
// own summariser for OpenAI and local, used the same way by `run.rs`.
pub mod compact;
// A Claude Code repository's own instructions, settings, permissions, hooks
// and skills, read the same way so it drives Omnix unchanged (`docs/omnix.md`
// 4.15).
pub mod conventions;
pub mod dictation;
pub mod lineage;
pub mod log;
pub mod mascot;
pub mod mcp_client;
pub mod model;
// Claude Code's function hook modules ("mods", `docs/omnix.md` 4.18): a
// folder's TypeScript module run on an embedded QuickJS, its hooks a chain
// in front of the settings hooks, its UI a tree the clients draw.
#[cfg(feature = "mods")]
pub mod mods;
// The seam a plugin package implements, in this repository or another
// (`docs/omnix.md` "Plugins"); `apps/omnix` hosts it.
pub mod plugin;
pub mod prices;
pub mod process;
pub mod providers;
pub mod replay;
pub mod router;
pub mod schema;
// Oversized tool output written whole to the run folder.
pub mod spill;

// The loop and its five own tools (`docs/omnix.md` 4.4, 4.5): `run` drives a
// `Router` and a `ToolHandler` to completion, park or stuck; `tools` is the
// one `ToolHandler` this crate ships, `LocalTools` over a root directory.
pub mod run;
pub mod tools;
pub mod truncate;
