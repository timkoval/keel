//! Embed every `plugin/skills/<name>/SKILL.md`. The Rust sources do not name them.

use std::env;
use std::fs;
use std::io::Write;
use std::path::Path;

fn main() {
    let manifest = Path::new(&env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
        .join("plugin/skills");
    println!("cargo:rerun-if-changed={}", manifest.display());
    let mut names = Vec::new();
    if manifest.is_dir() {
        let entries = fs::read_dir(&manifest).unwrap_or_else(|err| {
            panic!("read {}: {err}", manifest.display());
        });
        for entry in entries {
            let entry = entry.unwrap_or_else(|err| panic!("read skill dir: {err}"));
            let skill = entry.path().join("SKILL.md");
            if !skill.is_file() {
                continue;
            }
            println!("cargo:rerun-if-changed={}", skill.display());
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !skill_name_ok(&name) {
                panic!("skill directory {name:?} is not a name");
            }
            names.push((name.into_owned(), skill));
        }
    }
    names.sort();
    let out_dir = env::var("OUT_DIR").expect("OUT_DIR");
    let dest = Path::new(&out_dir).join("bundled_skills.rs");
    let mut file =
        fs::File::create(&dest).unwrap_or_else(|err| panic!("write bundled skills: {err}"));
    writeln!(file, "pub(crate) static BUNDLED: &[(&str, &str)] = &[").unwrap();
    for (name, path) in names {
        writeln!(
            file,
            "    ({name:?}, include_str!({path:?})),",
            name = name,
            path = path.display().to_string()
        )
        .unwrap();
    }
    writeln!(file, "];").unwrap();
}

fn skill_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}
