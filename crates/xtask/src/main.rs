//! The loader build orchestrator. The consumer's Makefile is the user entrypoint; it
//! shells to this tool (built offline by nix: `nix run .#xtask`). Everything it knows
//! about the product is DATA read from `loader.toml` (via `loader-engine`): targets,
//! flavour catalogs, features, components, classification, drive layout, update
//! identity. The tool itself is project-agnostic.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use loader_engine::Config;
use loader_manifest::ClassifyTable;

#[derive(Parser)]
#[command(
    name = "xtask",
    about = "loader build orchestrator (loader.toml-driven)"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Generate an update manifest (JSON) for a drive-layout root directory.
    GenManifest(ManifestArgs),
    /// Write <dir>/manifest.json by scanning the packed components.
    ComponentsManifest(ComponentsManifestArgs),
    /// Assemble the update-server tarball: manifest.json + files/<path>.
    Tarball(TarballArgs),
    /// Build the update tarball from the bundle: assemble the drive-content mirror
    /// (launchers + extra paths from loader.toml [layout]) then tar it. The
    /// loader.toml-driven replacement for make-update-tarball.sh.
    UpdateTarball(UpdateTarballArgs),
    /// Prepare an assembled drive-root for the burned image: drop default-off
    /// feature components + seed the default feature set into platforms.json.
    ImagePrep(ImagePrepArgs),
    /// Print loader.toml as JSON (the Rust `toml` parser, for shell scripts to query
    /// with jq — so there is no second TOML parser in the build).
    ConfigJson,
    /// (Re)write build.ninja describing the whole artifact graph.
    GenNinja,
    /// (Re)write the Makefile from loader.toml [make] (committed; triggers xtask).
    GenMakefile,
    /// (Re)write build.ninja then run ninja for the given targets (default: image).
    Build { targets: Vec<String> },
    /// Upload an already-built update tarball to a web-agency webspace.
    Upload(UploadArgs),
}

#[derive(clap::Args)]
struct UploadArgs {
    /// Tarball to upload. Defaults to loader.toml `[manifest.upload].default_tarball`,
    /// else `dist/<product>-update.tar.gz`.
    tarball: Option<PathBuf>,
    #[arg(long, env = "WEB_AGENCY_TOKEN")]
    token: String,
    #[arg(long, env = "WEB_AGENCY_URL")]
    url: String,
    #[arg(long, env = "WEB_AGENCY_WEBSPACE_ID")]
    webspace_id: Option<String>,
    #[arg(long, env = "WEB_AGENCY_BRANCH")]
    branch: Option<String>,
    #[arg(long, default_value = "3")]
    poll_interval: u64,
    #[arg(long)]
    no_wait: bool,
}

#[derive(clap::Args)]
struct ComponentsManifestArgs {
    #[arg(default_value = "dist/components")]
    dir: PathBuf,
}

#[derive(clap::Args)]
struct ManifestArgs {
    root: PathBuf,
    #[arg(long, default_value = "0.0.0")]
    version: String,
    #[arg(long, default_value = "")]
    commit: String,
    /// Override the update URL (default: loader.toml [manifest].update_url).
    #[arg(long, default_value = "")]
    url: String,
    #[arg(long, default_value = "")]
    built_at: String,
    #[arg(long)]
    out: Option<PathBuf>,
}

#[derive(clap::Args)]
struct ImagePrepArgs {
    root: PathBuf,
}

#[derive(clap::Args)]
struct TarballArgs {
    root: PathBuf,
    out: PathBuf,
    #[arg(long, default_value = "0.0.0")]
    version: String,
    #[arg(long, default_value = "")]
    commit: String,
    #[arg(long, default_value = "")]
    url: String,
    #[arg(long, default_value = "")]
    built_at: String,
}

