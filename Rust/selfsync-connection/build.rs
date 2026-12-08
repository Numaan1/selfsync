// Build stamp: git commit hash + build time, baked into the binary at compile
// time via cargo:rustc-env so it can't be stale.
fn main() {
    let commit = option_env!("GIT_COMMIT_HASH").unwrap_or("unknown");
    let build_time = option_env!("BUILD_TIMESTAMP").unwrap_or("unknown");
    println!("cargo:rustc-env=SELFSYNC_BUILD_ID={commit} {build_time}");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=GIT_COMMIT_HASH");
    println!("cargo:rerun-if-env-changed=BUILD_TIMESTAMP");
}
