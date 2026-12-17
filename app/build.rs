// app/build.rs
//
// Compile-time frontend build. Runs before the crate compiles so that
// rust-embed (frontend_assets.rs) has a fresh ui/dist to embed in release
// builds. Ported from vendor/velora/app/build.rs minus the WASM parts.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let manifest_dir = manifest_dir();
    let ui_dir = manifest_dir.join("ui");

    // Register the skip flag as a rerun trigger BEFORE the early return so
    // flipping it always re-runs this script and is honored deterministically.
    println!("cargo::rerun-if-env-changed=APP_SKIP_FRONTEND_BUILD");

    // Emitted before the skip early-return so APP_SKIP_FRONTEND_BUILD=1
    // builds (Docker) still get the compile-time client version.
    emit_kanidm_client_version(&manifest_dir);

    // Before the skip early-return too: test builds need it either way.
    write_proxy_test_modules(&manifest_dir);

    // Always ensure ui/dist exists so the rust-embed derive in
    // frontend_assets.rs compiles - even when the build is skipped
    // (APP_SKIP_FRONTEND_BUILD=1) or bun is unavailable. An empty dist
    // yields an empty asset set; the embedded-mode sanity check in
    // frontend::start() catches a missing index.html at runtime with a
    // clear message.
    ensure_ui_dist_exists(&ui_dir);

    if skip_frontend_build() {
        return;
    }

    build_frontend(&manifest_dir, &ui_dir);
}

fn manifest_dir() -> PathBuf {
    PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set"))
}

fn ensure_ui_dist_exists(ui_dir: &Path) {
    std::fs::create_dir_all(ui_dir.join("dist"))
        .unwrap_or_else(|e| panic!("failed to create ui/dist: {e}"));
}

/// Write `$OUT_DIR/proxy_test_modules.rs`: one gated `mod <name>_integration;`
/// per `tests/proxy_<name>/` directory that holds a `mod.rs`, sorted by name.
/// src/proxy/mod.rs includes the file at module level; adding a test directory
/// is all a feature needs. The tests directory is watched, so adding a module
/// re-runs this script.
fn write_proxy_test_modules(manifest_dir: &Path) {
    emit_rerun_if_changed(manifest_dir, "tests");
    let mut modules = String::new();
    let Ok(entries) = std::fs::read_dir(manifest_dir.join("tests")) else {
        write_proxy_test_modules_file(&modules);
        return;
    };
    let mut dirs: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| {
            name.starts_with("proxy_") && manifest_dir.join("tests").join(name).join("mod.rs").is_file()
        })
        .collect();
    dirs.sort();
    for dir in dirs {
        let name = dir.strip_prefix("proxy_").unwrap();
        let path = manifest_dir.join("tests").join(&dir).join("mod.rs");
        modules.push_str(&format!(
            "#[cfg(all(test, feature = \"testcontainer\"))]\n#[path = {:?}]\nmod {name}_integration;\n\n",
            path.to_str().expect("tests path is valid UTF-8")
        ));
    }
    write_proxy_test_modules_file(&modules);
}

fn write_proxy_test_modules_file(content: &str) {
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR not set"));
    std::fs::write(out.join("proxy_test_modules.rs"), content)
        .unwrap_or_else(|e| panic!("failed to write proxy_test_modules.rs: {e}"));
}

fn skip_frontend_build() -> bool {
    let skip = std::env::var("APP_SKIP_FRONTEND_BUILD").as_deref() == Ok("1");
    if skip {
        println!("cargo::warning=APP_SKIP_FRONTEND_BUILD=1: skipping frontend build");
    }
    skip
}

