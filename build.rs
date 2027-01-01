use std::{env, path::PathBuf, process::Command};

fn main() {
    for file in std::fs::read_dir("core").unwrap().flatten() {
        let path = file.path();
        if path.extension().is_some_and(|ext| ext == "blood") {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
    println!("cargo:rerun-if-env-changed=BLOOD_DIR");
    println!("cargo:rerun-if-env-changed=BLOOD_CC");
    let root = env::var_os("BLOOD_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env::var_os("HOME").unwrap()).join(".blood/toolchains/v0.0.30")
        })
        .canonicalize()
        .expect("Install Blood v0.0.30 or set BLOOD_DIR to its directory");
    let path = env::join_paths(
        std::iter::once(root.clone()).chain(env::split_paths(&env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let compiler = || {
        let mut cmd = Command::new(root.join("blood"));
        cmd.current_dir("core")
            .env("BLOOD_TOOLCHAIN", "local")
            .env("PATH", &path);
        cmd
    };
    let version = compiler().arg("--version").output().unwrap();
    assert!(version.status.success(), "Cannot query Blood version");
    let version = String::from_utf8_lossy(&version.stdout);
    let expected = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "blood 0.0.30 (#76630ce8,"
    } else {
        "blood 0.0.30 ("
    };
    assert!(
        version.starts_with(expected),
        "Expected {expected}, got {version}"
    );
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let profile = if env::var("PROFILE").unwrap() == "release" {
        "--release"
    } else {
        "--dev"
    };
    assert!(
        compiler()
            .args(["build", "whatsapp", "--emit", "staticlib", profile, "-o"])
            .arg(out.join("libwhatsapp.a"))
            .status()
            .unwrap()
            .success(),
        "Blood build failed"
    );
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=whatsapp");
}