#[derive(clap::Args)]
struct UpdateTarballArgs {
    /// Output tarball. Default: loader.toml [manifest.upload].default_tarball,
    /// else dist/<product>-update.tar.gz (relative to the repo root).
    out: Option<PathBuf>,
    /// Override the version (default: loader.toml [manifest.version], else 0.0.0).
    #[arg(long, default_value = "")]
    version: String,
    /// Override the commit (default: `git rev-parse HEAD`).
    #[arg(long, default_value = "")]
    commit: String,
    /// Override the update URL (default: loader.toml [manifest].update_url).
    #[arg(long, default_value = "")]
    url: String,
    /// Override the build timestamp (default: current UTC, ISO-8601).
    #[arg(long, default_value = "")]
    built_at: String,
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::GenManifest(a) => gen_manifest(a),
        Cmd::ImagePrep(a) => image_prep(a),
        Cmd::ComponentsManifest(a) => components_manifest(a),
        Cmd::Tarball(a) => tarball(a),
        Cmd::UpdateTarball(a) => update_tarball(a),
        Cmd::ConfigJson => config_json(),
        Cmd::GenNinja => {
            write_ninja()?;
            eprintln!("==> wrote build.ninja");
            Ok(())
        }
        Cmd::GenMakefile => gen_makefile(),
        Cmd::Build { targets } => build(targets),
        Cmd::Upload(a) => upload(a),
    }
}

// ─────────────────────────── loader.toml + repo root ───────────────────────────

