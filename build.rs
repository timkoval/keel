fn main() {
    let sha = std::process::Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
        .ok()
        .and_then(|out| out.status.success().then_some(out.stdout))
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=.git/index");
    println!("cargo:rerun-if-changed=build.rs");
    match sha {
        Some(sha) => println!("cargo:rustc-env=KEEL_GIT_SHA={sha}"),
        None => println!("cargo:rustc-env=KEEL_GIT_SHA="),
    }
}
