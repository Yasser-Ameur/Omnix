//! The declarations Omnix writes beside every loaded mod (`docs/omnix.md`
//! 4.18), so `tsc -p <mod>` type checks it with no step of its own:
//! `.claude-plugin/types/claude-code/index.d.ts` (this cut's API, so a
//! Claude Code mod's `claude-code` imports check), `.../omnix/index.d.ts`
//! (the alias), the mod's own `types` contract as `.../<mod>/index.d.ts`,
//! `.../tsconfig.json`, and a `tsconfig.json` extending it when the mod has
//! none. The watcher never reads `.claude-plugin/types`, so writing them
//! starts no reload.

use std::path::Path;

use super::loader::{Manifest, TYPES_DIR};

/// The API of this cut, one hand written file.
pub const API: &str = include_str!("types/omnix.d.ts");

/// `omnix`, the alias of `claude-code`.
const ALIAS: &str = "// `omnix` is `claude-code` (docs/omnix.md 4.18).\ndeclare module 'omnix' {\n  export * from 'claude-code';\n}\n";

/// The compiler options a mod type checks under.
const TSCONFIG: &str = r#"{
  "compilerOptions": {
    "target": "es2023",
    "lib": ["es2023"],
    "types": [],
    "module": "esnext",
    "moduleResolution": "bundler",
    "strict": true,
    "noUncheckedIndexedAccess": true,
    "noEmit": true,
    "jsx": "react",
    "jsxFactory": "h",
    "jsxFragmentFactory": "h.Fragment",
    "skipLibCheck": true
  },
  "include": ["./**/*.d.ts", "../../hooks", "../../types", "../../tests", "../../**/*.test.ts", "../../**/*.test.tsx"]
}
"#;

/// The tsconfig a mod with none gets.
const MOD_TSCONFIG: &str = "{\n  \"extends\": \"./.claude-plugin/types/tsconfig.json\"\n}\n";

/// Whether `path` may be written for the mod at `root`: it lands inside
/// the mod (`loader::landed_inside`) and no link stands on the way from
/// `root`, the file itself included, so a cloned mod cannot have the write
/// go through a link it planted.
fn writable(root: &Path, path: &Path) -> bool {
    if super::loader::landed_inside(root, path).is_none() {
        return false;
    }
    let mut at = path.to_path_buf();
    while at.starts_with(root) && at != root {
        if std::fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink()) {
            return false;
        }
        if !at.pop() {
            break;
        }
    }
    true
}

/// Writes the declarations into the mod at `root`; a write that fails, or
/// a target that is not `writable`, is left (the mod still loads).
pub fn write(root: &Path, manifest: &Manifest) {
    let dir = root.join(TYPES_DIR);
    let mut files: Vec<(std::path::PathBuf, String)> = vec![
        (dir.join("claude-code").join("index.d.ts"), API.to_string()),
        (dir.join("omnix").join("index.d.ts"), ALIAS.to_string()),
        (dir.join("tsconfig.json"), TSCONFIG.to_string()),
    ];
    if let Some(own) = &manifest.types
        && let Ok(text) = std::fs::read_to_string(root.join(own))
    {
        files.push((dir.join(&manifest.name).join("index.d.ts"), text));
    }
    if std::fs::symlink_metadata(root.join("tsconfig.json")).is_err() {
        files.push((root.join("tsconfig.json"), MOD_TSCONFIG.to_string()));
    }
    for (path, text) in files {
        if !writable(root, &path) {
            continue;
        }
        if std::fs::read_to_string(&path).is_ok_and(|now| now == text) {
            continue;
        }
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&path, text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_load_writes_the_api_its_alias_the_mods_contract_and_a_tsconfig() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("types")).unwrap();
        std::fs::write(dir.path().join("types/index.d.ts"), "export type Call = {}").unwrap();
        let manifest = Manifest {
            name: "guard".into(),
            types: Some("./types/index.d.ts".into()),
            ..Manifest::default()
        };
        write(dir.path(), &manifest);
        let types = dir.path().join(TYPES_DIR);
        assert!(
            std::fs::read_to_string(types.join("claude-code/index.d.ts"))
                .unwrap()
                .contains("declare module 'claude-code'")
        );
        assert!(
            std::fs::read_to_string(types.join("omnix/index.d.ts"))
                .unwrap()
                .contains("export * from 'claude-code'")
        );
        assert_eq!(
            std::fs::read_to_string(types.join("guard/index.d.ts")).unwrap(),
            "export type Call = {}"
        );
        assert!(
            std::fs::read_to_string(dir.path().join("tsconfig.json"))
                .unwrap()
                .contains("\"extends\": \"./.claude-plugin/types/tsconfig.json\"")
        );
        // A mod's own tsconfig is never replaced.
        std::fs::write(dir.path().join("tsconfig.json"), "{}").unwrap();
        write(dir.path(), &manifest);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("tsconfig.json")).unwrap(),
            "{}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn nothing_is_written_through_a_link_or_outside_the_mod() {
        // A cloned mod whose types folder, or a dangling root tsconfig, is a
        // link (test temp dirs only).
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".claude-plugin")).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), dir.path().join(TYPES_DIR)).unwrap();
        std::os::unix::fs::symlink(
            elsewhere.path().join("planted.json"),
            dir.path().join("tsconfig.json"),
        )
        .unwrap();
        write(dir.path(), &Manifest::default());
        let written: Vec<_> = std::fs::read_dir(elsewhere.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert!(written.is_empty(), "{written:?}");
    }
}