/// The PROJECT root: PLANAI_REPO_ROOT (exported by the Makefile before ninja) else cwd.
fn repo_root() -> PathBuf {
    std::env::var_os("PLANAI_REPO_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

/// Print loader.toml as compact JSON via the Rust `toml` parser. Shell scripts query
/// it with jq (`loader_cfg`) instead of re-parsing the TOML with python3+tomllib — so
/// the build has exactly ONE TOML parser (this one), not a second in bash.
fn config_json() -> Result<()> {
    let path = repo_root().join("loader.toml");
    let txt =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let v: toml::Value =
        toml::from_str(&txt).with_context(|| format!("parsing {}", path.display()))?;
    println!(
        "{}",
        serde_json::to_string(&v).context("loader.toml -> json")?
    );
    Ok(())
}

fn load_cfg() -> Result<(Config, PathBuf)> {
    let root = repo_root();
    let path = root.join("loader.toml");
    let txt =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let cfg = loader_engine::parse(&txt).with_context(|| format!("parsing {}", path.display()))?;
    cfg.validate()
        .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    Ok((cfg, root))
}

/// The flakeref for the loader flake, relative to REPO_ROOT (where make/ninja run). The flake
/// is usually AT the root, but a product may keep it at the git root while the loader packaging
/// lives in a subdir; we discover the nearest flake.nix walking up from `root`. PLANAI_FLAKE_DIR
/// overrides. Emitted into build.ninja + Makefile, so a RELATIVE ref keeps those files portable
/// ("." when the flake IS the root, ".." one level up, …).
fn flake_ref(root: &Path) -> String {
    if let Some(d) = std::env::var_os("PLANAI_FLAKE_DIR") {
        return PathBuf::from(d).to_string_lossy().into_owned();
    }
    let mut dir = root.to_path_buf();
    let mut up = 0usize;
    loop {
        if dir.join("flake.nix").is_file() {
            return if up == 0 {
                ".".into()
            } else {
                vec![".."; up].join("/")
            };
        }
        if !dir.pop() {
            return ".".into();
        }
        up += 1;
    }
}

/// The loader scripts dir the emitted graph's `@loader/` tokens resolve to. Defaults
/// to the vendored submodule path; overridable for the in-tree byte-parity check.
fn loader_dir() -> String {
    std::env::var("PLANAI_LOADER_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "third_party/loader/scripts".into())
}

/// A top-level string array from usb.lock (e.g. `.targets`); None if absent.
fn lock_array(root: &Path, key: &str) -> Option<Vec<String>> {
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("usb.lock")).ok()?).ok()?;
    v.get(key)?.as_array().map(|a| {
        a.iter()
            .filter_map(|x| x.as_str().map(str::to_string))
            .collect()
    })
}

fn resolve_targets(cfg: &Config, root: &Path) -> Result<Vec<String>> {
    let env_val = cfg
        .targets
        .select_env
        .as_ref()
        .and_then(|k| std::env::var(k).ok());
    let lock = cfg
        .targets
        .select_lock
        .as_ref()
        .and_then(|k| lock_array(root, k));
    cfg.resolve_targets(env_val.as_deref(), lock.as_deref())
        .map_err(|e| anyhow::anyhow!(e))
}

/// Build the manifest PLATFORM classification table from loader.toml's
/// `[manifest.classify]` + `[targets].known`. Feature ownership is NOT classified
/// here — it's authoritative from each component group's manifest.json (written by
/// the bundler), read directly by loader_manifest::generate.
fn classify_table(cfg: &Config) -> ClassifyTable {
    ClassifyTable {
        exact: cfg.manifest.classify.exact.clone(),
        group_targets: cfg.targets.known.clone(),
        substring: cfg.manifest.classify.substring.clone(),
        tools_targets: cfg.manifest.classify.tools.clone(),
    }
}

fn default_features(cfg: &Config) -> Vec<String> {
    cfg.features
        .iter()
        .filter(|f| f.default)
        .map(|f| f.name.clone())
        .collect()
}

/// The update URL: an explicit --url override, else loader.toml [manifest].update_url.
fn effective_url(cfg: &Config, arg: &str) -> String {
    if arg.is_empty() {
        cfg.manifest.update_url.clone()
    } else {
        arg.to_string()
    }
}

// ─────────────────────────── gen-ninja / build ───────────────────────────

fn write_ninja() -> Result<()> {
    let (cfg, root) = load_cfg()?;
    let targets = resolve_targets(&cfg, &root)?;
    let ollama = cfg.flavour_keys_for("ollama", &targets);
    eprintln!(
        "==> graph platforms: {} | ollama: {}",
        targets.join(" "),
        ollama.join(" ")
    );
    let (srcs, tree) = loader_engine::fs_src_fns(root.clone());
    let f = loader_engine::SrcFns {
        srcs: &srcs,
        tree: &tree,
    };
    let ninja = loader_engine::render(&cfg, &targets, &loader_dir(), &f, &flake_ref(&root));
    std::fs::write(root.join("build.ninja"), ninja).context("writing build.ninja")?;
    Ok(())
}

fn gen_makefile() -> Result<()> {
    let (cfg, root) = load_cfg()?;
    let mk =
        loader_engine::render_makefile(&cfg, &flake_ref(&root)).map_err(|e| anyhow::anyhow!(e))?;
    let out = root.join("Makefile");
    std::fs::write(&out, mk).with_context(|| format!("writing {}", out.display()))?;
    eprintln!("==> wrote {}", out.display());
    Ok(())
}

fn build(mut targets: Vec<String>) -> Result<()> {
    write_ninja()?;
    if targets.is_empty() {
        targets.push("image".into());
    }
    // Export PLANAI_REPO_ROOT so the vendored loader scripts (third_party/loader/scripts)
    // keep REPO_ROOT = the project root rather than re-rooting to the submodule via
    // $SCRIPT_DIR/.. (see scripts/lib.sh). The engine already runs from the project root.
    let mut cmd = Command::new("ninja");
    cmd.env("PLANAI_REPO_ROOT", repo_root())
        .arg("-f")
        .arg("build.ninja")
        .args(&targets);
    run(&mut cmd).context("ninja build")
}

// ─────────────────────────── components manifest ───────────────────────────

fn components_manifest(a: ComponentsManifestArgs) -> Result<()> {
    let (cfg, _root) = load_cfg()?;
    let dir = &a.dir;
    if !dir.is_dir() {
        bail!(
            "{} is not a directory — pack the components first",
            dir.display()
        );
    }
    // Generic inventory of the packed component archives present in the pool. The engine is
    // project-agnostic: it does NOT know about ollama / runtimes / a usb.lock (those are a
    // consuming product's concern — the per-OS selection lives in each bundle's
    // components/<os>/manifest.json, which the bundler writes).
    let mut components: Vec<String> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name == "manifest.json" {
                continue;
            }
            components.push(name);
        }
    }
    components.sort();
    let manifest = serde_json::json!({
        "product": cfg.manifest.product,
        "components": components,
        "note": "inventory of packed component archives; per-OS selection lives in each bundle's components/<os>/manifest.json",
    });
    let out = dir.join("manifest.json");
    std::fs::write(&out, serde_json::to_string_pretty(&manifest)?)
        .with_context(|| format!("writing {}", out.display()))?;
    eprintln!(
        "==> components manifest -> {} ({} entries)",
        out.display(),
        components.len()
    );
    Ok(())
}

// ─────────────────────────── manifests + image-prep ───────────────────────────

