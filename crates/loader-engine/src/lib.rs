//! The loader build engine: parse a project's `loader.toml` and render the ninja
//! build graph for a selected set of targets. The engine is project-agnostic — every
//! plan.ai-ism (targets, flavour catalogs, features, components, FHS package set,
//! classification, drive layout) is *data* read from `loader.toml`; this crate is the
//! generic emission logic the historical hand-written `render_ninja` is replaced by.
//!
//! `@loader/<script>` tokens in cmds/srcs are rewritten to the loader scripts dir
//! (the submodule's `scripts/`) at render time, so the same manifest works whether the
//! scripts live in-tree (`scripts/`, for the byte-parity test) or vendored
//! (`third_party/loader/scripts/`, for the real build).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

// ─────────────────────────── loader.toml schema ───────────────────────────

#[derive(Debug, Deserialize)]
pub struct Config {
    #[allow(dead_code)]
    pub schema: u32,
    pub manifest: ManifestId,
    #[serde(default)]
    pub layout: Option<toml::Value>,
    pub targets: Targets,
    #[serde(default, rename = "feature")]
    pub features: Vec<Feature>,
    #[serde(default)]
    pub fhs: Option<toml::Value>,
    #[serde(default)]
    pub flavours: BTreeMap<String, Flavour>,
    #[serde(default, rename = "step")]
    pub steps: Vec<Step>,
    #[serde(default)]
    pub srcgroups: BTreeMap<String, Vec<String>>,
    #[serde(rename = "component")]
    pub components: Vec<Component>,
    pub bundle: Bundle,
    #[serde(default, rename = "artifact")]
    pub artifacts: Vec<Artifact>,
    #[serde(default, rename = "launch")]
    pub launch: Vec<toml::Value>,
    #[serde(default)]
    pub make: Option<Make>,
    /// Named job pools: a pool caps how many of its edges ninja runs at once.
    /// Consumers use this to bound memory-heavy packers whose guest RAM is host
    /// RSS (the mac `.dmg` VM), so several multi-GiB packers cannot overrun a CI
    /// container together. Absent ⇒ output is unchanged.
    #[serde(default)]
    pub pools: BTreeMap<String, u32>,
}

#[derive(Debug, Deserialize)]
pub struct Make {
    /// Explicit override for the `nix run <flake>#xtask --` invocation. When absent, it is
    /// derived from the discovered flake ref (see `Config::xtask_cmd`), so the flake may live
    /// at the repo root or in a subdir without hardcoding `.#` here.
    #[serde(default)]
    pub xtask_cmd: Option<String>,
    #[serde(default = "default_devshell_var")]
    pub devshell_var: String,
    #[serde(default)]
    pub guard_exclude: Vec<String>,
    #[serde(default = "default_goal")]
    pub default_goal: String,
    #[serde(default, rename = "target")]
    pub targets: Vec<MakeTarget>,
}

