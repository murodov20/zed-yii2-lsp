//! The project model: Yii roots, applications, their components and aliases.
//!
//! Built by static analysis only (see [`crate::eval`]); project PHP is never run.

use crate::eval::{is_vendor_path, normalize, AliasCall, AppCreation, Evaluator, Origin, PhpArray, Value};
use crate::glob;
use crate::index::{Autoload, ClassIndex};
use crate::php::{self, NameScope};
use crate::settings::{AppSettings, Settings, SETTINGS_FILE};
use crate::version::{self, FileVersion, VersionSet};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const ROOT_SCAN_DEPTH: usize = 5;
const ENTRY_SCAN_DEPTH: usize = 4;
const PARENT_SCAN_LEVELS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AppKind {
    Web,
    Console,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ComponentSource {
    /// Built into the application class (`coreComponents()`), not configured.
    Core,
    /// From the application config.
    Config,
    /// From `.yii2-lsp.json` / initialization options.
    Settings,
    /// Reported by PHP when running the entry script (`php.enabled`).
    Runtime,
}

#[derive(Clone, Debug, Serialize)]
pub struct Component {
    pub id: String,
    /// Fully qualified class, when known.
    pub class: Option<String>,
    pub source: ComponentSource,
    /// Where the component is configured (the array key in the config file).
    pub origin: Option<Origin>,
    /// Only present when an undecided condition holds (e.g. `if (YII_ENV_DEV)`).
    pub conditional: bool,
    /// `user` component: the identity class.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity_class: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Alias {
    /// Resolved filesystem path (or URL for `@web`), when known.
    pub value: Option<String>,
    pub origin: Option<Origin>,
    pub source: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct App {
    pub name: String,
    pub kind: AppKind,
    pub class: String,
    /// "entry-script", "template:basic", "template:advanced" or "settings".
    pub discovered_by: String,
    pub entry: Option<PathBuf>,
    pub base_path: Option<PathBuf>,
    pub config_files: Vec<PathBuf>,
    /// Files under these directories belong to this application.
    pub paths: Vec<PathBuf>,
    pub components: BTreeMap<String, Component>,
    pub aliases: BTreeMap<String, Alias>,
    pub missing_files: Vec<PathBuf>,
    pub notes: Vec<String>,
    /// The merged application config, as read statically.
    #[serde(skip)]
    pub config: PhpArray,
}

#[derive(Clone, Debug, Serialize)]
pub struct Root {
    pub path: PathBuf,
    /// Where generated files of this project go:
    /// `<workspace folder>/.zed/.yii2-lsp/<project>/`.
    pub stub_dir: PathBuf,
    pub versions: VersionSet,
    pub enabled: bool,
    pub apps: Vec<App>,
    #[serde(skip)]
    pub settings: Settings,
    pub notes: Vec<String>,
    /// Classes of the project and (on demand) of `vendor/`.
    #[serde(skip)]
    pub index: Arc<ClassIndex>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Workspace {
    pub folders: Vec<PathBuf>,
    pub roots: Vec<Root>,
    /// Files whose change should trigger a rebuild (includes missing ones).
    #[serde(skip)]
    pub dependencies: BTreeSet<PathBuf>,
    pub errors: Vec<String>,
}

/// What we know about one file.
#[derive(Clone, Debug)]
pub struct FileContext<'a> {
    pub version: FileVersion,
    pub root: Option<&'a Root>,
    pub apps: Vec<&'a App>,
    pub reason: String,
}

impl Workspace {
    pub fn build(folders: &[PathBuf], base: &Settings) -> Workspace {
        let mut ws = Workspace { folders: folders.iter().map(|f| normalize(f)).collect(), ..Default::default() };
        let mut root_dirs = BTreeSet::new();
        for folder in &ws.folders {
            root_dirs.extend(version::find_roots(folder, ROOT_SCAN_DEPTH));
            // A folder opened below the project root (e.g. `frontend/`).
            let mut cur = folder.parent();
            for _ in 0..PARENT_SCAN_LEVELS {
                let Some(dir) = cur else { break };
                if dir.join("composer.json").is_file() {
                    root_dirs.insert(dir.to_path_buf());
                    break;
                }
                cur = dir.parent();
            }
        }
        // Settings from the workspace folders themselves.
        let mut folder_settings = base.clone();
        for folder in &ws.folders {
            ws.dependencies.insert(folder.join(SETTINGS_FILE));
            match Settings::load_dir(folder) {
                Some(Ok(s)) => folder_settings = folder_settings.overlay(&s),
                Some(Err(e)) => ws.errors.push(e),
                None => {}
            }
        }
        let mut used_slugs = BTreeSet::new();
        for dir in root_dirs {
            ws.dependencies.insert(dir.join("composer.json"));
            ws.dependencies.insert(dir.join("composer.lock"));
            ws.dependencies.insert(dir.join(SETTINGS_FILE));
            let mut settings = folder_settings.clone();
            if !ws.folders.contains(&dir) {
                match Settings::load_dir(&dir) {
                    Some(Ok(s)) => settings = settings.overlay(&s),
                    Some(Err(e)) => ws.errors.push(e),
                    None => {}
                }
            }
            let stub_dir = crate::feat::stubs::project_dir(&ws.folders, &dir, &used_slugs);
            used_slugs.insert(stub_dir.clone());
            let root = build_root(&dir, stub_dir, settings, &mut ws.dependencies);
            ws.roots.push(root);
        }
        ws
    }

    pub fn has_yii2(&self) -> bool {
        self.roots.iter().any(|r| r.enabled && r.versions.yii2)
    }

    pub fn nearest_root(&self, path: &Path) -> Option<&Root> {
        self.roots.iter().filter(|r| path.starts_with(&r.path)).max_by_key(|r| r.path.components().count())
    }

    /// Decides whether Yii 2 features may run in `path` and with which apps.
    pub fn context_for(&self, path: &Path, text: &str) -> FileContext<'_> {
        let path = normalize(path);
        let unknown = |reason: &str| FileContext {
            version: FileVersion::Unknown,
            root: None,
            apps: vec![],
            reason: reason.to_string(),
        };
        let Some(root) = self.nearest_root(&path) else {
            return unknown("no composer.json or Yii framework found above this file");
        };
        if !root.enabled {
            return FileContext { root: Some(root), ..unknown("disabled in settings") };
        }
        let rels = self.relative_paths(root, &path);
        let s = &root.settings;
        if s.exclude.iter().any(|g| rels.iter().any(|r| glob::matches(g, r))) {
            return FileContext { root: Some(root), ..unknown("excluded in settings") };
        }
        if !s.include.is_empty() && !s.include.iter().any(|g| rels.iter().any(|r| glob::matches(g, r))) {
            return FileContext { root: Some(root), ..unknown("not in settings `include`") };
        }
        let rel_in_root = path.strip_prefix(&root.path).unwrap_or(&path);
        if is_vendor_path(rel_in_root) {
            return FileContext { root: Some(root), ..unknown("dependency code (vendor)") };
        }
        let mut version = None;
        let mut reason = String::new();
        for (glob_pat, v) in &s.version_overrides {
            if rels.iter().any(|r| glob::matches(glob_pat, r)) {
                if let Some(fv) = FileVersion::parse(v) {
                    version = Some(fv);
                    reason = format!("versionOverrides: {glob_pat}");
                }
            }
        }
        let version = match version {
            Some(v) => v,
            None => {
                let signals = version::file_signals(text);
                let mut v = version::classify(&root.versions, &signals);
                reason = format!("root {} uses {}", root.path.display(), describe(&root.versions));
                if v == FileVersion::Yii2 && !signals.yii2 && in_yii1_protected_dir(root, &path) {
                    v = FileVersion::Unknown;
                    reason = "inside a Yii 1 `protected/` application".into();
                }
                v
            }
        };
        let apps = if version.allows_yii2() { root.apps_for(&path) } else { vec![] };
        FileContext { version, root: Some(root), apps, reason }
    }

    fn relative_paths(&self, root: &Root, path: &Path) -> Vec<String> {
        let mut out = Vec::new();
        for base in std::iter::once(&root.path).chain(self.folders.iter()) {
            if let Ok(rel) = path.strip_prefix(base) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
        out
    }
}

fn describe(v: &VersionSet) -> String {
    let mut parts = vec![];
    if v.yii1 {
        parts.push("Yii 1");
    }
    if v.yii2 {
        parts.push("Yii 2");
    }
    if v.yii3 {
        parts.push("Yii 3");
    }
    if parts.is_empty() {
        "no Yii".into()
    } else {
        parts.join(" + ")
    }
}

fn in_yii1_protected_dir(root: &Root, path: &Path) -> bool {
    let mut cur = path.parent();
    while let Some(dir) = cur {
        if !dir.starts_with(&root.path) {
            break;
        }
        if dir.file_name().map(|n| n == "protected").unwrap_or(false) && dir.join("config/main.php").is_file() {
            return true;
        }
        cur = dir.parent();
    }
    false
}

impl Root {
    /// Applications a file belongs to: the ones with the most specific
    /// matching path. Files outside every app path (e.g. root-level tests)
    /// get all applications of the root.
    pub fn apps_for(&self, path: &Path) -> Vec<&App> {
        let mut best = 0usize;
        let mut found: Vec<&App> = vec![];
        for app in &self.apps {
            let depth = app.paths.iter().filter(|p| path.starts_with(p)).map(|p| p.components().count()).max();
            match depth {
                Some(d) if d > best => {
                    best = d;
                    found = vec![app];
                }
                Some(d) if d == best => found.push(app),
                _ => {}
            }
        }
        if found.is_empty() {
            self.apps.iter().collect()
        } else {
            found
        }
    }
}

fn build_root(dir: &Path, stub_dir: PathBuf, settings: Settings, deps: &mut BTreeSet<PathBuf>) -> Root {
    let versions = version::detect_root_versions(dir);
    let enabled = settings.enabled.unwrap_or(true);
    let mut root = Root {
        path: dir.to_path_buf(),
        stub_dir,
        versions,
        enabled,
        apps: vec![],
        settings,
        notes: vec![],
        index: Arc::new(ClassIndex::default()),
    };
    if !root.enabled || !root.versions.yii2 {
        return root;
    }
    let ext_aliases = read_extension_aliases(dir, deps);

    let mut apps = discover_from_entry_scripts(&root, deps);
    if apps.is_empty() {
        apps = discover_from_templates(&root, deps);
    }
    // Settings: replace same-name apps, add the rest.
    for app_settings in root.settings.applications.clone() {
        let app = app_from_settings(&root, &app_settings, deps);
        apps.retain(|a| a.name != app.name);
        apps.push(app);
    }
    if apps.is_empty() {
        root.notes.push("no application found (library mode): only Yii core knowledge is used".into());
    }
    let php = root.settings.php_settings();
    if php.enabled {
        crate::runtime::enrich(&root.stub_dir, &mut apps, &php, &mut root.notes);
    }
    for app in &mut apps {
        for (name, alias) in &ext_aliases {
            app.aliases.entry(name.clone()).or_insert_with(|| alias.clone());
        }
        for (name, value) in &root.settings.aliases {
            let p = if Path::new(value).is_absolute() { PathBuf::from(value) } else { dir.join(value) };
            app.aliases.insert(
                name.clone(),
                Alias {
                    value: Some(normalize(&p).to_string_lossy().into_owned()),
                    origin: None,
                    source: "settings".into(),
                },
            );
        }
        for (id, class) in &root.settings.components {
            let c = app.components.entry(id.clone()).or_insert_with(|| Component {
                id: id.clone(),
                class: None,
                source: ComponentSource::Settings,
                origin: None,
                conditional: false,
                identity_class: None,
            });
            c.class = Some(class.trim_start_matches('\\').to_string());
            c.source = ComponentSource::Settings;
        }
        resolve_alias_chains(&mut app.aliases);
        app.kind = match app.kind {
            AppKind::Unknown => resolve_app_kind(&app.class, &app.aliases, dir),
            k => k,
        };
        add_core_components(app);
    }
    dedupe_names(&mut apps);
    root.apps = apps;
    let mut autoload = Autoload::read(dir);
    for app in &root.apps {
        let aliases: BTreeMap<String, String> =
            app.aliases.iter().filter_map(|(k, a)| Some((k.clone(), a.value.clone()?))).collect();
        autoload.add_alias_roots(&aliases);
    }
    root.index = Arc::new(ClassIndex::build(dir, autoload));
    root
}

// ---------------------------------------------------------------------------
// Discovery

fn env_constants(ev: &mut Evaluator, settings: &Settings) {
    for (k, v) in &settings.env {
        let value = match v {
            serde_json::Value::String(s) => Value::Str(s.clone()),
            serde_json::Value::Bool(b) => Value::Bool(*b),
            serde_json::Value::Number(n) if n.is_i64() => Value::Int(n.as_i64().unwrap()),
            _ => continue,
        };
        ev.define(k, value);
    }
    if let Some(Value::Str(env)) = ev.out.constants.get("YII_ENV").cloned() {
        ev.define("YII_ENV_PROD", Value::Bool(env == "prod"));
        ev.define("YII_ENV_DEV", Value::Bool(env == "dev"));
        ev.define("YII_ENV_TEST", Value::Bool(env == "test"));
    }
}

/// Finds web and console entry scripts and evaluates them.
fn discover_from_entry_scripts(root: &Root, deps: &mut BTreeSet<PathBuf>) -> Vec<App> {
    let mut candidates = vec![];
    find_entry_candidates(&root.path, 0, &mut candidates);
    let mut apps = vec![];
    for entry in candidates {
        deps.insert(entry.clone());
        let Ok(src) = std::fs::read_to_string(&entry) else { continue };
        if !src.contains("Application") && !src.contains("new ") {
            continue;
        }
        let mut ev = Evaluator::new(&root.path);
        env_constants(&mut ev, &root.settings);
        ev.out.dependencies.insert(entry.clone());
        ev.eval_source(&entry, &src);
        let out = std::mem::take(&mut ev.out);
        deps.extend(out.dependencies.iter().cloned());
        for creation in &out.apps {
            apps.push(app_from_creation(
                root,
                creation,
                Some(&entry),
                &out.aliases,
                &out.dependencies,
                &out.missing,
                "entry-script",
            ));
        }
    }
    apps
}

fn find_entry_candidates(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        let path = e.path();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            if depth < ENTRY_SCAN_DEPTH
                && !version::skip_dir(&name)
                && !matches!(name.as_str(), "environments" | "tests" | "assets" | "protected" | "framework")
            {
                find_entry_candidates(&path, depth + 1, out);
            }
        } else if ft.is_file() {
            let parent = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let is_web_entry =
                name == "index.php" && matches!(parent.as_str(), "web" | "public" | "www" | "public_html" | "htdocs");
            let is_console_entry = name == "yii" && looks_like_php_script(&path);
            if is_web_entry || is_console_entry {
                out.push(normalize(&path));
            }
        }
    }
}