fn image_prep(a: ImagePrepArgs) -> Result<()> {
    let (cfg, _root) = load_cfg()?;
    let root = &a.root;
    let manifest_path = root.join("update.json");
    let m = loader_manifest::Manifest::from_json(
        &std::fs::read_to_string(&manifest_path)
            .with_context(|| format!("reading {}", manifest_path.display()))?,
    )?;
    let default_on = default_features(&cfg);
    let mut dropped = 0usize;
    let mut bytes = 0u64;
    for e in &m.files {
        let Some(f) = &e.feature else { continue };
        if default_on.iter().any(|d| d == f) || e.is_dir() {
            continue;
        }
        let p = root.join(&e.path);
        if p.exists() {
            std::fs::remove_file(&p).with_context(|| format!("removing {}", p.display()))?;
            dropped += 1;
            bytes += e.size.unwrap_or(0);
        }
        if let Some(t) = e.target.as_deref() {
            let tp = root.join(t);
            if tp.is_dir() {
                std::fs::remove_dir_all(&tp)
                    .with_context(|| format!("removing {}", tp.display()))?;
                dropped += 1;
            }
        }
    }
    let plats = root.join("platforms.json");
    if let Ok(txt) = std::fs::read_to_string(&plats) {
        if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&txt) {
            v["features"] = serde_json::json!(default_on);
            std::fs::write(&plats, serde_json::to_string(&v)?)?;
        }
    }
    eprintln!("==> image-prep: dropped {dropped} default-off feature artifact(s) ({} MiB); features -> {default_on:?}", bytes / (1024 * 1024));
    Ok(())
}

fn gen_manifest(a: ManifestArgs) -> Result<()> {
    let (cfg, _root) = load_cfg()?;
    let table = classify_table(&cfg);
    let url = effective_url(&cfg, &a.url);
    let m = loader_manifest::generate(
        &a.root,
        &cfg.manifest.product,
        &a.version,
        &a.commit,
        &url,
        &a.built_at,
        &table,
    )
    .with_context(|| format!("scanning {}", a.root.display()))?;
    let json = m.to_json_pretty();
    match a.out {
        Some(p) => std::fs::write(&p, json).with_context(|| format!("writing {}", p.display()))?,
        None => println!("{json}"),
    }
    Ok(())
}

fn tarball(a: TarballArgs) -> Result<()> {
    let (cfg, _root) = load_cfg()?;
    let root = std::fs::canonicalize(&a.root)
        .with_context(|| format!("canonicalize {}", a.root.display()))?;
    build_tarball(
        &cfg,
        &root,
        &a.out,
        &a.version,
        &a.commit,
        &a.url,
        &a.built_at,
    )
}

/// Scan a drive-content `root`, generate the update manifest + 404 landing, and tar
/// `{manifest.json, 404.html, files/<…>}` to `out` (`tar -h` dereferences the mirror's
/// symlinks). Shared by `tarball` (pre-built root) and `update-tarball` (root assembled
/// from loader.toml [layout]).
fn build_tarball(
    cfg: &Config,
    root: &Path,
    out: &Path,
    version: &str,
    commit: &str,
    url_arg: &str,
    built_at: &str,
) -> Result<()> {
    let table = classify_table(cfg);
    let url = effective_url(cfg, url_arg);
    let m = loader_manifest::generate(
        root,
        &cfg.manifest.product,
        version,
        commit,
        &url,
        built_at,
        &table,
    )
    .with_context(|| format!("scanning {}", root.display()))?;
    let stage = out.with_extension("stage");
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(&stage)?;
    std::os::unix::fs::symlink(root, stage.join("files"))?;
    std::fs::write(stage.join("manifest.json"), m.to_json_pretty())?;
    std::fs::write(stage.join("404.html"), landing_404(cfg, &url))?;
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut cmd = Command::new("tar");
    cmd.arg("-C").arg(&stage);
    if which::which("pigz").is_ok() {
        cmd.args(["-I", "pigz"]);
    } else {
        cmd.arg("-z");
    }
    cmd.arg("-chf")
        .arg(out)
        .arg("manifest.json")
        .arg("404.html")
        .arg("files");
    run(&mut cmd).context("creating tarball")?;
    let _ = std::fs::remove_dir_all(&stage);
    eprintln!(
        "==> update tarball -> {} ({} files)",
        out.display(),
        m.files.len()
    );
    Ok(())
}

