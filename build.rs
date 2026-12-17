//! Embed every `plugin/skills/<name>/SKILL.md` and stamp the git SHA.

use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    embed_skills();
    embed_git_sha();
}

fn embed_skills() {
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

fn git(manifest: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .current_dir(manifest)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout)
        .ok()
        .map(|text| text.trim().to_string())
}

fn embed_git_sha() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let sha = git(&manifest, &["rev-parse", "--short=12", "HEAD"])
        .filter(|text| !text.is_empty());
    for path in git_watch_paths(&manifest) {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    match sha {
        Some(sha) => println!("cargo:rustc-env=KEEL_GIT_SHA={sha}"),
        None => println!("cargo:rustc-env=KEEL_GIT_SHA="),
    }
}

fn git_watch_paths(manifest: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let Some(git_dir) = git(manifest, &["rev-parse", "--git-dir"]) else {
        return paths;
    };
    let git_dir = absolute(manifest, Path::new(&git_dir));
    push_existing(&mut paths, git_dir.join("HEAD"));
    if let Some(common) = git(manifest, &["rev-parse", "--git-common-dir"]) {
        let common = absolute(manifest, Path::new(&common));
        push_existing(&mut paths, common.join("packed-refs"));
        if let Some(reference) = git(manifest, &["symbolic-ref", "-q", "HEAD"]) {
            let ref_path = PathBuf::from(reference);
            if !ref_path.is_absolute() {
                push_existing(&mut paths, git_dir.join(&ref_path));
                push_existing(&mut paths, common.join(&ref_path));
            }
        }
    }
    paths
}

fn absolute(manifest: &Path, path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        manifest.join(path)
    };
    fs::canonicalize(&joined).unwrap_or(joined)
}

fn push_existing(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if path.exists() && !paths.contains(&path) {
        paths.push(path);
    }
}
