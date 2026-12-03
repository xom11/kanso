use std::env;

fn main() {
    println!("cargo:rerun-if-env-changed=KANSO_GIT_REV");

    let pkg_version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_string());
    let version_string = match env::var("KANSO_GIT_REV") {
        Ok(rev) if !rev.trim().is_empty() => format!("{pkg_version} ({})", rev.trim()),
        _ => pkg_version,
    };

    println!("cargo:rustc-env=KANSO_VERSION_STRING={version_string}");
}
