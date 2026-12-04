//! Records the commit the binary was built from, so `omnix --version`,
//! `GET /health` and the desktop footer can name it: a bug report that says
//! "0.2.0" alone cannot be matched to a tree.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use flate2::Compression;
use flate2::write::GzEncoder;

fn main() {
    let sha = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=OMNIX_GIT_SHA={sha}");
    // A new commit moves HEAD; a checkout moves the branch it points at.
    println!("cargo:rerun-if-changed=../../.git/HEAD");
    println!("cargo:rerun-if-changed=../../.git/refs/heads");
    embed_desktop_page();
    embed_desktop_doc();
}

/// The phone's page is the desktop's own page, so
/// the remote listener (`src/remote.rs`) serves `apps/omnix-desktop/ui` as
/// the binary was built with it. Writes `$OUT_DIR/ui_files.rs`, a table of
/// `(path, gzipped, bytes)` for `index.html`, `style.css`, `fonts.css` and
/// every file under `css/`, `js/` and `fonts/` (the test pages and the
/// README stay out). Every file but a font is embedded gzipped,
/// a third of its size, since the page is most of what the sidecar carries
/// that is not code; a woff2 is compressed already.
fn embed_desktop_page() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let ui = manifest.join("../omnix-desktop/ui");
    println!("cargo:rerun-if-changed={}", ui.display());
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for top in ["index.html", "style.css", "fonts.css"] {
        files.push((top.to_string(), ui.join(top)));
    }
    for dir in ["css", "js", "fonts"] {
        let mut names: Vec<_> = std::fs::read_dir(ui.join(dir))
            .map(|it| it.filter_map(|e| e.ok()).map(|e| e.path()).collect())
            .unwrap_or_default();
        names.sort();
        for path in names.into_iter().filter(|p| p.is_file()) {
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            files.push((format!("{dir}/{name}"), path));
        }
    }
    let mut out = String::from("pub static UI_FILES: &[(&str, bool, &[u8])] = &[\n");
    for (name, path) in files.iter().filter(|(_, p)| p.is_file()) {
        let gzipped = !name.ends_with(".woff2");
        let embedded = if gzipped {
            gzip_into(path, &out_dir.join("ui").join(format!("{name}.gz")))
        } else {
            path.clone()
        };
        out.push_str(&format!(
            "    ({name:?}, {gzipped}, include_bytes!({:?})),\n",
            embedded.display().to_string()
        ));
    }
    out.push_str("];\n");
    std::fs::write(out_dir.join("ui_files.rs"), out).unwrap();
}

/// `GET /docs` answers the desktop's own doc, embedded gzipped
/// as `$OUT_DIR/omnix-desktop.md.gz` (`src/desk.rs`).
fn embed_desktop_doc() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let doc = manifest.join("../../docs/omnix-desktop.md");
    println!("cargo:rerun-if-changed={}", doc.display());
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    gzip_into(&doc, &out_dir.join("omnix-desktop.md.gz"));
}

/// Writes `src` gzipped at the best level to `dest` and returns `dest`. The
/// header carries no name and a zero mtime, so a rebuild writes the same
/// bytes.
fn gzip_into(src: &Path, dest: &Path) -> PathBuf {
    let bytes = std::fs::read(src).unwrap();
    let mut gz = GzEncoder::new(Vec::new(), Compression::best());
    gz.write_all(&bytes).unwrap();
    std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
    std::fs::write(dest, gz.finish().unwrap()).unwrap();
    dest.to_path_buf()
}