/// Emit the kanidm_client version from the workspace Cargo.lock as a
/// rustc-env var, consumed by status.rs as the compile-time client
/// version. A missing lockfile or a lockfile without kanidm_client
/// leaves the var unset; status.rs then falls back to its pinned
/// constant.
fn emit_kanidm_client_version(manifest_dir: &Path) {
    // Cargo.lock lives at the workspace root, one level above this
    // package. rerun-if-changed paths resolve against the package root.
    emit_rerun_if_changed(manifest_dir, "../Cargo.lock");

    let lock_path = manifest_dir.join("../Cargo.lock");
    let Ok(lock) = std::fs::read_to_string(&lock_path) else {
        println!(
            "cargo::warning={} not found; KANIDM_CLIENT_VERSION falls back to the status.rs constant",
            lock_path.display()
        );
        return;
    };
    match extract_kanidm_client_version(&lock) {
        Some(version) => println!("cargo::rustc-env=KANIDM_CLIENT_VERSION={version}"),
        None => println!(
            "cargo::warning=kanidm_client not found in {}; KANIDM_CLIENT_VERSION falls back to the status.rs constant",
            lock_path.display()
        ),
    }
}

/// Extract the `kanidm_client` package version from Cargo.lock text.
/// Pure function so status.rs tests can cover it (build scripts have no
/// test target of their own; the file is included there as a module).
/// pub(crate): visible to that test-only module include.
pub(crate) fn extract_kanidm_client_version(lock: &str) -> Option<String> {
    let mut in_kanidm_client_block = false;
    for line in lock.lines() {
        let line = line.trim();
        if line == "[[package]]" {
            in_kanidm_client_block = false;
        } else if let Some(rest) = line.strip_prefix("name = ") {
            in_kanidm_client_block = rest.trim_matches('"') == "kanidm_client";
        } else if in_kanidm_client_block {
            if let Some(rest) = line.strip_prefix("version = ") {
                return Some(rest.trim_matches('"').to_string());
            }
        }
    }
    None
}

/// Install frontend dependencies if stale, then run `bun run build`.
/// Panics with an actionable message on any non-zero exit (fails the cargo
/// build) - no silent failures.
fn build_frontend(manifest_dir: &Path, ui_dir: &Path) {
    // Re-run when dependency manifests change. Do NOT watch ui/src -
    // `bun watch` handles src-to-dist rebuilds in dev, and cargo re-running
    // a full frontend build on every source edit would be wasteful.
    // Emission is guarded on existence because Docker's Rust stage has no
    // ui sources: a watched-but-missing path would defeat caching there.
    emit_rerun_if_changed(manifest_dir, "ui/package.json");
    emit_rerun_if_changed(manifest_dir, "ui/bun.lock");

    if needs_install(ui_dir) {
        println!("cargo::warning=Installing frontend dependencies...");
        let status = Command::new("bun")
            .arg("install")
            .current_dir(ui_dir)
            .status()
            .unwrap_or_else(|_| panic!(
                "failed to run `bun install` in {}; install bun from https://bun.sh/docs/installation",
                ui_dir.display()
            ));
        if !status.success() {
            panic!("bun install failed in {}", ui_dir.display());
        }
    }

    println!("cargo::warning=Building frontend...");
    let status = Command::new("bun")
        .args(["run", "build"])
        .current_dir(ui_dir)
        .status()
        .unwrap_or_else(|_| panic!("failed to run `bun run build` in {}", ui_dir.display()));
    if !status.success() {
        panic!("bun run build failed in {}", ui_dir.display());
    }
}

/// Emit a rerun-if-changed hint only when the watched file exists.
/// `rel` is package-root-relative: cargo resolves rerun-if-changed paths
/// against the package root (the build script's cwd), not against ui_dir.
fn emit_rerun_if_changed(manifest_dir: &Path, rel: &str) {
    if manifest_dir.join(rel).exists() {
        println!("cargo::rerun-if-changed={rel}");
    }
}

/// `true` if `bun install` should run: node_modules missing, or older than
/// package.json / bun.lock (deps changed since last install).
fn needs_install(ui_dir: &Path) -> bool {
    let node_modules = ui_dir.join("node_modules");
    if !node_modules.exists() {
        return true;
    }
    let nm_mtime = node_modules.metadata().and_then(|m| m.modified()).ok();
    let pkg_mtime = ui_dir
        .join("package.json")
        .metadata()
        .and_then(|m| m.modified())
        .ok();
    let lock_mtime = ui_dir
        .join("bun.lock")
        .metadata()
        .and_then(|m| m.modified())
        .ok();
    match nm_mtime {
        Some(nm) => pkg_mtime.is_some_and(|p| p > nm) || lock_mtime.is_some_and(|l| l > nm),
        None => true,
    }
}