fn looks_like_php_script(path: &Path) -> bool {
    std::fs::read(path)
        .map(|b| {
            let head = String::from_utf8_lossy(&b[..b.len().min(256)]).into_owned();
            head.contains("<?php")
        })
        .unwrap_or(false)
}

/// Fallback when no entry script exists (e.g. a fresh clone of the advanced
/// template before `php init`): use the standard template layouts.
fn discover_from_templates(root: &Root, deps: &mut BTreeSet<PathBuf>) -> Vec<App> {
    let dir = &root.path;
    let mut apps = vec![];
    // Advanced template: common/ + several apps with config/main.php.
    if dir.join("common/config/main.php").is_file() {
        let mut app_dirs = vec![];
        if let Ok(entries) = std::fs::read_dir(dir) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if name == "common" || name == "environments" || version::skip_dir(&name) {
                    continue;
                }
                if e.path().join("config/main.php").is_file() {
                    app_dirs.push(name);
                }
            }
        }
        app_dirs.sort();
        for name in app_dirs {
            let kind = if name == "console" { "console" } else { "web" };
            let settings = AppSettings {
                name: name.clone(),
                kind: Some(kind.into()),
                class: None,
                paths: vec![],
                entry: None,
                config: vec![
                    "common/config/main.php".into(),
                    "common/config/main-local.php".into(),
                    format!("{name}/config/main.php"),
                    format!("{name}/config/main-local.php"),
                ],
                bootstrap: vec!["common/config/bootstrap.php".into(), format!("{name}/config/bootstrap.php")],
            };
            let mut app = app_from_settings(root, &settings, deps);
            app.discovered_by = "template:advanced".into();
            apps.push(app);
        }
        return apps;
    }
    // Basic template: config/web.php and config/console.php.
    for (name, file, kind) in [("web", "config/web.php", "web"), ("console", "config/console.php", "console")] {
        if dir.join(file).is_file() {
            let settings = AppSettings {
                name: name.into(),
                kind: Some(kind.into()),
                config: vec![file.into()],
                ..Default::default()
            };
            let mut app = app_from_settings(root, &settings, deps);
            app.discovered_by = "template:basic".into();
            apps.push(app);
        }
    }
    apps
}