/// Build the update tarball straight from the bundle — the loader.toml-driven
/// replacement for make-update-tarball.sh. Assemble a symlink mirror of exactly the
/// drive contents (the per-target launchers from [layout.launcher_artifact] + the
/// extra paths from [layout.extra_files], skipping any missing in the bundle), then
/// `build_tarball` it. The mirror avoids tarring electron-builder's *-unpacked dirs
/// that also live under dist/bundle.
fn update_tarball(a: UpdateTarballArgs) -> Result<()> {
    let (cfg, root) = load_cfg()?;
    let bundle = root.join("dist/bundle");

    let out = a.out.unwrap_or_else(|| {
        let rel = cfg
            .manifest
            .upload
            .default_tarball
            .clone()
            .unwrap_or_else(|| format!("dist/{}-update.tar.gz", cfg.manifest.product));
        root.join(rel)
    });
    let version = if a.version.is_empty() {
        resolve_version(&cfg, &root)?
    } else {
        a.version.clone()
    };
    let commit = if a.commit.is_empty() {
        git_commit(&root)
    } else {
        a.commit.clone()
    };
    let built_at = if a.built_at.is_empty() {
        now_utc()
    } else {
        a.built_at.clone()
    };

    // symlink mirror under dist/.update-mirror; targets are absolute so they resolve
    // regardless of where build_tarball canonicalizes/tars from.
    let mirror = root.join("dist/.update-mirror");
    let _ = std::fs::remove_dir_all(&mirror);
    std::fs::create_dir_all(&mirror)?;
    let link = |name: &str| -> Result<bool> {
        let src = bundle.join(name);
        if !src.exists() {
            return Ok(false);
        }
        let abs = std::fs::canonicalize(&src)
            .with_context(|| format!("canonicalize {}", src.display()))?;
        std::os::unix::fs::symlink(&abs, mirror.join(name))
            .with_context(|| format!("link {name}"))?;
        eprintln!("==> include {name}");
        Ok(true)
    };
    let mut launchers = 0usize;
    for name in launcher_files(&cfg) {
        if link(&name)? {
            launchers += 1;
        }
    }
    if launchers == 0 {
        bail!(
            "no launchers in {} — run `make bundles` first",
            bundle.display()
        );
    }
    for name in extra_files(&cfg) {
        link(&name)?;
    }

    let mirror = std::fs::canonicalize(&mirror)?;
    let res = build_tarball(&cfg, &mirror, &out, &version, &commit, &a.url, &built_at);
    let _ = std::fs::remove_dir_all(&mirror);
    res?;
    eprintln!(
        "==> update tarball -> {} (url={} commit={})",
        out.display(),
        effective_url(&cfg, &a.url),
        &commit[..commit.len().min(8)]
    );
    Ok(())
}