fn default_devshell_var() -> String {
    "PLANAI_DEVSHELL".into()
}
fn default_goal() -> String {
    "all".into()
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
pub struct MakeTarget {
    pub name: String,
    #[serde(default)]
    pub help: String,
    #[serde(default)]
    pub recipe: Vec<String>,
    #[serde(default)]
    pub deps: Vec<String>,
    #[serde(default = "default_true")]
    pub phony: bool,
}

#[derive(Debug, Deserialize)]
pub struct ManifestId {
    pub product: String,
    pub update_url: String,
    #[serde(default)]
    pub classify: ClassifySpec,
    #[serde(default)]
    pub image_prep: Option<toml::Value>,
    #[serde(default)]
    pub upload: UploadSpec,
    /// Where the update manifest's version string comes from (a JSON file + JSON
    /// Pointer). Generic: a consumer points it at its own package.json / VERSION /
    /// Cargo metadata. Absent → "0.0.0". Keeps the product version out of the tool.
    #[serde(default)]
    pub version: Option<VersionSrc>,
}

/// `[manifest.version]` — read `pointer` (a JSON Pointer, e.g. `/version`) out of the
/// JSON `file` (repo-root-relative, e.g. `app/package.json`).
#[derive(Debug, Deserialize)]
pub struct VersionSrc {
    pub file: String,
    #[serde(default = "default_version_pointer")]
    pub pointer: String,
}

fn default_version_pointer() -> String {
    "/version".into()
}

/// `[manifest.upload]` — where `xtask upload` looks for the built tarball when no
/// path is passed on the command line. Keeps the artifact name out of the tool.
#[derive(Debug, Default, Deserialize)]
pub struct UploadSpec {
    /// Default tarball path for `xtask upload` (relative to the repo root).
    #[serde(default)]
    pub default_tarball: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ClassifySpec {
    #[serde(default)]
    pub exact: Vec<(String, String)>,
    #[serde(default)]
    pub substring: Vec<(String, Vec<String>)>,
    #[serde(default)]
    pub tools: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct Targets {
    pub known: Vec<String>,
    #[serde(default)]
    pub select_env: Option<String>,
    #[serde(default)]
    pub select_lock: Option<String>,
    #[serde(default)]
    pub alias: BTreeMap<String, String>,
    #[serde(default)]
    pub os_match: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub struct Feature {
    pub name: String,
    #[serde(default)]
    pub default: bool,
}

#[derive(Debug, Deserialize)]
pub struct Flavour {
    pub keys: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct Step {
    pub name: String,
    #[serde(default)]
    pub per: Option<String>,
    pub cmd: String,
    #[serde(default)]
    pub deps: Vec<String>,
    #[serde(default)]
    pub src: Vec<String>,
    #[serde(default)]
    pub src_tree: Vec<String>,
    pub desc: String,
    /// Optional ninja job pool this step's stamp edge(s) join, so a memory-heavy leaf step
    /// (an `npm ci` + vite frontend build, a portable-runtime wheel install) cannot run
    /// alongside its peers and overrun a CI container's RAM. The pool must be declared in
    /// `[pools]`; `Config::validate` enforces that.
    #[serde(default)]
    pub pool: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Component {
    pub name: String,
    /// The optional feature this component's outputs belong to. Empty or "core" =
    /// no feature (always wanted). Used by image-prep to prune default-off features,
    /// and emitted by the bundler into each component group's manifest.json so the
    /// update manifest tags files authoritatively (no basename guessing).
    #[serde(default)]
    pub feature: String,
    #[serde(default)]
    pub per: String,
    #[serde(default)]
    pub flavour: Option<String>,
    pub group: u8,
    pub builder: String,
    #[serde(default)]
    pub src_stamp: Option<String>,
    #[serde(default)]
    pub store_name: Option<String>,
    #[serde(default)]
    pub src_dir: Option<String>,
    #[serde(default)]
    pub srcgroup: Option<String>,
    #[serde(default)]
    pub stamp: Option<String>,
    #[serde(default)]
    pub cmd: Option<String>,
    #[serde(default)]
    pub desc: Option<String>,
    #[serde(default)]
    pub attr: Option<String>,
    #[serde(default)]
    pub out: Option<String>,
    #[serde(default)]
    pub shared_os: Option<String>,
    #[serde(default)]
    pub src_extra: Vec<String>,
    #[serde(default)]
    pub src_tree: Vec<String>,
    #[serde(default)]
    pub format: BTreeMap<String, Format>,
}

#[derive(Debug, Deserialize)]
pub struct Format {
    pub ext: String,
    #[serde(default)]
    pub attr: String,
    #[serde(default)]
    pub desc: String,
    #[serde(default)]
    pub out: Option<String>,
    #[serde(default)]
    pub stamp: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Bundle {
    pub cmd: String,
    #[serde(default)]
    pub deps: Vec<String>,
    #[serde(default)]
    pub src: Vec<String>,
    #[serde(default)]
    pub src_tree: Vec<String>,
    pub desc: String,
}

#[derive(Debug, Deserialize)]
pub struct Artifact {
    pub name: String,
    pub out: String,
    pub cmd: String,
    #[serde(default)]
    pub deps_bundles: bool,
    #[serde(default)]
    pub deps_steps: Vec<String>,
    #[serde(default)]
    pub src: Vec<String>,
    #[serde(default)]
    pub src_tree: Vec<String>,
    pub desc: String,
    #[serde(default)]
    pub default: bool,
}

// ─────────────────────────── parse + resolve ───────────────────────────

pub fn parse(toml_str: &str) -> Result<Config, toml::de::Error> {
    toml::from_str(toml_str)
}

impl Config {
    /// Reject a `[[step]].pool` that `[pools]` does not declare. Ninja would otherwise fail
    /// at graph-load time with `unknown pool name`, which is far from the loader.toml line
    /// that caused it. Every other pool reference is derived from `[pools]` itself, so the
    /// step table is the only hand-written one that can drift.
    pub fn validate(&self) -> Result<(), String> {
        for s in &self.steps {
            if let Some(pool) = &s.pool {
                if !self.pools.contains_key(pool) {
                    return Err(format!(
                        "[[step]] \"{}\" names pool \"{pool}\", which [pools] does not declare \
                         (declared: {:?})",
                        s.name,
                        self.pools.keys().collect::<Vec<_>>()
                    ));
                }
            }
        }
        Ok(())
    }

    /// The `nix run <flake>#xtask --` command emitted into the Makefile + build.ninja. Honors
    /// an explicit `[make].xtask_cmd` override, else derives from `flake_ref` (the flake's
    /// location relative to REPO_ROOT, where make/ninja run — "." when the flake IS the root).
    pub fn xtask_cmd(&self, flake_ref: &str) -> String {
        self.make
            .as_ref()
            .and_then(|m| m.xtask_cmd.clone())
            .unwrap_or_else(|| format!("nix run {flake_ref}#xtask --"))
    }

    /// OS family of a target/flavour key, per `[targets.os_match]` (default linux).
    pub fn os_of(&self, key: &str) -> &'static str {
        for (os, needles) in &self.os_match_pairs() {
            if needles.iter().any(|n| key.starts_with(n.as_str())) {
                return match os.as_str() {
                    "win" => "win",
                    "mac" => "mac",
                    _ => "linux",
                };
            }
        }
        "linux"
    }
    fn os_match_pairs(&self) -> Vec<(String, Vec<String>)> {
        // deterministic order: win then mac (linux is the default fallthrough)
        let mut v = Vec::new();
        for os in ["win", "mac"] {
            if let Some(n) = self.targets.os_match.get(os) {
                v.push((os.to_string(), n.clone()));
            }
        }
        v
    }

    /// The active target set: env (comma/space list) > lock array > known. Aliases
    /// folded; validated against `known`; deduped, order-preserving.
    pub fn resolve_targets(
        &self,
        env_val: Option<&str>,
        lock_targets: Option<&[String]>,
    ) -> Result<Vec<String>, String> {
        let raw: Vec<String> = match env_val {
            Some(s) if !s.trim().is_empty() => s
                .split([',', ' '])
                .filter(|x| !x.is_empty())
                .map(str::to_string)
                .collect(),
            _ => match lock_targets {
                Some(l) if !l.is_empty() => l.to_vec(),
                _ => self.targets.known.clone(),
            },
        };
        let mut out: Vec<String> = Vec::new();
        for t in raw {
            let t = self.targets.alias.get(&t).cloned().unwrap_or(t);
            if !self.targets.known.contains(&t) {
                return Err(format!(
                    "unknown platform `{t}` (known: {})",
                    self.targets.known.join(", ")
                ));
            }
            if !out.contains(&t) {
                out.push(t);
            }
        }
        if out.is_empty() {
            return Err("no platforms selected".into());
        }
        Ok(out)
    }

    /// A flavour catalog filtered to the OS families present in `targets`.
    pub fn flavour_keys_for(&self, flavour: &str, targets: &[String]) -> Vec<String> {
        let oses: Vec<&'static str> = targets.iter().map(|t| self.os_of(t)).collect();
        match self.flavours.get(flavour) {
            Some(f) => f
                .keys
                .iter()
                .filter(|k| oses.contains(&self.os_of(k)))
                .cloned()
                .collect(),
            None => Vec::new(),
        }
    }

    fn active_oses(&self, targets: &[String]) -> Vec<&'static str> {
        let mut v = Vec::new();
        for t in targets {
            let os = self.os_of(t);
            if !v.contains(&os) {
                v.push(os);
            }
        }
        v
    }
}

// ─────────────────────────── token resolution ───────────────────────────

/// Resolve a *command* token: `@loader/x` → `./<loader_dir>/x` (executable form).
fn cmd_resolve(s: &str, loader_dir: &str) -> String {
    s.replace("@loader/", &format!("./{loader_dir}/"))
}

/// Resolve a *dependency/source* token: `@loader/x` → `<loader_dir>/x`, strip a
/// leading `./` (ninja deps are written without it).
fn dep_resolve(s: &str, loader_dir: &str) -> String {
    let s = s.replace("@loader/", &format!("{loader_dir}/"));
    s.strip_prefix("./").map(str::to_string).unwrap_or(s)
}

// ─────────────────────────── render ───────────────────────────

/// The source-listing functions the render depends on, injected so the pure logic
/// can be tested and so the real xtask can read the live working tree.
pub struct SrcFns<'a> {
    /// Existing files from a list (skip missing); paths already dep-resolved.
    pub srcs: &'a dyn Fn(&[String]) -> Vec<String>,
    /// All source files under a tree root (recursive, sorted, skipping build dirs).
    pub tree: &'a dyn Fn(&str) -> Vec<String>,
}

/// Filesystem-backed `SrcFns` rooted at `repo_root` (what the real build uses).
#[allow(clippy::type_complexity)] // impl-Trait type aliases are unstable; the tuple IS the API
pub fn fs_src_fns(
    repo_root: PathBuf,
) -> (
    impl Fn(&[String]) -> Vec<String>,
    impl Fn(&str) -> Vec<String>,
) {
    let r1 = repo_root.clone();
    let srcs = move |paths: &[String]| -> Vec<String> {
        paths
            .iter()
            .filter(|p| r1.join(p).exists())
            .map(|p| p.to_string())
            .collect()
    };
    let r2 = repo_root;
    let tree = move |root: &str| -> Vec<String> {
        let mut out = Vec::new();
        fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
            let Ok(rd) = std::fs::read_dir(dir) else {
                return;
            };
            for e in rd.flatten() {
                let p = e.path();
                let name = e.file_name();
                let name = name.to_string_lossy();
                if name == "target" || name == ".git" || name == "node_modules" {
                    continue;
                }
                if p.is_dir() {
                    walk(base, &p, out);
                } else if let Ok(rel) = p.strip_prefix(base) {
                    out.push(rel.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        walk(&r2, &r2.join(root), &mut out);
        out.sort();
        out
    };
    (srcs, tree)
}

fn stamp(s: &str) -> String {
    format!("dist/.ninja/{s}.stamp")
}

/// Emit one `stamp`-rule edge.
fn se(edges: &mut String, out: &str, deps: &[String], cmd: &str, desc: &str) {
    se_pooled(edges, out, deps, cmd, desc, None);
}

/// `se` with a ninja `pool` assignment. The pool must be declared once in the file.
fn se_pooled(
    edges: &mut String,
    out: &str,
    deps: &[String],
    cmd: &str,
    desc: &str,
    pool: Option<&str>,
) {
    edges.push_str(&format!("build {}: stamp", stamp(out)));
    for d in deps {
        edges.push(' ');
        edges.push_str(d);
    }
    edges.push_str(&format!("\n  cmd = {cmd}\n  desc = {desc}\n"));
    if let Some(p) = pool {
        edges.push_str(&format!("  pool = {p}\n"));
    }
    edges.push('\n');
}

/// Render the full ninja graph for `targets`. `loader_dir` is the scripts dir the
/// `@loader/` tokens resolve to (`scripts` in-tree for the parity test;
/// `third_party/loader/scripts` for the vendored build).
pub fn render(
    cfg: &Config,
    targets: &[String],
    loader_dir: &str,
    f: &SrcFns,
    flake_ref: &str,
) -> String {
    let ollama_keys = cfg.flavour_keys_for("ollama", targets);
    let active_oses = cfg.active_oses(targets);
    let xtask = cfg.xtask_cmd(flake_ref);

    let mut n = String::new();
    n.push_str("# Generated by `xtask gen-ninja` — do not edit by hand.\n");
    n.push_str(&format!(
        "# Make is the entrypoint; it calls `{xtask} build <target>`.\n\n"
    ));
    n.push_str("rule stamp\n  command = mkdir -p dist/.ninja && $cmd && touch $out\n  description = $desc\n\n");
    n.push_str("rule gen\n  command = $cmd\n  description = $desc\n\n");
    for (name, depth) in &cfg.pools {
        n.push_str(&format!("pool {name}\n  depth = {depth}\n\n"));
    }


    let mut edges = String::new();

    // deps from a list, dep-resolved + existence-filtered.
    let resolve_srcs = |list: &[String]| -> Vec<String> {
        let resolved: Vec<String> = list.iter().map(|s| dep_resolve(s, loader_dir)).collect();
        (f.srcs)(&resolved)
    };
    let tree_all = |roots: &[String]| -> Vec<String> {
        let mut out = Vec::new();
        for r in roots {
            out.extend((f.tree)(r));
        }
        out
    };
    // a leaf step: deps = dep-stamps + srcs + tree
    let emit_step = |edges: &mut String, s: &Step, target: Option<&str>| {
        let name = match target {
            Some(t) => format!("{}-{t}", s.name),
            None => s.name.clone(),
        };
        let mut deps: Vec<String> = s.deps.iter().map(|d| stamp(d)).collect();
        deps.extend(resolve_srcs(&s.src));
        deps.extend(tree_all(&s.src_tree));
        let tgt = target.unwrap_or("");
        let cmd = cmd_resolve(&s.cmd, loader_dir).replace("{target}", tgt);
        se_pooled(
            edges,
            &name,
            &deps,
            &cmd,
            &s.desc.replace("{target}", tgt),
            s.pool.as_deref(),
        );
    };
    let srcgroup = |name: &Option<String>| -> Vec<String> {
        match name {
            Some(g) => resolve_srcs(cfg.srcgroups.get(g).map(|v| v.as_slice()).unwrap_or(&[])),
            None => Vec::new(),
        }
    };

    // 1. leaf steps — generic over [[step]] (a per="target" step is expanded over every
    // target). Order in the file is irrelevant; ninja resolves by the explicit dep graph.
    let mut step_stamps: Vec<(String, Vec<String>)> = Vec::new(); // (step name, its stamps)
    for s in &cfg.steps {
        if s.per.as_deref() == Some("target") {
            let mut ss = Vec::new();
            for t in targets {
                emit_step(&mut edges, s, Some(t));
                ss.push(stamp(&format!("{}-{t}", s.name)));
            }
            step_stamps.push((s.name.clone(), ss));
        } else {
            emit_step(&mut edges, s, None);
            step_stamps.push((s.name.clone(), vec![stamp(&s.name)]));
        }
    }

    // 2. components — group 1 then group 2, in file order within each group.
    let mut comp_stamps: Vec<String> = Vec::new();
    for group in [1u8, 2u8] {
        for c in cfg.components.iter().filter(|c| c.group == group) {
            emit_component(
                &mut edges,
                c,
                cfg,
                targets,
                &ollama_keys,
                &active_oses,
                loader_dir,
                &srcgroup,
                &tree_all,
                &mut comp_stamps,
            );
        }
    }

    // 3. components manifest edge
    se(
        &mut edges,
        "components",
        &comp_stamps,
        &format!("{xtask} components-manifest"),
        "components manifest",
    );

    // 4. bundle per target: stamps + tree(src_tree) + srcs(src)
    let b = &cfg.bundle;
    let mut bundle_stamps = Vec::new();
    for t in targets {
        let mut deps: Vec<String> = b.deps.iter().map(|d| stamp(d)).collect();
        deps.extend(tree_all(&b.src_tree));
        deps.extend(resolve_srcs(&b.src));
        let cmd = cmd_resolve(&b.cmd, loader_dir).replace("{target}", t);
        se(
            &mut edges,
            &format!("bundle-{t}"),
            &deps,
            &cmd,
            &b.desc.replace("{target}", t),
        );
        bundle_stamps.push(stamp(&format!("bundle-{t}")));
    }

    // 5. artifacts (gen edges): bundles + step-stamps + srcs(src) + tree(src_tree)
    for a in &cfg.artifacts {
        let mut deps: Vec<String> = Vec::new();
        if a.deps_bundles {
            deps.extend(bundle_stamps.iter().cloned());
        }
        deps.extend(a.deps_steps.iter().map(|s| stamp(s)));
        deps.extend(resolve_srcs(&a.src));
        deps.extend(tree_all(&a.src_tree));
        edges.push_str(&format!(
            "build {}: gen {}\n  cmd = {}\n  desc = {}\n\n",
            a.out,
            deps.join(" "),
            cmd_resolve(&a.cmd, loader_dir),
            a.desc
        ));
    }

    // 6. phony aliases — derived from the manifest, not a fixed set. Each step (+ its
    // per-target variants), the components manifest, each bundle + `bundles`, each artifact,
    // and `all` (the default artifact, else the first).
    for (name, ss) in &step_stamps {
        if ss.len() == 1 && ss[0] == stamp(name) {
            edges.push_str(&format!("build {name}: phony {}\n", ss[0]));
        } else {
            for (t, st) in targets.iter().zip(ss.iter()) {
                edges.push_str(&format!("build {name}-{t}: phony {st}\n"));
            }
            // both the `{name}` and the pluralized `{name}s` aggregate (back-compat: a
            // per-target step's "build them all" alias was historically pluralized, e.g.
            // `runtimes`); harmless for names that don't read as plurals.
            edges.push_str(&format!("build {name}: phony {}\n", ss.join(" ")));
            edges.push_str(&format!("build {name}s: phony {}\n", ss.join(" ")));
        }
    }
    edges.push_str(&format!(
        "build components: phony {}\n",
        stamp("components")
    ));
    for t in targets {
        edges.push_str(&format!(
            "build bundle-{t}: phony {}\n",
            stamp(&format!("bundle-{t}"))
        ));
    }
    edges.push_str(&format!(
        "build bundles: phony {}\n",
        bundle_stamps.join(" ")
    ));
    for a in &cfg.artifacts {
        edges.push_str(&format!("build {}: phony {}\n", a.name, a.out));
    }
    let all_artifact = cfg
        .artifacts
        .iter()
        .find(|a| a.default)
        .or_else(|| cfg.artifacts.first());
    if let Some(a) = all_artifact {
        edges.push_str(&format!("build all: phony {}\n", a.out));
    }
    if let Some(a) = cfg.artifacts.iter().find(|a| a.default) {
        edges.push_str(&format!("default {}\n", a.name));
    }

    n.push_str(&edges);
    n
}

/// A component edge joins the `dmg` pool when the product declared one (`[pools] dmg = N`)
/// and the packed artifact is a mac disk image: `mkDmg` runs a KVM VM whose whole guest RAM
/// counts as host RSS, so several multi-GiB packers running at ninja's default width
/// (cores+2) overrun a CI container. Without `[pools]` the graph is unchanged.
fn comp_pool(pools: &BTreeMap<String, u32>, out: &str) -> Option<&'static str> {
    if out.ends_with(".dmg") && pools.contains_key("dmg") {
        Some("dmg")
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_component(
    edges: &mut String,
    c: &Component,
    cfg: &Config,
    targets: &[String],
    ollama_keys: &[String],
    active_oses: &[&'static str],
    loader_dir: &str,
    srcgroup: &dyn Fn(&Option<String>) -> Vec<String>,
    tree_all: &dyn Fn(&[String]) -> Vec<String>,
    comp_stamps: &mut Vec<String>,
) {
    // common dep tail: src_stamp + srcgroup + src_extra + src_tree
    let tail = |inst: Option<&str>| -> Vec<String> {
        let mut d = Vec::new();
        if let Some(ss) = &c.src_stamp {
            d.push(stamp(&ss.replace("{target}", inst.unwrap_or(""))));
        }
        d.extend(srcgroup(&c.srcgroup));
        d.extend(c.src_extra.iter().map(|s| dep_resolve(s, loader_dir)));
        d.extend(tree_all(&c.src_tree));
        d
    };
    let comp_cmd = |attr: &str, out: &str| {
        cmd_resolve(
            &format!("@loader/nix-component.sh {attr} {out}"),
            loader_dir,
        )
    };

    match c.per.as_str() {
        "shared" if c.builder == "pack" => {
            // ow-assets win-dir pack: explicit cmd/stamp/desc.
            let sname = c.stamp.clone().unwrap();
            let mut deps = Vec::new();
            if let Some(ss) = &c.src_stamp {
                deps.push(stamp(ss));
            }
            deps.extend(srcgroup(&c.srcgroup));
            se(
                edges,
                &sname,
                &deps,
                &cmd_resolve(c.cmd.as_ref().unwrap(), loader_dir),
                c.desc.as_ref().unwrap(),
            );
            comp_stamps.push(stamp(&sname));
        }
        "shared" if c.builder == "import-build" => {
            // ow-assets sqfs (always) / dmg (only if that OS built). shared_os=linux
            // is the canonical always-present format.
            let os = c.shared_os.as_deref().unwrap_or("linux");
            if os != "linux" && !active_oses.contains(&os) {
                return;
            }
            let sname = c.stamp.clone().unwrap();
            let store = c.store_name.clone().unwrap();
            let src_dir = c.src_dir.clone().unwrap();
            let attr = c.attr.clone().unwrap();
            let out = c.out.clone().unwrap();
            let mut deps = Vec::new();
            if let Some(ss) = &c.src_stamp {
                deps.push(stamp(ss));
            }
            deps.extend(srcgroup(&c.srcgroup));
            let cmd = cmd_resolve(
                &format!("@loader/import-build-component.sh {store} {src_dir} {attr} {out}"),
                loader_dir,
            );
            se_pooled(
                edges,
                &sname,
                &deps,
                &cmd,
                c.desc.as_ref().unwrap(),
                comp_pool(&cfg.pools, &out),
            );
            comp_stamps.push(stamp(&sname));
        }
        "target" => {
            for t in targets {
                let os = cfg.os_of(t);
                let Some(fmt) = c.format.get(os) else {
                    continue;
                };
                let attr = fmt.attr.replace("{target}", t);
                let out = format!("dist/components/{}-{t}.{}", c.name, fmt.ext);
                let sname = format!("comp-{}-{t}", c.name);
                let cmd = match c.builder.as_str() {
                    "import-build" => {
                        let store = c.store_name.as_ref().unwrap().replace("{target}", t);
                        let src_dir = c.src_dir.as_ref().unwrap().replace("{target}", t);
                        cmd_resolve(
                            &format!(
                                "@loader/import-build-component.sh {store} {src_dir} {attr} {out}"
                            ),
                            loader_dir,
                        )
                    }
                    _ => comp_cmd(&attr, &out),
                };
                se_pooled(
                    edges,
                    &sname,
                    &tail(Some(t)),
                    &cmd,
                    &fmt.desc.replace("{target}", t),
                    comp_pool(&cfg.pools, &out),
                );
                comp_stamps.push(stamp(&sname));
            }
        }
        "flavour" => {
            let keys = if c.flavour.as_deref() == Some("ollama") {
                ollama_keys.to_vec()
            } else {
                cfg.flavour_keys_for(c.flavour.as_deref().unwrap_or(""), targets)
            };
            for k in &keys {
                let os = cfg.os_of(k);
                let Some(fmt) = c.format.get(os) else {
                    continue;
                };
                let attr = fmt.attr.replace("{key}", k);
                let out = format!("dist/components/{}-{k}.{}", c.name, fmt.ext);
                let sname = format!("comp-{}-{k}", c.name);
                se_pooled(
                    edges,
                    &sname,
                    &tail(None),
                    &comp_cmd(&attr, &out),
                    &fmt.desc.replace("{key}", k),
                    comp_pool(&cfg.pools, &out),
                );
                comp_stamps.push(stamp(&sname));
            }
        }
        "shared-os" => {
            for os in ["linux", "mac", "win"] {
                if !active_oses.contains(&os) {
                    continue;
                }
                let Some(fmt) = c.format.get(os) else {
                    continue;
                };
                let sname = fmt.stamp.clone().unwrap();
                let out = fmt.out.clone().unwrap();
                se_pooled(
                    edges,
                    &sname,
                    &tail(None),
                    &comp_cmd(&fmt.attr, &out),
                    &fmt.desc,
                    comp_pool(&cfg.pools, &out),
                );
                comp_stamps.push(stamp(&sname));
            }
        }
        other => panic!("loader.toml component {}: unsupported per={other}", c.name),
    }
}

/// Render the Makefile from `loader.toml [make]`. Generic preamble (TARGET/PLATFORMS
/// knobs keyed by `[targets].select_env`, the nix-develop guard, the XTASK wrapper) +
/// one rule per `[[make.target]]` + a `help` target. Committed so `make` can trigger
/// xtask, but regenerated by `xtask gen-makefile` (the source of truth is loader.toml).
pub fn render_makefile(cfg: &Config, flake_ref: &str) -> Result<String, String> {
    let make = cfg
        .make
        .as_ref()
        .ok_or("loader.toml has no [make] section")?;
    let xtask = cfg.xtask_cmd(flake_ref);
    let select_env = cfg
        .targets
        .select_env
        .as_deref()
        .unwrap_or("PLANAI_PLATFORMS");
    let mut m = String::new();
    m.push_str(&format!(
        "# {} — pipeline entrypoints. GENERATED by `xtask gen-makefile` from loader.toml — do not edit by hand.\n",
        cfg.manifest.product
    ));
    m.push_str("# Run inside `nix develop` (the build leg). TARGET defaults to the host.\n");
    m.push_str("TARGET ?=\n");
    m.push_str(&format!(
        "ifneq ($(TARGET),)\nexport {select_env} ?= $(TARGET)\nendif\n\n"
    ));
    m.push_str("# Subset the build to specific platforms instead of the lock's full set, e.g.\n");
    m.push_str("#   make image PLATFORMS=linux-x64\n");
    m.push_str(&format!(
        "PLATFORMS ?= $(TARGET)\nexport {select_env} = $(PLATFORMS)\n\n"
    ));

    // nix-develop guard (every target except the excluded ones needs the devshell).
    let excl = make.guard_exclude.join(" ");
    m.push_str("# --- nix develop guard ------------------------------------------------------\n");
    m.push_str(&format!(
        "GUARDED := $(filter-out {excl},$(or $(MAKECMDGOALS),{}))\n",
        make.default_goal
    ));
    m.push_str("ifneq ($(GUARDED),)\n");
    m.push_str(&format!("ifndef {}\n", make.devshell_var));
    m.push_str("$(error not in the devshell — run 'nix develop' first, or 'nix develop --command make $(MAKECMDGOALS)')\n");
    m.push_str("endif\nendif\n\n");

    // XTASK wrapper — '#' starts a Make comment, so escape it in the flake attr. FLAKE is the
    // flake location (relative to REPO_ROOT) for recipes that `nix build $(FLAKE)\#<attr>`
    // directly (e.g. devshell-image); it lets the flake live at the root or a subdir.
    m.push_str(
        "# Artifact builds go through ninja via the xtask orchestrator (built offline by nix).\n",
    );
    m.push_str(&format!("FLAKE := {flake_ref}\n"));
    m.push_str(&format!("XTASK := {}\n\n", xtask.replace('#', "\\#")));

    // .PHONY for every phony target + help.
    let mut phony: Vec<&str> = make
        .targets
        .iter()
        .filter(|t| t.phony)
        .map(|t| t.name.as_str())
        .collect();
    phony.push("help");
    m.push_str(&format!(".PHONY: {}\n\n", phony.join(" ")));

    for t in &make.targets {
        let deps = if t.deps.is_empty() {
            String::new()
        } else {
            format!(" {}", t.deps.join(" "))
        };
        let help = if t.help.is_empty() {
            String::new()
        } else {
            format!(" ## {}", t.help)
        };
        m.push_str(&format!("{}:{deps}{help}\n", t.name));
        for line in &t.recipe {
            m.push('\t');
            m.push_str(line);
            m.push('\n');
        }
        m.push('\n');
    }

    // help: list documented targets (## comments), like the hand-written Makefile.
    m.push_str("help: ## list targets\n");
    m.push_str("\t@grep -hE '^[a-z-]+:.*?## ' $(MAKEFILE_LIST) | sort | \\\n");
    m.push_str(
        "\t  awk 'BEGIN{FS=\":.*?## \"}{printf \"  \\033[36m%-14s\\033[0m %s\\n\", $$1, $$2}'\n",
    );
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The project repo root (this crate lives at third_party/loader/crates/loader-engine).
    fn repo_root() -> Option<PathBuf> {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../../..")
            .canonicalize()
            .ok()?;
        root.join("loader.toml").is_file().then_some(root)
    }

    /// The engine is project-agnostic: it reads whichever consumer's loader.toml is
    /// present (HilbertRaum, plan-ai-usb, …), so assert shape, not a specific product.
    #[test]
    fn parses_loader_toml() {
        let Some(root) = repo_root() else {
            eprintln!("skipping: project loader.toml not present (standalone submodule checkout)");
            return;
        };
        let txt = std::fs::read_to_string(root.join("loader.toml")).unwrap();
        let cfg = parse(&txt).expect("loader.toml parses");
        assert!(!cfg.manifest.product.is_empty(), "product must be set");
        assert!(!cfg.targets.known.is_empty(), "at least one known target");
        assert!(!cfg.components.is_empty(), "at least one component");
    }

    /// Drop a top-level `[pools]` table and any `[[step]].pool` key, so a product that
    /// declares either can still prove the graph it rendered before pools existed is
    /// byte-for-byte unchanged.
    fn without_pools(txt: &str) -> String {
        let mut out = String::new();
        let mut skipping = false;
        for line in txt.lines() {
            let t = line.trim();
            if t.starts_with('[') {
                skipping = t == "[pools]";
            }
            let step_pool = t.starts_with("pool") && t.contains('=');
            if !skipping && !step_pool {
                out.push_str(line);
                out.push('\n');
            }
        }
        out
    }

    /// `[pools]` caps how many of a pool's edges ninja runs at once. The memory-heavy mac
    /// `.dmg` packers declare one (`dmg = 1`): each runs a KVM VM whose whole guest RAM is
    /// host RSS, so at ninja's default width several multi-GiB VMs overrun a CI container
    /// and get SIGKILLed (exit 137). A declared `dmg` pool must be emitted once and attached
    /// to every `.dmg` component edge; with no `[pools]` the graph must stay unchanged.
    #[test]
    fn dmg_pool_bounds_packer_concurrency() {
        let Some(root) = repo_root() else {
            eprintln!("skipping: project tree not present");
            return;
        };
        let txt = std::fs::read_to_string(root.join("loader.toml")).unwrap();
        let parsed = parse(&txt).unwrap();
        let Some(target) = parsed
            .targets
            .known
            .iter()
            .find(|t| parsed.os_of(t) == "mac")
            .cloned()
        else {
            eprintln!("skipping: no mac target in this product's loader.toml");
            return;
        };
        let (srcs, tree) = fs_src_fns(root.clone());
        let f = SrcFns {
            srcs: &srcs,
            tree: &tree,
        };
        let render_txt = |t: &str| {
            let cfg = parse(t).unwrap();
            render(
                &cfg,
                std::slice::from_ref(&target),
                "third_party/loader/scripts",
                &f,
                ".",
            )
        };

        let plain = render_txt(&without_pools(&txt));
        assert!(
            !plain.contains("  pool = "),
            "no [pools] declared ⇒ no edge may carry a pool"
        );

        let pooled_txt = format!("{}\n[pools]\ndmg = 1\n", without_pools(&txt));
        let pooled = render_txt(&pooled_txt);
        assert!(
            pooled.contains("pool dmg\n  depth = 1\n"),
            "declared pool must be emitted with its depth"
        );
        let mut dmg_edges = 0usize;
        for block in pooled.split("\n\n") {
            let pooled_edge = block.contains("  pool = dmg");
            if pooled_edge {
                assert!(
                    block.contains(".dmg"),
                    "a non-`.dmg` edge joined the dmg pool:\n{block}"
                );
                dmg_edges += 1;
            }
        }
        assert!(
            dmg_edges >= 2,
            "expected the mac dmg components to join the pool, got {dmg_edges}"
        );
    }

    /// `[[step]].pool` bounds how many instances of a memory-heavy leaf step ninja runs at
    /// once. The open-webui wheel (`npm ci` + vite build of 1598 svelte modules) and each
    /// portable-runtime install are multi-GiB node/python processes; at ninja's default
    /// width they overlap with the packers and each other and the kernel SIGKILLs the
    /// largest one (job 8814: `build-openwebui.sh: line 26: 73167 Killed` at the 18 GiB
    /// cgroup ceiling). A step that names a declared pool must attach it to every stamp
    /// edge it expands to (per-target steps included); steps without `pool` stay unchanged.
    #[test]
    fn step_pool_bounds_heavy_steps() {
        let Some(root) = repo_root() else {
            eprintln!("skipping: project tree not present");
            return;
        };
        let txt = std::fs::read_to_string(root.join("loader.toml")).unwrap();
        let target = parse(&txt)
            .unwrap()
            .targets
            .known
            .first()
            .expect("a known target")
            .clone();

        // One pooled single-instance step and one pooled per-target step, appended to the
        // product's own loader.toml so the test tracks whatever graph this consumer emits.
        let txt = format!(
            "{}\n[pools]\nheavy = 1\n\
             [[step]]\nname = \"pooledstep\"\ncmd = \"./scripts/noop.sh\"\ndesc = \"pooled\"\npool = \"heavy\"\n\
             [[step]]\nname = \"perstep\"\nper = \"target\"\ncmd = \"./scripts/noop.sh\"\ndesc = \"per {target}\"\npool = \"heavy\"\n",
            without_pools(&txt)
        );
        let cfg = parse(&txt).expect("loader.toml with a step pool parses");
        let (srcs, tree) = fs_src_fns(root.clone());
        let f = SrcFns {
            srcs: &srcs,
            tree: &tree,
        };
        let g = render(
            &cfg,
            std::slice::from_ref(&target),
            "third_party/loader/scripts",
            &f,
            ".",
        );

        assert!(
            g.contains("pool heavy\n  depth = 1\n"),
            "declared pool must be emitted with its depth"
        );
        let block_for = |out: &str| -> String {
            let needle = format!("build dist/.ninja/{out}.stamp:");
            let start = g
                .find(&needle)
                .unwrap_or_else(|| panic!("no edge for {out}"));
            let rest = &g[start..];
            rest.split("\n\n").next().unwrap().to_string()
        };
        let pooled = block_for("pooledstep");
        assert!(
            pooled.contains("  pool = heavy"),
            "a pooled step must join its pool:\n{pooled}"
        );
        let per = block_for(&format!("perstep-{target}"));
        assert!(
            per.contains("  pool = heavy"),
            "every per-target instance of a pooled step must join its pool:\n{per}"
        );
        assert!(
            !block_for("app").contains("  pool = "),
            "a step that declares no pool must not join one"
        );

        // A pool name that `[pools]` does not declare is a config error, not a ninja
        // "unknown pool name" at build time.
        let bad = format!(
            "{}\n[[step]]\nname = \"bad\"\ncmd = \"./scripts/noop.sh\"\ndesc = \"bad\"\npool = \"heavy\"\n",
            without_pools(&txt)
        );
        let bad_cfg = parse(&bad).expect("parses; validation is a separate step");
        let err = bad_cfg
            .validate()
            .expect_err("an undeclared step pool must be rejected");
        assert!(
            err.contains("heavy"),
            "the error must name the undeclared pool, got: {err}"
        );
    }

    /// Structural soundness of the rendered graph (robust — no dependency on a
    /// freshly-regenerated, gitignored build.ninja, nor on a specific product): the engine
    /// renders the project's loader.toml for its first known target without panic, into a
    /// well-formed ninja graph — the rules + a trailing `default` line, the components/bundle
    /// edges, the loader-vs-project script prefixing, no duplicate `build` outputs, and every
    /// `stamp`-edge dependency has a producing edge.
    #[test]
    fn renders_sound_graph() {
        let Some(root) = repo_root() else {
            eprintln!("skipping: project tree not present");
            return;
        };
        let cfg = parse(&std::fs::read_to_string(root.join("loader.toml")).unwrap()).unwrap();
        let target = cfg.targets.known.first().expect("a known target").clone();
        let (srcs, tree) = fs_src_fns(root.clone());
        let f = SrcFns {
            srcs: &srcs,
            tree: &tree,
        };
        let g = render(
            &cfg,
            std::slice::from_ref(&target),
            "third_party/loader/scripts",
            &f,
            ".",
        );

        assert!(
            g.contains("rule stamp") && g.contains("rule gen"),
            "missing rules"
        );
        assert!(
            g.trim_end().lines().last().unwrap().starts_with("default "),
            "missing/!last `default` line"
        );
        // representative edges, derived from the chosen target rather than a fixed product
        for needle in [
            "build dist/.ninja/components.stamp:".to_string(),
            format!("build dist/.ninja/bundle-{target}.stamp:"),
            "third_party/loader/scripts/".to_string(), // loader-script prefix applied
            "./scripts/".to_string(),                  // project scripts stay ./scripts
        ] {
            assert!(g.contains(&needle), "rendered graph missing: {needle}");
        }
        // collect declared outputs; no duplicates, and every stamp dep is produced.
        let mut outputs = std::collections::HashSet::new();
        for line in g.lines().filter(|l| l.starts_with("build ")) {
            let head = line.trim_start_matches("build ").split(':').next().unwrap();
            for out in head.split_whitespace() {
                assert!(
                    outputs.insert(out.to_string()),
                    "duplicate build output: {out}"
                );
            }
        }
        for line in g
            .lines()
            .filter(|l| l.starts_with("build ") && l.contains(": stamp"))
        {
            let after = line.split(": stamp").nth(1).unwrap_or("");
            for dep in after.split_whitespace().filter(|d| d.ends_with(".stamp")) {
                assert!(outputs.contains(dep), "stamp dep with no producer: {dep}");
            }
        }
    }
}