/// Builds an app from an explicit list of bootstrap and config files.
fn app_from_settings(root: &Root, s: &AppSettings, deps: &mut BTreeSet<PathBuf>) -> App {
    let dir = &root.path;
    let abs = |p: &str| normalize(&if Path::new(p).is_absolute() { PathBuf::from(p) } else { dir.join(p) });
    let mut ev = Evaluator::new(dir);
    env_constants(&mut ev, &root.settings);
    for b in &s.bootstrap {
        let p = abs(b);
        if p.is_file() {
            ev.eval_file(&p);
        } else {
            deps.insert(p);
        }
    }
    let mut merged = PhpArray::default();
    let mut notes = vec![];
    for c in &s.config {
        let mut p = abs(c);
        if !p.is_file() && c.contains("-local.php") {
            // Not initialised yet: read the dev environment's copy instead.
            deps.insert(p.clone());
            let fallback = abs(&format!("environments/dev/{c}"));
            if fallback.is_file() {
                notes.push(format!("{c} is missing; using environments/dev/{c}"));
                p = fallback;
            }
        }
        match ev.eval_file(&p) {
            Value::Array(a) => merged.merge_yii(a),
            _ => merged.partial = true,
        }
    }
    let class =
        s.class.clone().map(|c| c.trim_start_matches('\\').to_string()).unwrap_or_else(|| match s.kind.as_deref() {
            Some("console") => "yii\\console\\Application".into(),
            Some("web") => "yii\\web\\Application".into(),
            _ => "yii\\base\\Application".into(),
        });
    let entry = s.entry.as_deref().map(abs);
    let creation = AppCreation {
        class,
        config: Value::Array(merged),
        origin: Origin {
            file: entry.clone().unwrap_or_else(|| dir.join(SETTINGS_FILE)),
            span: crate::text::span_at("", 0, 0),
        },
    };
    let out = std::mem::take(&mut ev.out);
    deps.extend(out.dependencies.iter().cloned());
    let mut app =
        app_from_creation(root, &creation, entry.as_ref(), &out.aliases, &out.dependencies, &out.missing, "settings");
    app.name = s.name.clone();
    app.kind = match s.kind.as_deref() {
        Some("web") => AppKind::Web,
        Some("console") => AppKind::Console,
        _ => app.kind,
    };
    if !s.paths.is_empty() {
        app.paths = s.paths.iter().map(|p| abs(p)).collect();
    }
    app.notes.extend(notes);
    app
}

