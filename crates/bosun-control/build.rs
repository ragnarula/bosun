//! Builds the web front end in `web/` into `$OUT_DIR/web-dist`, which `ui.rs`
//! embeds. The output stays out of `web/dist`, so a hand-run `npm run build`
//! and cargo builds of other profiles do not overwrite each other.

use std::path::Path;
use std::process::Command;

const MINIMUM_NODE: &str = "22.12";

fn main() {
    let out_dir = std::env::var("OUT_DIR").expect("cargo sets OUT_DIR");
    let dist = Path::new(&out_dir).join("web-dist");
    // Skipping the build embeds an empty front end, so a change to an API
    // type can be written to the schema before the front end fits it.
    println!("cargo:rerun-if-env-changed=BOSUN_SKIP_WEB_BUILD");
    if std::env::var_os("BOSUN_SKIP_WEB_BUILD").is_some_and(|value| value == "1") {
        std::fs::create_dir_all(&dist).expect("the empty web-dist directory is created");
        return;
    }
    let web = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web");
    for input in [
        "src",
        "scripts",
        "public",
        "index.html",
        "package.json",
        "package-lock.json",
        "vite.config.ts",
        "tsconfig.json",
        "tsconfig.app.json",
        "tsconfig.node.json",
        "tsconfig.sw.json",
    ] {
        // Cargo treats a missing path as changed, so it would rebuild every time.
        let path = web.join(input);
        if path.exists() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }

    if needs_install(&web) {
        npm(&web, &["ci"]);
    }
    let dist = dist.to_str().expect("OUT_DIR is UTF-8");
    npm(
        &web,
        &["run", "build", "--", "--outDir", dist, "--emptyOutDir"],
    );
}

/// `npm ci` deletes and reinstalls `node_modules`, so it runs only when the
/// lock file is newer than the install npm recorded.
fn needs_install(web: &Path) -> bool {
    let modified = |path: &Path| path.metadata().and_then(|meta| meta.modified()).ok();
    match (
        modified(&web.join("node_modules/.package-lock.json")),
        modified(&web.join("package-lock.json")),
    ) {
        (Some(installed), Some(locked)) => locked > installed,
        _ => true,
    }
}

fn npm(web: &Path, args: &[&str]) {
    // Windows installs npm as a batch file, which `Command` finds only by its full name.
    let program = if cfg!(windows) { "npm.cmd" } else { "npm" };
    let status = Command::new(program)
        .args(args)
        .current_dir(web)
        .status()
        .unwrap_or_else(|error| {
            panic!(
                "building the web front end needs Node.js {MINIMUM_NODE} or later with npm on PATH \
                 ({program} could not start: {error})"
            )
        });
    if !status.success() {
        panic!(
            "`npm {}` in {} failed: {status}",
            args.join(" "),
            web.display()
        );
    }
}
