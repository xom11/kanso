use std::env;

fn main() {
    println!("cargo:rerun-if-env-changed=KANSO_GIT_REV");
    println!("cargo:rerun-if-env-changed=KANSO_LINK_EGL_WAYLAND");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux")
        && env::var("KANSO_LINK_EGL_WAYLAND").as_deref() == Ok("1")
    {
        // Ensure libEGL and libwayland-client remain linked for dlopen() discovery without wrapping LD_LIBRARY_PATH.
        for flag in [
            "-Wl,--push-state,--no-as-needed",
            "-lEGL",
            "-lwayland-client",
            "-Wl,--pop-state",
        ] {
            println!("cargo:rustc-link-arg={flag}");
        }
    }

    let pkg_version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_string());
    let version_string = match env::var("KANSO_GIT_REV") {
        Ok(rev) if !rev.trim().is_empty() => format!("{pkg_version} ({})", rev.trim()),
        _ => pkg_version,
    };

    println!("cargo:rustc-env=KANSO_VERSION_STRING={version_string}");
}
