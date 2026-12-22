#![allow(clippy::print_stdout, reason = "cargo reads build-script directives from stdout")]

fn main() {
    println!("cargo:rerun-if-env-changed=ANVIL_BUILD_SHA");
    let target = std::env::var("TARGET").unwrap_or_default();
    println!("cargo:rustc-env=ANVIL_TARGET={target}");
    let sha = std::env::var("ANVIL_BUILD_SHA").unwrap_or_default();
    let sha = sha.trim();
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let short = sha.get(..7).unwrap_or(sha);
    let long = if short.is_empty() {
        format!("{version} (dev)")
    } else {
        format!("{version} ({short})")
    };
    println!("cargo:rustc-env=ANVIL_VERSION={long}");
    println!("cargo:rustc-env=ANVIL_BUILD_SHA7={short}");
}
