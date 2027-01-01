use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, exit};
use std::time::SystemTime;

const UI: &str = "src/design";
const OUTPUTS: [&str; 3] = ["index.html", "assets/app.js", "assets/app.css"];

/// Embeds the built UI. A fresh clone has no `src/design/dist`, so it is built
/// here; after that the UI is only rebuilt on request (`cargo xtask build-ui`),
/// which keeps Rust-only work free of Node.
fn main() {
    let dist = Path::new(UI).join("dist");
    let sources = ui_sources();
    for path in OUTPUTS
        .iter()
        .map(|file| dist.join(file))
        .chain(sources.clone())
    {
        println!("cargo:rerun-if-changed={}", path.display());
    }

    if OUTPUTS.iter().any(|file| !dist.join(file).exists()) {
        npm(&["ci", "--no-audit", "--no-fund"]);
        npm(&["run", "build"]);
    } else if newest(&sources) > modified(&dist.join("index.html")) {
        println!(
            "cargo:warning=the UI sources are newer than the built UI; run `cargo xtask build-ui` to update it"
        );
    }

    embed(&dist);
}

/// Everything in the UI folder that affects the bundle. The sources are flat,
/// so this skips `node_modules` and `dist` without walking them.
fn ui_sources() -> Vec<PathBuf> {
    fs::read_dir(UI)
        .expect("src/design is missing")
        .map(|entry| entry.expect("failed to read src/design").path())
        .filter(|path| {
            path.extension().is_some_and(|ext| {
                ["css", "html", "json", "jsx", "mjs"]
                    .iter()
                    .any(|known| ext == *known)
            })
        })
        .collect()
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|meta| meta.modified()).ok()
}

fn newest(paths: &[PathBuf]) -> Option<SystemTime> {
    paths.iter().filter_map(|path| modified(path)).max()
}

fn npm(args: &[&str]) {
    // npm is a `.cmd` shim on Windows, which `Command` does not resolve itself.
    let program = if cfg!(windows) { "npm.cmd" } else { "npm" };
    let problem = match Command::new(program).args(args).current_dir(UI).status() {
        Ok(status) if status.success() => return,
        Ok(status) => format!("`npm {}` failed ({status})", args.join(" ")),
        Err(error) => format!("could not run npm: {error}"),
    };
    eprintln!("error: {problem}\nBuilding the UI needs Node.js 22.12 or newer: https://nodejs.org");
    exit(1);
}

/// Copies the UI into `OUT_DIR` and generates the module that includes it.
fn embed(dist: &Path) {
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR is set by cargo"));
    let design_out = out_dir.join("design-dist");
    fs::create_dir_all(design_out.join("assets")).expect("failed to create UI asset directory");
    for file in OUTPUTS {
        fs::copy(dist.join(file), design_out.join(file))
            .unwrap_or_else(|error| panic!("failed to copy {file}: {error}"));
    }

    fs::write(
        out_dir.join("design_assets.rs"),
        r#"pub const INDEX_HTML: &str = include_str!(concat!(env!("OUT_DIR"), "/design-dist/index.html"));
pub const APP_CSS: &str = include_str!(concat!(env!("OUT_DIR"), "/design-dist/assets/app.css"));
pub const APP_JS: &str = include_str!(concat!(env!("OUT_DIR"), "/design-dist/assets/app.js"));
"#,
    )
    .expect("failed to write generated design asset module");
}