fn app_from_creation(
    root: &Root,
    creation: &AppCreation,
    entry: Option<&PathBuf>,
    alias_calls: &[AliasCall],
    files_read: &BTreeSet<PathBuf>,
    missing: &BTreeSet<PathBuf>,
    discovered_by: &str,
) -> App {
    let empty = PhpArray::default();
    let config = creation.config.as_array().unwrap_or(&empty);
    let str_of = |k: &str| config.get(k).and_then(|e| e.value.as_str()).map(String::from);
    let base_path = str_of("basePath").map(|p| normalize(Path::new(&p)));
    let kind = match creation.class.as_str() {
        "yii\\web\\Application" => AppKind::Web,
        "yii\\console\\Application" => AppKind::Console,
        _ => AppKind::Unknown,
    };
    let name = str_of("id").unwrap_or_else(|| {
        entry
            .and_then(|e| {
                let parent = e.parent()?;
                if e.file_name()? == "yii" {
                    return Some("console".to_string());
                }
                let app_dir = if matches!(parent.file_name()?.to_str()?, "web" | "public" | "www") {
                    parent.parent()?
                } else {
                    parent
                };
                if app_dir == root.path {
                    Some("web".into())
                } else {
                    Some(app_dir.file_name()?.to_string_lossy().into_owned())
                }
            })
            .unwrap_or_else(|| "app".into())
    });
    let config_files: Vec<PathBuf> = files_read
        .iter()
        .filter(|f| Some(*f) != entry && !missing.contains(*f) && f.is_file())
        .filter(|f| !is_vendor_path(f.strip_prefix(&root.path).unwrap_or(f)))
        .cloned()
        .collect();

    // Directories that belong to this app.
    let mut paths = BTreeSet::new();
    if let Some(bp) = &base_path {
        paths.insert(bp.clone());
    }
    for f in &config_files {
        if let Some(cfg_dir) = f.parent() {
            if cfg_dir.file_name().map(|n| n == "config").unwrap_or(false) {
                if let Some(owner) = cfg_dir.parent() {
                    paths.insert(owner.to_path_buf());
                }
            }
        }
    }
    if let Some(e) = entry {
        if let Some(parent) = e.parent() {
            if matches!(parent.file_name().and_then(|n| n.to_str()), Some("web" | "public" | "www")) {
                if let Some(app_dir) = parent.parent() {
                    paths.insert(app_dir.to_path_buf());
                }
            }
        }
    }

    // Aliases: core first, then bootstrap calls, then config `aliases`.
    let mut aliases = BTreeMap::new();
    let vendor = str_of("vendorPath")
        .map(|p| normalize(Path::new(&p)))
        .or_else(|| base_path.as_ref().map(|b| b.join("vendor")))
        .filter(|v| v.is_dir())
        .unwrap_or_else(|| root.path.join("vendor"));
    let core = |v: String| Alias { value: Some(v), origin: None, source: "core".into() };
    aliases.insert("@yii".into(), core(vendor.join("yiisoft/yii2").to_string_lossy().into_owned()));
    aliases.insert("@vendor".into(), core(vendor.to_string_lossy().into_owned()));
    aliases.insert("@bower".into(), core("@vendor/bower-asset".into()));
    aliases.insert("@npm".into(), core("@vendor/npm-asset".into()));
    if let Some(bp) = &base_path {
        aliases.insert("@app".into(), core(bp.to_string_lossy().into_owned()));
        let runtime = str_of("runtimePath").unwrap_or_else(|| "@app/runtime".into());
        aliases.insert("@runtime".into(), core(runtime));
    }
    if let Some(e) = entry {
        if e.file_name().map(|n| n != "yii").unwrap_or(false) {
            if let Some(webroot) = e.parent() {
                aliases.insert("@webroot".into(), core(webroot.to_string_lossy().into_owned()));
            }
        }
    }
    for call in alias_calls {
        aliases.insert(
            call.name.clone(),
            Alias {
                value: value_path(&call.value),
                origin: Some(call.origin.clone()),
                source: "Yii::setAlias()".into(),
            },
        );
    }
    if let Some(Value::Array(a)) = config.get("aliases").map(|e| &e.value) {
        for e in &a.entries {
            if let Some(k) = e.key.as_str() {
                aliases.insert(
                    k.to_string(),
                    Alias { value: value_path(&e.value), origin: e.origin.clone(), source: "config".into() },
                );
            }
        }
    }

    let mut components = BTreeMap::new();
    if let Some(Value::Array(a)) = config.get("components").map(|e| &e.value) {
        for e in &a.entries {
            let Some(id) = e.key.as_str() else { continue };
            if matches!(e.value, Value::Unset) {
                continue;
            }
            let (class, identity_class) = component_class(&e.value);
            components.insert(
                id.to_string(),
                Component {
                    id: id.to_string(),
                    class,
                    source: ComponentSource::Config,
                    origin: e.origin.clone(),
                    conditional: e.conditional,
                    identity_class,
                },
            );
        }
    }

    let mut notes = vec![];
    if config.partial {
        notes.push("part of the config could not be read statically".into());
    }
    App {
        name,
        kind,
        class: creation.class.clone(),
        discovered_by: discovered_by.into(),
        entry: entry.cloned(),
        base_path,
        config_files,
        paths: paths.into_iter().collect(),
        components,
        aliases,
        missing_files: missing.iter().cloned().collect(),
        notes,
        config: config.clone(),
    }
}

