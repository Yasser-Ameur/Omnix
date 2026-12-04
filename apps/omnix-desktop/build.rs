//! Standard Tauri build script, plus one extra step: copying the pet's
//! sliced strips (`assets/pet/strips`, the repo's one copy) into `ui/pet/`
//! so the mascot overlay panel can load them the
//! same way any other page asset loads, with no runtime filesystem reach
//! outside the bundle. `frontendDist` is `ui`, so anything under it ships;
//! the strips are copied, not symlinked, since a symlink does not survive a
//! Windows zip or installer.

use std::fs;
use std::path::Path;

fn main() {
    tauri_build::build();
    copy_pet_strips();
}

fn copy_pet_strips() {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets this");
    let src_root = Path::new(&manifest_dir).join("../../assets/pet/strips");
    let dst_root = Path::new(&manifest_dir).join("ui/pet");

    println!("cargo:rerun-if-changed={}", src_root.display());

    if !src_root.is_dir() {
        // A shallow checkout (no assets/pet) still builds; the overlay
        // falls back to the glyph placeholder at runtime (thread-header.js
        // and overlay.js both treat a missing strip as "no sprite yet").
        return;
    }

    for skin in ["rail", "rail-hat", "rail-scarf"] {
        let src_dir = src_root.join(skin);
        let dst_dir = dst_root.join(skin);
        if !src_dir.is_dir() {
            continue;
        }
        fs::create_dir_all(&dst_dir).expect("ui/pet is writable at build time");
        for entry in fs::read_dir(&src_dir).expect("strips dir reads") {
            let entry = entry.expect("dir entry reads");
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("png") {
                continue;
            }
            let dst_file = dst_dir.join(path.file_name().expect("a file has a name"));
            fs::copy(&path, &dst_file).expect("copying one strip file");
        }
    }
}
