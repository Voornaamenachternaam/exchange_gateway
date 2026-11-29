// Embeds the build's git commit in the binary for `/health/smoke`
// (AUDIT.md §25). Docker builds pass `GATEWAY_GIT_SHA` because `.git` is
// excluded from the build context; local builds fall back to `git`.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=GATEWAY_GIT_SHA");
    let sha = std::env::var("GATEWAY_GIT_SHA")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::process::Command::new("git")
                .args(["rev-parse", "--short=12", "HEAD"])
                .output()
                .ok()
                .filter(|out| out.status.success())
                .and_then(|out| String::from_utf8(out.stdout).ok())
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        })
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=GATEWAY_GIT_SHA={sha}");
}
