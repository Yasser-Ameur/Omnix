//! A mod file's TypeScript and JSX to one ES module, in process (oxc).
//!
//! Types are stripped, JSX is the classic runtime with `h` as the factory
//! and `h.Fragment` as the fragment (Claude Code's `@jsx h`, which its
//! engine prepends; a module carries no pragma of its own), and the output
//! stays an ES module: no bundling, every `import` kept for the loader.

use std::path::Path;

use oxc_allocator::Allocator;
use oxc_codegen::Codegen;
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_span::SourceType;
use oxc_transformer::{JsxOptions, JsxRuntime, TransformOptions, Transformer, TypeScriptOptions};

/// The suffixes a mod's module and every file it imports may carry.
pub const SUFFIXES: [&str; 5] = ["ts", "tsx", "js", "mjs", "jsx"];

/// Turns `source`, read from `path` (whose suffix picks TypeScript, JSX or
/// plain JavaScript), into ES module text QuickJS runs. The error is the
/// first diagnostic oxc raised.
pub fn transpile(path: &Path, source: &str) -> Result<String, String> {
    let suffix = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    if !SUFFIXES.contains(&suffix) {
        return Err(format!(
            "{} is not a module file (.ts, .tsx, .js, .mjs or .jsx)",
            path.display()
        ));
    }
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .with_module(true);
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if let Some(error) = parsed.diagnostics.errors().next() {
        return Err(error.to_string());
    }
    let mut program = parsed.program;
    let semantic = SemanticBuilder::new().build(&program);
    if let Some(error) = semantic.diagnostics.errors().next() {
        return Err(error.to_string());
    }
    let scoping = semantic.semantic.into_scoping();
    let options = TransformOptions {
        jsx: JsxOptions {
            runtime: JsxRuntime::Classic,
            pragma: Some("h".into()),
            pragma_frag: Some("h.Fragment".into()),
            ..JsxOptions::default()
        },
        typescript: TypeScriptOptions {
            jsx_pragma: "h".into(),
            jsx_pragma_frag: "h.Fragment".into(),
            ..TypeScriptOptions::default()
        },
        ..TransformOptions::default()
    };
    let done =
        Transformer::new(&allocator, path, &options).build_with_scoping(scoping, &mut program);
    if let Some(error) = done.diagnostics.errors().next() {
        return Err(error.to_string());
    }
    Ok(Codegen::new().build(&program).code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_go_and_jsx_calls_h() {
        let out = transpile(
            Path::new("a.tsx"),
            "import { atom } from 'claude-code';\nconst n: number = atom(1);\nexport const t = () => <Box gap={n}><Text>hi</Text></Box>;\nexport const f = () => <><Text/></>;\n",
        )
        .unwrap();
        assert!(!out.contains(": number"), "{out}");
        assert!(out.contains("h(Box"), "{out}");
        assert!(out.contains("h.Fragment"), "{out}");
        assert!(out.contains("from \"claude-code\""), "{out}");
    }

    #[test]
    fn a_syntax_error_names_itself() {
        let err = transpile(Path::new("a.ts"), "export const = ;").unwrap_err();
        assert!(!err.is_empty());
    }

    #[test]
    fn another_suffix_is_refused() {
        assert!(transpile(Path::new("a.cjs"), "x").is_err());
    }
}