/// `[layout.launcher_artifact]` values — the per-target launcher filenames.
fn launcher_files(cfg: &Config) -> Vec<String> {
    cfg.layout
        .as_ref()
        .and_then(|l| l.get("launcher_artifact"))
        .and_then(|v| v.as_table())
        .map(|t| {
            t.values()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// `[layout.extra_files]` — extra bundle-relative paths packed beside the launchers.
fn extra_files(cfg: &Config) -> Vec<String> {
    cfg.layout
        .as_ref()
        .and_then(|l| l.get("extra_files"))
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Resolve the manifest version from loader.toml [manifest.version] (a JSON file +
/// JSON Pointer). Absent → "0.0.0".
fn resolve_version(cfg: &Config, root: &Path) -> Result<String> {
    let Some(vs) = &cfg.manifest.version else {
        return Ok("0.0.0".into());
    };
    let p = root.join(&vs.file);
    let txt = std::fs::read_to_string(&p)
        .with_context(|| format!("reading version from {}", p.display()))?;
    let json: serde_json::Value =
        serde_json::from_str(&txt).with_context(|| format!("parsing {}", p.display()))?;
    json.pointer(&vs.pointer)
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "[manifest.version]: {} has no string at pointer {}",
                vs.file,
                vs.pointer
            )
        })
}

/// `git rev-parse HEAD` at `root`, or "" when not a repo.
fn git_commit(root: &Path) -> String {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// Current UTC time, ISO-8601 (`date -u`), or "" if date is unavailable.
fn now_utc() -> String {
    Command::new("date")
        .args(["-u", "+%Y-%m-%dT%H:%M:%SZ"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// The update host's 404 / landing page. Links come from loader.toml `[layout]`
/// (launcher_artifact map), so the page is product-agnostic.
fn landing_404(cfg: &Config, base: &str) -> String {
    let base = base.trim_end_matches('/');
    let product = &cfg.manifest.product;
    let mut links = String::new();
    if let Some(layout) = &cfg.layout {
        if let Some(map) = layout.get("launcher_artifact").and_then(|v| v.as_table()) {
            let mut entries: Vec<(&String, &str)> = map
                .iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k, s)))
                .collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            for (target, file) in entries {
                links.push_str(&format!("      <li><a href=\"{base}/files/{file}\"><span>{product} — {target}</span><span class=\"os\">{file}</span></a></li>\n"));
            }
        }
    }
    format!(
        r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{product} update server — 404</title>
<style>
  :root {{
    --bg:#f0ede4; --surface:#fff; --fg:#161a22; --fg-strong:#0b0f15;
    --fg-muted:#686a6e; --line:#e0dcd1; --brand:#ea580c; --brand-strong:#c2410c;
    --sans:ui-sans-serif,-apple-system,BlinkMacSystemFont,"Inter Tight",Inter,system-ui,sans-serif;
    --mono:"JetBrains Mono",ui-monospace,"SF Mono",Menlo,Consolas,monospace;
  }}
  * {{ box-sizing:border-box; }}
  body {{ margin:0; min-height:100vh; display:flex; align-items:center; justify-content:center;
         background:var(--bg); color:var(--fg); font-family:var(--sans); line-height:1.55; padding:2rem; }}
  .card {{ background:var(--surface); border:1px solid var(--line); border-radius:14px;
          max-width:34rem; width:100%; padding:2.25rem 2.5rem; }}
  .tag {{ font-family:var(--mono); font-size:.72rem; letter-spacing:.09em; text-transform:uppercase;
         color:var(--brand); margin:0 0 .6rem; }}
  h1 {{ font-size:1.9rem; margin:0; color:var(--fg-strong); letter-spacing:-.01em; }}
  p {{ color:var(--fg-muted); margin:.65rem 0 0; }}
  code {{ font-family:var(--mono); font-size:.85em; }}
  .dl {{ list-style:none; padding:0; margin:1.6rem 0 0; display:grid; gap:.55rem; }}
  .dl a {{ display:flex; justify-content:space-between; align-items:center; gap:1rem;
          text-decoration:none; color:var(--fg); font-weight:600;
          border:1px solid var(--line); border-radius:10px; padding:.8rem 1rem; }}
  .dl a:hover {{ border-color:var(--brand); color:var(--brand-strong); }}
  .dl .os {{ font-family:var(--mono); font-size:.76rem; color:var(--fg-muted); font-weight:400; }}
  footer {{ margin-top:1.6rem; font-family:var(--mono); font-size:.7rem; color:var(--fg-muted); }}
</style>
</head>
<body>
  <main class="card">
    <p class="tag">404 · not found</p>
    <h1>{product} update server</h1>
    <p>This host serves the offline update bundle: the launcher fetches
       <code>manifest.json</code> and the files under <code>/files/</code> to update
       itself in place. There is nothing to browse at this path.</p>
    <p>Download the launcher for your platform:</p>
    <ul class="dl">
{links}    </ul>
    <footer>{base}</footer>
  </main>
</body>
</html>
"##
    )
}

fn run(cmd: &mut Command) -> Result<()> {
    let status = cmd.status().with_context(|| format!("spawning {cmd:?}"))?;
    if !status.success() {
        bail!("command failed ({status}): {cmd:?}");
    }
    Ok(())
}

// ── web-agency upload (HTTP protocol adopted from mac-mgmt's web-agency-upload) ──

#[derive(serde::Deserialize)]
struct Whoami {
    #[allow(dead_code)]
    kind: String,
    webspace_id: Option<String>,
    webspace_name: Option<String>,
}
#[derive(serde::Deserialize)]
struct UploadResp {
    deployment_id: String,
    status: String,
}
#[derive(serde::Deserialize)]
struct StatusResp {
    #[allow(dead_code)]
    deployment_id: String,
    status: String,
    error_message: Option<String>,
}

fn upload(a: UploadArgs) -> Result<()> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(3600))
        .build()
        .context("failed to build HTTP client")?;
    let tarball = resolve_tarball(&a)?;
    deploy(&client, &a, &tarball)
}

/// The tarball to upload: explicit CLI arg → loader.toml `[manifest.upload].default_tarball`
/// → `dist/<product>-update.tar.gz`. The last two are relative to the repo root.
fn resolve_tarball(a: &UploadArgs) -> Result<PathBuf> {
    if let Some(t) = &a.tarball {
        return Ok(t.clone());
    }
    let (cfg, root) = load_cfg()?;
    let rel = cfg
        .manifest
        .upload
        .default_tarball
        .clone()
        .unwrap_or_else(|| format!("dist/{}-update.tar.gz", cfg.manifest.product));
    Ok(root.join(rel))
}

fn deploy(client: &reqwest::blocking::Client, a: &UploadArgs, tarball: &Path) -> Result<()> {
    let base = a.url.trim_end_matches('/');
    let who = whoami(client, base, &a.token)?;
    let webspace = match &a.webspace_id {
        Some(id) => {
            if let Some(scoped) = who.webspace_id.as_deref() {
                if scoped != id {
                    bail!(
                        "token is scoped to webspace {scoped} ({}), not {id} — unset \
                         WEB_AGENCY_WEBSPACE_ID to deploy to the token's webspace, or use a \
                         token authorised for {id}",
                        who.webspace_name.as_deref().unwrap_or("unknown")
                    );
                }
            }
            id.clone()
        }
        None => who
            .webspace_id
            .clone()
            .inspect(|id| {
                eprintln!(
                    "using token's scoped webspace: {} ({id})",
                    who.webspace_name.as_deref().unwrap_or("unknown")
                )
            })
            .ok_or_else(|| {
                anyhow::anyhow!("token not scoped to a webspace — pass --webspace-id")
            })?,
    };
    if !tarball.is_file() {
        bail!(
            "{} not found — run `make update-tarball` first",
            tarball.display()
        );
    }
    let mut url = format!("{base}/api/v1/deploy/{webspace}");
    if let Some(b) = &a.branch {
        url.push_str(&format!("?branch={}", percent(b)));
    }
    eprintln!("uploading {} to webspace {webspace}…", tarball.display());
    let body = reqwest::blocking::Body::from(std::fs::File::open(tarball)?);
    let resp = client
        .post(&url)
        .bearer_auth(&a.token)
        .body(body)
        .send()
        .context("upload failed")?;
    if !resp.status().is_success() {
        let code = resp.status();
        let txt = resp.text().unwrap_or_default();
        bail!("upload failed ({code}): {txt}");
    }
    let up: UploadResp = resp.json().context("decoding upload response")?;
    eprintln!("deployment {} status: {}", up.deployment_id, up.status);
    if a.no_wait {
        return Ok(());
    }
    loop {
        std::thread::sleep(std::time::Duration::from_secs(a.poll_interval));
        let resp = client
            .get(format!("{base}/api/v1/deploy/{webspace}/status"))
            .bearer_auth(&a.token)
            .send()
            .context("polling status")?;
        if !resp.status().is_success() {
            bail!(
                "status poll failed ({}) — bad token or webspace?",
                resp.status()
            );
        }
        let st: StatusResp = resp.json().context("decoding status")?;
        eprintln!("  status: {}", st.status);
        match st.status.as_str() {
            "success" | "deployed" | "ready" => {
                eprintln!("==> deployed");
                return Ok(());
            }
            "failed" | "error" => bail!(
                "deployment failed: {}",
                st.error_message.unwrap_or_default()
            ),
            _ => {}
        }
    }
}

fn whoami(client: &reqwest::blocking::Client, base: &str, token: &str) -> Result<Whoami> {
    let resp = client
        .get(format!("{base}/api/v1/deploy/whoami"))
        .bearer_auth(token)
        .send()
        .context("whoami request failed")?;
    if !resp.status().is_success() {
        bail!("whoami failed ({}) — bad token?", resp.status());
    }
    resp.json().context("decoding whoami")
}

fn percent(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}