fn value_path(v: &Value) -> Option<String> {
    v.as_str().map(|s| {
        if s.starts_with('/') {
            normalize(Path::new(s)).to_string_lossy().into_owned()
        } else {
            s.to_string()
        }
    })
}

/// Class of a component from its config value.
fn component_class(v: &Value) -> (Option<String>, Option<String>) {
    let clean = |s: &str| s.trim_start_matches('\\').to_string();
    match v {
        Value::Str(s) => (Some(clean(s)), None),
        Value::Object(c) => (Some(clean(c)), None),
        Value::Closure(ret) => (ret.as_deref().map(clean), None),
        Value::Array(a) => {
            let class = a.get("class").or_else(|| a.get("__class")).and_then(|e| e.value.as_str()).map(clean);
            let identity = a.get("identityClass").and_then(|e| e.value.as_str()).map(clean);
            (class, identity)
        }
        _ => (None, None),
    }
}

/// Resolves `@vendor/bower-asset` style values against other aliases.
fn resolve_alias_chains(aliases: &mut BTreeMap<String, Alias>) {
    for _ in 0..8 {
        let snapshot: BTreeMap<String, Option<String>> =
            aliases.iter().map(|(k, v)| (k.clone(), v.value.clone())).collect();
        let mut changed = false;
        for alias in aliases.values_mut() {
            let Some(val) = alias.value.clone() else { continue };
            if !val.starts_with('@') {
                continue;
            }
            let (head, tail) = match val.find('/') {
                Some(i) => (&val[..i], &val[i..]),
                None => (val.as_str(), ""),
            };
            if let Some(Some(base)) = snapshot.get(head) {
                if !base.starts_with('@') {
                    alias.value = Some(format!("{base}{tail}"));
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
}

/// `vendor/yiisoft/extensions.php`: aliases registered by installed extensions.
fn read_extension_aliases(dir: &Path, deps: &mut BTreeSet<PathBuf>) -> BTreeMap<String, Alias> {
    let path = dir.join("vendor/yiisoft/extensions.php");
    deps.insert(path.clone());
    let mut out = BTreeMap::new();
    let Ok(src) = std::fs::read_to_string(&path) else { return out };
    // This file lives in vendor/, which the evaluator never reads on its own.
    let mut ev = Evaluator::new(dir);
    let fake = dir.join("vendor-extensions.php");
    let src = src.replace("__DIR__", &format!("'{}'", path.parent().unwrap().display()));
    if let Value::Array(exts) = ev.eval_source(&fake, &src) {
        for ext in &exts.entries {
            let Some(Value::Array(alias_map)) = ext.value.as_array().and_then(|a| a.get("alias")).map(|e| &e.value)
            else {
                continue;
            };
            for a in &alias_map.entries {
                if let Some(name) = a.key.as_str() {
                    out.insert(
                        name.to_string(),
                        Alias {
                            value: value_path(&a.value),
                            origin: None,
                            source: format!("extension {}", ext.key.as_str().unwrap_or("?")),
                        },
                    );
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Application classes and core components

const BASE_CORE: &[(&str, &str)] = &[
    ("log", "yii\\log\\Dispatcher"),
    ("view", "yii\\web\\View"),
    ("formatter", "yii\\i18n\\Formatter"),
    ("i18n", "yii\\i18n\\I18N"),
    ("urlManager", "yii\\web\\UrlManager"),
    ("assetManager", "yii\\web\\AssetManager"),
    ("security", "yii\\base\\Security"),
];

const WEB_CORE: &[(&str, &str)] = &[
    ("request", "yii\\web\\Request"),
    ("response", "yii\\web\\Response"),
    ("session", "yii\\web\\Session"),
    ("user", "yii\\web\\User"),
    ("errorHandler", "yii\\web\\ErrorHandler"),
];

const CONSOLE_CORE: &[(&str, &str)] = &[
    ("request", "yii\\console\\Request"),
    ("response", "yii\\console\\Response"),
    ("errorHandler", "yii\\console\\ErrorHandler"),
];

/// Names that the `@property` tags of `yii\base\Application`,
/// `yii\web\Application` and `yii\base\Module` already declare. Generic PHP
/// servers (phpactor, Intelephense) complete these from `Yii::$app`'s
/// declared type, so we don't offer them again in completion.
pub const STOCK_APP_PROPERTIES: &[&str] = &[
    "assetManager",
    "authManager",
    "cache",
    "db",
    "errorHandler",
    "formatter",
    "i18n",
    "log",
    "mailer",
    "request",
    "response",
    "security",
    "urlManager",
    "view",
    "session",
    "user",
    "homeUrl",
    "basePath",
    "runtimePath",
    "vendorPath",
    "timeZone",
    "uniqueId",
    "id",
    "name",
    "version",
    "charset",
    "language",
    "sourceLanguage",
    "controller",
    "layout",
    "requestedAction",
    "requestedRoute",
    "requestedParams",
    "extensions",
    "bootstrap",
    "state",
    "loadedModules",
    "params",
    "module",
    "controllerNamespace",
    "controllerMap",
    "defaultRoute",
    "viewPath",
    "layoutPath",
    "catchAll",
    "components",
    "modules",
    "aliases",
    "container",
    "behaviors",
];

pub fn core_components(kind: AppKind) -> Vec<(&'static str, &'static str)> {
    let mut v: Vec<_> = BASE_CORE.to_vec();
    match kind {
        AppKind::Web => v.extend_from_slice(WEB_CORE),
        AppKind::Console => v.extend_from_slice(CONSOLE_CORE),
        AppKind::Unknown => {}
    }
    v
}

fn add_core_components(app: &mut App) {
    for (id, class) in core_components(app.kind) {
        let c = app.components.entry(id.to_string()).or_insert_with(|| Component {
            id: id.to_string(),
            class: None,
            source: ComponentSource::Core,
            origin: None,
            conditional: false,
            identity_class: None,
        });
        if c.class.is_none() {
            c.class = Some(class.to_string());
        }
    }
}

/// Follows `extends` from a custom application class to `yii\web\Application`
/// or `yii\console\Application`, finding class files through aliases
/// (Yii's own autoloader rule) and composer PSR-4 mappings.
fn resolve_app_kind(class: &str, aliases: &BTreeMap<String, Alias>, root: &Path) -> AppKind {
    let psr4 = read_psr4(root);
    let mut current = class.to_string();
    for _ in 0..8 {
        match current.as_str() {
            "yii\\web\\Application" => return AppKind::Web,
            "yii\\console\\Application" => return AppKind::Console,
            "yii\\base\\Application" => return AppKind::Unknown,
            _ => {}
        }
        let Some(file) = class_file(&current, aliases, &psr4) else { return AppKind::Unknown };
        let Some(parent) = parent_class(&file, &current) else { return AppKind::Unknown };
        current = parent;
    }
    AppKind::Unknown
}

fn read_psr4(root: &Path) -> Vec<(String, PathBuf)> {
    let mut out = vec![];
    let Ok(text) = std::fs::read_to_string(root.join("composer.json")) else { return out };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else { return out };
    for section in ["autoload", "autoload-dev"] {
        if let Some(map) = json.get(section).and_then(|a| a.get("psr-4")).and_then(|m| m.as_object()) {
            for (prefix, dirs) in map {
                let dirs: Vec<&str> = match dirs {
                    serde_json::Value::String(s) => vec![s.as_str()],
                    serde_json::Value::Array(a) => a.iter().filter_map(|d| d.as_str()).collect(),
                    _ => vec![],
                };
                for d in dirs {
                    out.push((prefix.trim_end_matches('\\').to_string(), normalize(&root.join(d))));
                }
            }
        }
    }
    out
}

fn class_file(class: &str, aliases: &BTreeMap<String, Alias>, psr4: &[(String, PathBuf)]) -> Option<PathBuf> {
    // Yii autoloader: `common\components\App` -> `@common/components/App.php`.
    let rel = class.replace('\\', "/");
    let (first, rest) = rel.split_once('/')?;
    if let Some(Some(base)) = aliases.get(&format!("@{first}")).map(|a| a.value.clone()) {
        let p = PathBuf::from(base).join(format!("{rest}.php"));
        if p.is_file() {
            return Some(p);
        }
    }
    for (prefix, dir) in psr4 {
        let prefix_path = prefix.replace('\\', "/");
        let tail =
            if prefix_path.is_empty() { Some(rel.as_str()) } else { rel.strip_prefix(&format!("{prefix_path}/")) };
        if let Some(tail) = tail {
            let p = dir.join(format!("{tail}.php"));
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn parent_class(file: &Path, class: &str) -> Option<String> {
    let src = std::fs::read_to_string(file).ok()?;
    let tree = php::parse(&src)?;
    let scope = NameScope::from_tree(tree.root_node(), &src);
    let short = class.rsplit('\\').next()?;
    let mut stack = vec![tree.root_node()];
    while let Some(n) = stack.pop() {
        if n.kind() == "class_declaration" {
            let name = n.child_by_field_name("name").map(|x| php::text(x, &src));
            if name == Some(short) {
                for c in php::named_children(n) {
                    if c.kind() == "base_clause" {
                        let parent = php::named_children(c).first().map(|p| php::text(*p, &src))?;
                        return Some(scope.resolve_class(parent));
                    }
                }
                return None;
            }
        }
        stack.extend(php::named_children(n));
    }
    None
}

fn dedupe_names(apps: &mut [App]) {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for app in apps.iter_mut() {
        let n = seen.entry(app.name.clone()).or_insert(0);
        *n += 1;
        if *n > 1 {
            app.name = format!("{}#{}", app.name, n);
        }
    }
}
