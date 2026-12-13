//! Class index: the classes of the project (scanned up front) and of
//! `vendor/` (parsed on demand through composer's autoload map). Parsing only
//! reads declarations; no code is run.

use crate::doc::{self, DocBlock, DocMethod, DocProperty};
use crate::eval::{normalize, Evaluator, Value};
use crate::php::{self, NameScope};
use crate::schema::{self, SchemaOp};
use crate::text::{span_at, Span};
use crate::version;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use tree_sitter::Node;

const MAX_SCAN_FILES: usize = 30_000;
const MAX_FILE_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum Visibility {
    Public,
    Protected,
    Private,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct PropInfo {
    pub name: String,
    pub ty: Option<String>,
    pub visibility: Visibility,
    pub is_static: bool,
    pub span: Span,
    pub doc: String,
    /// Default value, for simple literals and arrays.
    #[serde(skip)]
    pub default: Option<Value>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct ParamInfo {
    pub name: String,
    pub ty: Option<String>,
    pub has_default: bool,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Relation {
    pub many: bool,
    pub class: Option<String>,
    /// `via()` / `viaTable()` relations still count; this is informational.
    pub via: bool,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct MethodInfo {
    pub name: String,
    pub visibility: Visibility,
    pub is_static: bool,
    pub is_abstract: bool,
    pub params: Vec<ParamInfo>,
    /// Declared return type, or the `@return` tag.
    pub ret: Option<String>,
    pub span: Span,
    pub doc: String,
    /// `return $this->hasOne(...)` / `hasMany(...)`.
    pub relation: Option<Relation>,
    /// What the method returns, for a few Yii convention methods
    /// (`tableName`, `actions`, `behaviors`, `scenarios`, ...).
    #[serde(skip)]
    pub returns: Option<Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum ClassKind {
    Class,
    Interface,
    Trait,
    Enum,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct ClassInfo {
    pub name: String,
    pub kind: ClassKind,
    pub is_abstract: bool,
    pub file: PathBuf,
    pub span: Span,
    pub parent: Option<String>,
    pub interfaces: Vec<String>,
    pub traits: Vec<String>,
    pub props: Vec<PropInfo>,
    pub methods: Vec<MethodInfo>,
    pub consts: Vec<(String, Span)>,
    pub doc_props: Vec<DocProperty>,
    pub doc_methods: Vec<DocMethod>,
    pub summary: String,
    pub vendor: bool,
    /// Migrations: schema changes made in `up()` / `safeUp()`.
    pub schema_ops: Vec<SchemaOp>,
}

impl ClassInfo {
    pub fn short_name(&self) -> &str {
        self.name.rsplit('\\').next().unwrap_or(&self.name)
    }

    pub fn method(&self, name: &str) -> Option<&MethodInfo> {
        self.methods.iter().find(|m| m.name.eq_ignore_ascii_case(name))
    }

    pub fn prop(&self, name: &str) -> Option<&PropInfo> {
        self.props.iter().find(|p| p.name == name)
    }

    pub fn namespace(&self) -> &str {
        self.name.rsplit_once('\\').map(|(ns, _)| ns).unwrap_or("")
    }
}

/// Methods whose return value we evaluate at index time.
const EVALUATED_METHODS: &[&str] =
    &["tableName", "actions", "behaviors", "scenarios", "attributeLabels", "primaryKey", "attributes"];

/// Parents of common framework classes, used when `vendor/` is not
/// installed so that `extends ActiveRecord` still means "is a Model".
const KNOWN_PARENTS: &[(&str, &str)] = &[
    ("yii\\base\\Component", "yii\\base\\BaseObject"),
    ("yii\\base\\Model", "yii\\base\\Component"),
    ("yii\\db\\BaseActiveRecord", "yii\\base\\Model"),
    ("yii\\db\\ActiveRecord", "yii\\db\\BaseActiveRecord"),
    ("yii\\base\\Controller", "yii\\base\\Component"),
    ("yii\\web\\Controller", "yii\\base\\Controller"),
    ("yii\\console\\Controller", "yii\\base\\Controller"),
    ("yii\\rest\\Controller", "yii\\web\\Controller"),
    ("yii\\rest\\ActiveController", "yii\\rest\\Controller"),
    ("yii\\base\\Widget", "yii\\base\\Component"),
    ("yii\\widgets\\ActiveForm", "yii\\base\\Widget"),
    ("yii\\widgets\\DetailView", "yii\\base\\Widget"),
    ("yii\\widgets\\BaseListView", "yii\\base\\Widget"),
    ("yii\\widgets\\ListView", "yii\\widgets\\BaseListView"),
    ("yii\\grid\\GridView", "yii\\widgets\\BaseListView"),
    ("yii\\base\\Module", "yii\\di\\ServiceLocator"),
    ("yii\\di\\ServiceLocator", "yii\\base\\Component"),
    ("yii\\base\\Application", "yii\\base\\Module"),
    ("yii\\web\\Application", "yii\\base\\Application"),
    ("yii\\console\\Application", "yii\\base\\Application"),
    ("yii\\base\\Behavior", "yii\\base\\BaseObject"),
    ("yii\\base\\ActionFilter", "yii\\base\\Behavior"),
    ("yii\\filters\\AccessControl", "yii\\base\\ActionFilter"),
    ("yii\\filters\\VerbFilter", "yii\\base\\Behavior"),
    ("yii\\behaviors\\AttributeBehavior", "yii\\base\\Behavior"),
    ("yii\\behaviors\\TimestampBehavior", "yii\\behaviors\\AttributeBehavior"),
    ("yii\\behaviors\\BlameableBehavior", "yii\\behaviors\\AttributeBehavior"),
    ("yii\\behaviors\\SluggableBehavior", "yii\\behaviors\\AttributeBehavior"),
    ("yii\\web\\AssetBundle", "yii\\base\\BaseObject"),
    ("yii\\db\\Migration", "yii\\base\\Component"),
    ("yii\\base\\Action", "yii\\base\\Component"),
    ("yii\\web\\User", "yii\\base\\Component"),
    ("yii\\validators\\Validator", "yii\\base\\Component"),
    ("yii\\db\\ActiveQuery", "yii\\db\\Query"),
    ("yii\\db\\Query", "yii\\base\\Component"),
];

/// Composer autoload: namespace prefix -> directories.
#[derive(Clone, Debug, Default)]
pub struct Autoload {
    /// (prefix without trailing `\`, dir), longest prefix first.
    pub psr4: Vec<(String, PathBuf)>,
}

impl Autoload {
    pub fn read(root: &Path) -> Autoload {
        let mut psr4: Vec<(String, PathBuf)> = vec![];
        if let Some(json) = read_json(&root.join("composer.json")) {
            add_psr4(&json, root, &mut psr4);
        }
        // Installed packages: vendor/composer/installed.json (v1 array, v2 object).
        let composer_dir = root.join("vendor/composer");
        if let Some(json) = read_json(&composer_dir.join("installed.json")) {
            let pkgs = json.get("packages").and_then(|p| p.as_array()).or_else(|| json.as_array());
            for p in pkgs.into_iter().flatten() {
                let dir = match p.get("install-path").and_then(|v| v.as_str()) {
                    Some(ip) => normalize(&composer_dir.join(ip)),
                    None => match p.get("name").and_then(|v| v.as_str()) {
                        Some(n) => root.join("vendor").join(n),
                        None => continue,
                    },
                };
                add_psr4(p, &dir, &mut psr4);
            }
        }
        // Yii's own autoloader maps `yii\` to the framework directory.
        let yii = root.join("vendor/yiisoft/yii2");
        if yii.is_dir() && !psr4.iter().any(|(p, _)| p == "yii") {
            psr4.push(("yii".into(), yii));
        }
        psr4.sort_by_key(|b| std::cmp::Reverse(b.0.len()));
        Autoload { psr4 }
    }

    /// Adds Yii alias roots (`@common` -> `common\...`), which is how Yii's
    /// autoloader finds classes outside composer.
    pub fn add_alias_roots(&mut self, aliases: &BTreeMap<String, String>) {
        for (alias, path) in aliases {
            let Some(name) = alias.strip_prefix('@') else { continue };
            if name.contains('/') || path.starts_with('@') || matches!(name, "web" | "webroot" | "runtime") {
                continue;
            }
            if !self.psr4.iter().any(|(p, _)| p == name) {
                self.psr4.push((name.to_string(), PathBuf::from(path)));
            }
        }
        self.psr4.sort_by_key(|b| std::cmp::Reverse(b.0.len()));
    }

    /// Candidate files for a class.
    pub fn files_for(&self, class: &str) -> Vec<PathBuf> {
        let rel = class.trim_start_matches('\\').replace('\\', "/");
        let mut out = vec![];
        for (prefix, dir) in &self.psr4 {
            let prefix_path = prefix.replace('\\', "/");
            let tail =
                if prefix_path.is_empty() { Some(rel.as_str()) } else { rel.strip_prefix(&format!("{prefix_path}/")) };
            if let Some(tail) = tail {
                out.push(dir.join(format!("{tail}.php")));
            }
        }
        out
    }

    /// The directory a namespace maps to (for listing classes / dirs).
    pub fn dirs_for_namespace(&self, ns: &str) -> Vec<PathBuf> {
        let ns_path = ns.trim_matches('\\').replace('\\', "/");
        let mut out = vec![];
        for (prefix, dir) in &self.psr4 {
            let prefix_path = prefix.replace('\\', "/");
            if prefix_path.is_empty() {
                out.push(dir.join(&ns_path));
            } else if ns_path == prefix_path {
                out.push(dir.clone());
            } else if let Some(tail) = ns_path.strip_prefix(&format!("{prefix_path}/")) {
                out.push(dir.join(tail));
            }
        }
        out
    }

    /// Whether some mapping covers this class's namespace, i.e. we know where
    /// the file must be. Used to decide whether "class not found" is safe.
    pub fn covers(&self, class: &str) -> bool {
        let rel = class.trim_start_matches('\\').replace('\\', "/");
        self.psr4.iter().any(|(prefix, dir)| {
            let prefix_path = prefix.replace('\\', "/");
            (prefix_path.is_empty() || rel.starts_with(&format!("{prefix_path}/"))) && dir.is_dir()
        })
    }
}

fn add_psr4(json: &serde_json::Value, base: &Path, out: &mut Vec<(String, PathBuf)>) {
    for section in ["autoload", "autoload-dev"] {
        if let Some(map) = json.get(section).and_then(|a| a.get("psr-4")).and_then(|m| m.as_object()) {
            for (prefix, dirs) in map {
                let dirs: Vec<&str> = match dirs {
                    serde_json::Value::String(s) => vec![s.as_str()],
                    serde_json::Value::Array(a) => a.iter().filter_map(|d| d.as_str()).collect(),
                    _ => vec![],
                };
                for d in dirs {
                    out.push((prefix.trim_end_matches('\\').to_string(), normalize(&base.join(d))));
                }
            }
        }
    }
}

fn read_json(path: &Path) -> Option<serde_json::Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum RbacKind {
    Role,
    Permission,
    Rule,
}

/// Things found in a project file besides its classes.
#[derive(Clone, Debug, Default)]
pub struct FileFacts {
    /// `createRole('x')` / `createPermission('x')` calls and items.php keys.
    pub rbac: Vec<(String, RbacKind, Span)>,
    /// Render calls (`render()`, `renderPartial()`, ...) in the file.
    pub renders: RenderFacts,
}

impl FileFacts {
    fn is_empty(&self) -> bool {
        self.rbac.is_empty() && self.renders.stems.is_empty() && !self.renders.dynamic
    }
}

/// What the view names of a file's render calls may end in, to find the
/// files that may render a given view without parsing every file.
#[derive(Clone, Debug, Default)]
pub struct RenderFacts {
    /// Last path segment (without `.php`) of every string inside the first
    /// argument of a render call.
    pub stems: Vec<String>,
    /// Some render call builds its view name in a way the stems don't cover.
    pub dynamic: bool,
}

/// Methods that render a view file.
pub const RENDER_METHODS: &[&str] = &["render", "renderpartial", "renderajax", "renderfile"];

/// The last path segment of a view name, without `.php`.
pub fn view_stem(name: &str) -> &str {
    let last = name.rsplit(['/', '\\']).next().unwrap_or(name);
    last.strip_suffix(".php").unwrap_or(last)
}

/// All classes we know of for one composer root.
#[derive(Debug, Default)]
pub struct ClassIndex {
    pub root: PathBuf,
    pub autoload: Autoload,
    /// lowercase FQCN -> class (project files).
    user: RwLock<HashMap<String, Arc<ClassInfo>>>,
    /// file -> lowercase FQCNs declared in it.
    by_file: RwLock<HashMap<PathBuf, Vec<String>>>,
    /// lowercase FQCN -> class (vendor files, parsed on demand).
    vendor: Mutex<HashMap<String, Option<Arc<ClassInfo>>>>,
    facts: RwLock<HashMap<PathBuf, FileFacts>>,
    /// Bumped on every update, for caches built from the index.
    generation: std::sync::atomic::AtomicU64,
}

impl ClassIndex {
    /// Scans the project's PHP files (not `vendor/`) under `root`.
    pub fn build(root: &Path, autoload: Autoload) -> ClassIndex {
        let index = ClassIndex { root: root.to_path_buf(), autoload, ..Default::default() };
        let mut files = vec![];
        collect_php_files(root, &mut files, 0);
        for f in files {
            if let Ok(src) = std::fs::read_to_string(&f) {
                index.update_file(&f, &src);
            }
        }
        index
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Facts of every project file.
    pub fn facts(&self) -> Vec<(PathBuf, FileFacts)> {
        let mut v: Vec<(PathBuf, FileFacts)> = self
            .facts
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    /// Re-reads the classes of one project file (after a save or edit).
    pub fn update_file(&self, path: &Path, src: &str) {
        self.generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let facts = file_facts(path, src);
        {
            let mut f = self.facts.write().unwrap_or_else(PoisonError::into_inner);
            if facts.is_empty() {
                f.remove(path);
            } else {
                f.insert(path.to_path_buf(), facts);
            }
        }
        let classes = parse_classes(path, src, &self.root, false);
        let mut user = self.user.write().unwrap_or_else(PoisonError::into_inner);
        let mut by_file = self.by_file.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(old) = by_file.remove(path) {
            for k in old {
                user.remove(&k);
            }
        }
        let keys: Vec<String> = classes.iter().map(|c| c.name.to_ascii_lowercase()).collect();
        for c in classes {
            user.insert(c.name.to_ascii_lowercase(), Arc::new(c));
        }
        if !keys.is_empty() {
            by_file.insert(path.to_path_buf(), keys);
        }
    }

    /// Project files with a render call whose view name may end in `stem`.
    pub fn files_rendering(&self, stem: &str) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = self
            .facts
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|(_, f)| f.renders.dynamic || f.renders.stems.iter().any(|s| s == stem))
            .map(|(p, _)| p.clone())
            .collect();
        v.sort();
        v
    }

    pub fn user_classes(&self) -> Vec<Arc<ClassInfo>> {
        let mut v: Vec<Arc<ClassInfo>> =
            self.user.read().unwrap_or_else(PoisonError::into_inner).values().cloned().collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    pub fn classes_in_file(&self, path: &Path) -> Vec<Arc<ClassInfo>> {
        let keys = self.by_file.read().unwrap_or_else(PoisonError::into_inner).get(path).cloned().unwrap_or_default();
        let user = self.user.read().unwrap_or_else(PoisonError::into_inner);
        keys.iter().filter_map(|k| user.get(k).cloned()).collect()
    }

    /// Finds a class by fully qualified name.
    pub fn get(&self, name: &str) -> Option<Arc<ClassInfo>> {
        let key = name.trim_start_matches('\\').to_ascii_lowercase();
        if key.is_empty() {
            return None;
        }
        if let Some(c) = self.user.read().unwrap_or_else(PoisonError::into_inner).get(&key) {
            return Some(c.clone());
        }
        if let Some(c) = self.vendor.lock().unwrap_or_else(PoisonError::into_inner).get(&key) {
            return c.clone();
        }
        let mut found = None;
        for file in self.autoload.files_for(name) {
            if !file.is_file() {
                continue;
            }
            let Ok(src) = std::fs::read_to_string(&file) else { continue };
            let vendor = crate::eval::is_vendor_path(file.strip_prefix(&self.root).unwrap_or(&file));
            let classes = parse_classes(&file, &src, &self.root, vendor);
            let mut cache = self.vendor.lock().unwrap_or_else(PoisonError::into_inner);
            for c in classes {
                let k = c.name.to_ascii_lowercase();
                let c = Arc::new(c);
                if k == key {
                    found = Some(c.clone());
                }
                cache.insert(k, Some(c));
            }
            if found.is_some() {
                break;
            }
        }
        if found.is_none() {
            self.vendor.lock().unwrap_or_else(PoisonError::into_inner).insert(key, None);
        }
        found
    }

    pub fn exists(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    /// Class names from `name` up the `extends` chain (including the first
    /// unknown one; framework parents are filled in when vendor is absent).
    pub fn ancestor_names(&self, name: &str) -> Vec<String> {
        let mut out = vec![];
        let mut cur = Some(name.trim_start_matches('\\').to_string());
        while let Some(c) = cur {
            if out.len() > 24 || out.iter().any(|o: &String| o.eq_ignore_ascii_case(&c)) {
                break;
            }
            out.push(c.clone());
            cur = match self.get(&c) {
                Some(info) => info.parent.clone(),
                None => KNOWN_PARENTS.iter().find(|(k, _)| k.eq_ignore_ascii_case(&c)).map(|(_, p)| p.to_string()),
            };
        }
        out
    }

    /// `name` is `base` or extends/implements it.
    pub fn is_a(&self, name: &str, base: &str) -> bool {
        let base = base.trim_start_matches('\\');
        for a in self.ancestor_names(name) {
            if a.eq_ignore_ascii_case(base) {
                return true;
            }
            if let Some(info) = self.get(&a) {
                if info.interfaces.iter().any(|i| i.eq_ignore_ascii_case(base)) {
                    return true;
                }
            }
        }
        false
    }

    /// The class, its traits and its ancestors (with their traits), nearest first.
    pub fn hierarchy(&self, name: &str) -> Vec<Arc<ClassInfo>> {
        let mut out: Vec<Arc<ClassInfo>> = vec![];
        for a in self.ancestor_names(name) {
            if let Some(info) = self.get(&a) {
                let mut traits = info.traits.clone();
                out.push(info);
                let mut seen = 0;
                while let Some(t) = traits.pop() {
                    seen += 1;
                    if seen > 32 {
                        break;
                    }
                    if let Some(ti) = self.get(&t) {
                        traits.extend(ti.traits.iter().cloned());
                        out.push(ti);
                    }
                }
            }
        }
        out
    }

    /// True if every class in the `extends` chain was found (so a member that
    /// is not in the hierarchy really does not exist).
    pub fn hierarchy_complete(&self, name: &str) -> bool {
        self.ancestor_names(name).iter().all(|a| self.get(a).is_some())
    }

    pub fn find_method(&self, class: &str, method: &str) -> Option<(Arc<ClassInfo>, MethodInfo)> {
        for c in self.hierarchy(class) {
            if let Some(m) = c.method(method) {
                return Some((c.clone(), m.clone()));
            }
        }
        None
    }

    pub fn find_prop(&self, class: &str, prop: &str) -> Option<(Arc<ClassInfo>, PropInfo)> {
        for c in self.hierarchy(class) {
            if let Some(p) = c.prop(prop) {
                return Some((c.clone(), p.clone()));
            }
        }
        None
    }

    pub fn find_doc_prop(&self, class: &str, prop: &str) -> Option<(Arc<ClassInfo>, DocProperty)> {
        for c in self.hierarchy(class) {
            if let Some(p) = c.doc_props.iter().find(|p| p.name == prop) {
                return Some((c.clone(), p.clone()));
            }
        }
        None
    }

    /// Project classes that extend `base`.
    pub fn subclasses_of(&self, base: &str) -> Vec<Arc<ClassInfo>> {
        self.user_classes().into_iter().filter(|c| c.kind == ClassKind::Class && self.is_a(&c.name, base)).collect()
    }
}

pub(crate) fn collect_php_files(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 12 || out.len() >= MAX_SCAN_FILES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        let Ok(ft) = e.file_type() else { continue };
        let path = e.path();
        if ft.is_dir() {
            if version::skip_dir(&name) {
                continue;
            }
            collect_php_files(&path, out, depth + 1);
        } else if ft.is_file()
            && name.ends_with(".php")
            && e.metadata().map(|m| m.len() <= MAX_FILE_BYTES).unwrap_or(false)
        {
            out.push(path);
        }
    }
}

/// Facts that are cheap to find with a text check first.
fn file_facts(path: &Path, src: &str) -> FileFacts {
    let mut facts = FileFacts::default();
    if src.contains("render") {
        if let Some(tree) = php::parse(src) {
            facts.renders = render_facts(tree.root_node(), src);
        }
    }
    let rbac_calls = src.contains("createRole") || src.contains("createPermission") || src.contains("createRule");
    let items_file = path.file_name().map(|n| n == "items.php").unwrap_or(false)
        && path.parent().and_then(|p| p.file_name()).map(|n| n == "rbac").unwrap_or(false);
    if !rbac_calls && !items_file {
        return facts;
    }
    let Some(tree) = php::parse(src) else { return facts };
    let mut stack = vec![tree.root_node()];
    while let Some(n) = stack.pop() {
        if rbac_calls && n.kind() == "member_call_expression" {
            let name = n.child_by_field_name("name").map(|x| php::text(x, src)).unwrap_or("");
            let kind = match name {
                "createRole" => Some(RbacKind::Role),
                "createPermission" => Some(RbacKind::Permission),
                _ => None,
            };
            if let Some(kind) = kind {
                let arg = n
                    .child_by_field_name("arguments")
                    .and_then(|a| php::named_children(a).into_iter().find(|x| x.kind() == "argument"))
                    .and_then(|a| php::named_children(a).into_iter().last());
                if let Some(a) = arg {
                    if let Some(v) = php::string_value(a, src) {
                        facts.rbac.push((v, kind, span_at(src, a.start_byte(), a.end_byte())));
                    }
                }
            }
        }
        let mut c = n.walk();
        stack.extend(n.named_children(&mut c));
    }
    if items_file {
        // PhpManager items: `return ['name' => ['type' => 1|2, ...], ...]`.
        let mut ev = Evaluator::new(path.parent().unwrap_or(path));
        if let Value::Array(a) = ev.eval_source(path, src) {
            for e in &a.entries {
                let (Some(k), Some(o)) = (e.key.as_str(), &e.origin) else { continue };
                let ty = e.value.as_array().and_then(|v| v.get("type")).map(|t| t.value.clone());
                let kind = if ty == Some(Value::Int(1)) { RbacKind::Role } else { RbacKind::Permission };
                facts.rbac.push((k.to_string(), kind, o.span));
            }
        }
    }
    facts.rbac.sort_by_key(|r| (r.2.start.line, r.2.start.col8));
    facts
}

fn render_facts(root: Node, src: &str) -> RenderFacts {
    let mut out = RenderFacts::default();
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if matches!(n.kind(), "member_call_expression" | "nullsafe_member_call_expression") {
            let name = n.child_by_field_name("name").map(|x| php::text(x, src).to_ascii_lowercase());
            if name.as_deref().map(|m| RENDER_METHODS.contains(&m)).unwrap_or(false) {
                let first = n
                    .child_by_field_name("arguments")
                    .and_then(|a| php::named_children(a).into_iter().find(|x| x.kind() == "argument"));
                if let Some(arg) = first {
                    let mut found = false;
                    let mut inner = vec![arg];
                    while let Some(x) = inner.pop() {
                        if matches!(x.kind(), "string" | "encapsed_string") {
                            if let Some(v) = php::string_value(x, src) {
                                let stem = view_stem(&v).to_string();
                                if !stem.is_empty() && !out.stems.contains(&stem) {
                                    out.stems.push(stem);
                                }
                                found = true;
                            }
                            continue;
                        }
                        let mut c = x.walk();
                        inner.extend(x.named_children(&mut c));
                    }
                    // `render($view)`, `render('x' . $suffix)`: may be anything.
                    let plain = php::named_children(arg).last().map(|v| v.kind() == "string").unwrap_or(false);
                    if !found || !plain && php::text(arg, src).contains('$') {
                        out.dynamic = true;
                    }
                }
            }
        }
        let mut c = n.walk();
        stack.extend(n.named_children(&mut c));
    }
    out.stems.sort();
    out
}

/// Doc comment right before a declaration node.
pub fn doc_comment_before<'s>(node: Node, src: &'s str) -> Option<&'s str> {
    let mut prev = node.prev_sibling();
    while let Some(p) = prev {
        if p.kind() == "comment" {
            let t = php::text(p, src);
            if t.starts_with("/**") {
                return Some(t);
            }
            prev = p.prev_sibling();
            continue;
        }
        if p.kind() == "attribute_list" {
            prev = p.prev_sibling();
            continue;
        }
        return None;
    }
    None
}

fn visibility_of(node: Node, src: &str) -> (Visibility, bool, bool) {
    let mut vis = Visibility::Public;
    let mut is_static = false;
    let mut is_abstract = false;
    let mut c = node.walk();
    for ch in node.children(&mut c) {
        match ch.kind() {
            "visibility_modifier" => {
                vis = match php::text(ch, src).to_ascii_lowercase().as_str() {
                    "protected" => Visibility::Protected,
                    "private" => Visibility::Private,
                    _ => Visibility::Public,
                }
            }
            "static_modifier" => is_static = true,
            "abstract_modifier" => is_abstract = true,
            _ => {}
        }
    }
    (vis, is_static, is_abstract)
}

/// Parses all class-like declarations in a file.
pub fn parse_classes(path: &Path, src: &str, root: &Path, vendor: bool) -> Vec<ClassInfo> {
    let Some(tree) = php::parse(src) else { return vec![] };
    let mut out = vec![];
    let mut stack = vec![(tree.root_node(), NameScope::from_tree(tree.root_node(), src))];
    // Track namespace per block: `namespace a; ...` applies to following
    // siblings, `namespace a { ... }` to its body. NameScope::from_tree
    // already merges both forms, which is fine for one-namespace files.
    while let Some((node, scope)) = stack.pop() {
        for ch in php::named_children(node) {
            match ch.kind() {
                "class_declaration" | "interface_declaration" | "trait_declaration" | "enum_declaration" => {
                    if let Some(c) = parse_class(ch, src, &scope, path, root, vendor) {
                        out.push(c);
                    }
                }
                "namespace_definition" => {
                    if let Some(body) = ch.child_by_field_name("body") {
                        stack.push((body, scope.clone()));
                    }
                }
                "if_statement" | "compound_statement" => stack.push((ch, scope.clone())),
                _ => {}
            }
        }
    }
    out
}

fn parse_class(node: Node, src: &str, scope: &NameScope, path: &Path, root: &Path, vendor: bool) -> Option<ClassInfo> {
    let name_node = node.child_by_field_name("name")?;
    let short = php::text(name_node, src);
    let name = if scope.namespace.is_empty() { short.to_string() } else { format!("{}\\{short}", scope.namespace) };
    let kind = match node.kind() {
        "interface_declaration" => ClassKind::Interface,
        "trait_declaration" => ClassKind::Trait,
        "enum_declaration" => ClassKind::Enum,
        _ => ClassKind::Class,
    };
    let mut info = ClassInfo {
        name,
        kind,
        is_abstract: false,
        file: path.to_path_buf(),
        span: span_at(src, name_node.start_byte(), name_node.end_byte()),
        parent: None,
        interfaces: vec![],
        traits: vec![],
        props: vec![],
        methods: vec![],
        consts: vec![],
        doc_props: vec![],
        doc_methods: vec![],
        summary: String::new(),
        vendor,
        schema_ops: vec![],
    };
    let mut c = node.walk();
    for ch in node.children(&mut c) {
        match ch.kind() {
            "abstract_modifier" => info.is_abstract = true,
            "base_clause" => {
                let names: Vec<String> =
                    php::named_children(ch).iter().map(|n| scope.resolve_class(php::text(*n, src))).collect();
                if kind == ClassKind::Interface {
                    info.interfaces.extend(names);
                } else {
                    info.parent = names.into_iter().next();
                }
            }
            "class_interface_clause" => {
                info.interfaces.extend(php::named_children(ch).iter().map(|n| scope.resolve_class(php::text(*n, src))));
            }
            _ => {}
        }
    }
    if let Some(d) = doc_comment_before(node, src) {
        let d = doc::parse(d, scope);
        info.doc_props = d.properties;
        info.doc_methods = d.methods;
        info.summary = d.summary;
    }
    let body = node.child_by_field_name("body")?;
    for member in php::named_children(body) {
        match member.kind() {
            "use_declaration" => {
                for n in php::named_children(member) {
                    if matches!(n.kind(), "name" | "qualified_name") {
                        info.traits.push(scope.resolve_class(php::text(n, src)));
                    }
                }
            }
            "property_declaration" => {
                let (vis, is_static, _) = visibility_of(member, src);
                let declared = member.child_by_field_name("type").map(|t| doc::resolve_type(php::text(t, src), scope));
                let docb = doc_comment_before(member, src).map(|d| doc::parse(d, scope)).unwrap_or_default();
                for el in php::named_children(member) {
                    if el.kind() != "property_element" {
                        continue;
                    }
                    let Some(n) = el.child_by_field_name("name") else { continue };
                    let pname = php::text(n, src).trim_start_matches('$').to_string();
                    let default = el.child_by_field_name("default_value").map(|d| simple_value(d, src, scope, path));
                    info.props.push(PropInfo {
                        name: pname,
                        ty: declared.clone().or_else(|| docb.var.clone()),
                        visibility: vis,
                        is_static,
                        span: span_at(src, n.start_byte(), n.end_byte()),
                        doc: if docb.summary.is_empty() { docb.var_description.clone() } else { docb.summary.clone() },
                        default,
                    });
                }
            }
            "const_declaration" => {
                for el in php::named_children(member) {
                    if el.kind() == "const_element" {
                        if let Some(n) = php::named_children(el).into_iter().find(|n| n.kind() == "name") {
                            info.consts
                                .push((php::text(n, src).to_string(), span_at(src, n.start_byte(), n.end_byte())));
                        }
                    }
                }
            }
            "method_declaration" => {
                if let Some(m) = parse_method(member, src, scope, path, root, &mut info.props) {
                    if !vendor && (m.name == "safeUp" || m.name == "up") {
                        if let Some(body) = member.child_by_field_name("body") {
                            info.schema_ops.extend(schema::ops_in(body, src));
                        }
                    }
                    info.methods.push(m);
                }
            }
            _ => {}
        }
    }
    Some(info)
}

fn parse_method(
    node: Node,
    src: &str,
    scope: &NameScope,
    path: &Path,
    root: &Path,
    props: &mut Vec<PropInfo>,
) -> Option<MethodInfo> {
    let name_node = node.child_by_field_name("name")?;
    let name = php::text(name_node, src).to_string();
    let (visibility, is_static, is_abstract) = visibility_of(node, src);
    let docb: DocBlock = doc_comment_before(node, src).map(|d| doc::parse(d, scope)).unwrap_or_default();
    let mut params = vec![];
    if let Some(ps) = node.child_by_field_name("parameters") {
        for p in php::named_children(ps) {
            let Some(pn) = p.child_by_field_name("name") else { continue };
            let pname = php::text(pn, src).trim_start_matches('$').to_string();
            let ty = p.child_by_field_name("type").map(|t| doc::resolve_type(php::text(t, src), scope));
            if p.kind() == "property_promotion_parameter" && name.eq_ignore_ascii_case("__construct") {
                let (vis, _, _) = visibility_of(p, src);
                props.push(PropInfo {
                    name: pname.clone(),
                    ty: ty.clone(),
                    visibility: vis,
                    is_static: false,
                    span: span_at(src, pn.start_byte(), pn.end_byte()),
                    doc: String::new(),
                    default: None,
                });
            }
            params.push(ParamInfo { name: pname, ty, has_default: p.child_by_field_name("default_value").is_some() });
        }
    }
    let declared = node.child_by_field_name("return_type").map(|t| doc::resolve_type(php::text(t, src), scope));
    let ret = match (&declared, &docb.ret) {
        // Prefer the doc tag when it is more precise than a declared class.
        (Some(d), Some(r)) if d == "yii\\db\\ActiveQuery" || d == "array" || d.contains("Interface") => Some(r.clone()),
        (Some(d), _) => Some(d.clone()),
        (None, r) => r.clone(),
    };
    let body = node.child_by_field_name("body");
    let relation = body.and_then(|b| find_relation(b, src, scope));
    let returns = match body {
        Some(b) if EVALUATED_METHODS.iter().any(|m| m.eq_ignore_ascii_case(&name)) => {
            let mut ev = Evaluator::new(root);
            Some(ev.eval_body(path, src, scope, b))
        }
        _ => None,
    };
    Some(MethodInfo {
        name,
        visibility,
        is_static,
        is_abstract,
        params,
        ret,
        span: span_at(src, name_node.start_byte(), name_node.end_byte()),
        doc: docb.summary,
        relation,
        returns,
    })
}

/// `return $this->hasOne(Foo::class, [...])` (possibly with `->via...()`).
fn find_relation(body: Node, src: &str, scope: &NameScope) -> Option<Relation> {
    let mut stack = vec![body];
    while let Some(n) = stack.pop() {
        if n.kind() == "return_statement" {
            let mut expr = php::named_children(n).into_iter().next()?;
            let mut via = false;
            // Walk down `->viaTable()->andWhere()...` to the hasOne/hasMany call.
            loop {
                if expr.kind() != "member_call_expression" {
                    break;
                }
                let mname = php::text(expr.child_by_field_name("name")?, src).to_ascii_lowercase();
                let obj = expr.child_by_field_name("object")?;
                if mname == "hasone" || mname == "hasmany" {
                    if php::text(obj, src) != "$this" {
                        return None;
                    }
                    let args = expr.child_by_field_name("arguments")?;
                    let first = php::named_children(args).into_iter().find(|a| a.kind() == "argument");
                    let class =
                        first.and_then(|a| php::named_children(a).into_iter().last()).and_then(|v| match v.kind() {
                            "class_constant_access_expression" => {
                                let parts = php::named_children(v);
                                if parts.len() == 2 && php::text(parts[1], src).eq_ignore_ascii_case("class") {
                                    let w = php::text(parts[0], src);
                                    if matches!(w.to_ascii_lowercase().as_str(), "self" | "static") {
                                        return None;
                                    }
                                    Some(scope.resolve_class(w))
                                } else {
                                    None
                                }
                            }
                            _ => php::string_value(v, src).map(|s| s.trim_start_matches('\\').to_string()),
                        });
                    return Some(Relation { many: mname == "hasmany", class, via });
                }
                if mname.starts_with("via") {
                    via = true;
                }
                expr = obj;
            }
            return None;
        }
        if matches!(n.kind(), "anonymous_function" | "arrow_function" | "function_definition") {
            continue;
        }
        let mut c = n.walk();
        stack.extend(n.named_children(&mut c));
    }
    None
}

/// Evaluates a property default (arrays of literals, `::class`, ...).
fn simple_value(node: Node, src: &str, scope: &NameScope, path: &Path) -> Value {
    let _ = scope;
    let mut ev = Evaluator::new(Path::new("/nonexistent-boundary"));
    let root = {
        let mut r = node;
        while let Some(p) = r.parent() {
            r = p;
        }
        r
    };
    ev.eval_node(path, src, root, node)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_model() {
        let src = r#"<?php
namespace app\models;

use yii\db\ActiveRecord;
use app\models\query\PostQuery;

/**
 * Blog post.
 * @property int $id
 * @property string $title
 */
class Post extends ActiveRecord implements \JsonSerializable
{
    use \app\traits\Sluggable;
    const STATUS_DRAFT = 0;
    public $tmp = ['a' => 1];
    /** @var string|null */
    protected static $cache;

    public static function tableName() { return '{{%post}}'; }

    /** @return \yii\db\ActiveQuery */
    public function getAuthor() { return $this->hasOne(User::class, ['id' => 'author_id']); }

    public function getTags() {
        return $this->hasMany(Tag::class, ['id' => 'tag_id'])->viaTable('post_tag', ['post_id' => 'id']);
    }

    public function getFullTitle(): string { return $this->title; }

    public function behaviors() { return ['ts' => \yii\behaviors\TimestampBehavior::class]; }
}
"#;
        let classes = parse_classes(Path::new("/p/models/Post.php"), src, Path::new("/p"), false);
        assert_eq!(classes.len(), 1);
        let c = &classes[0];
        assert_eq!(c.name, "app\\models\\Post");
        assert_eq!(c.parent.as_deref(), Some("yii\\db\\ActiveRecord"));
        assert_eq!(c.interfaces, vec!["JsonSerializable".to_string()]);
        assert_eq!(c.traits, vec!["app\\traits\\Sluggable".to_string()]);
        assert_eq!(c.doc_props.len(), 2);
        assert_eq!(c.consts[0].0, "STATUS_DRAFT");
        assert_eq!(c.prop("cache").unwrap().ty.as_deref(), Some("string|null"));
        assert!(c.prop("cache").unwrap().is_static);
        assert_eq!(c.method("tableName").unwrap().returns, Some(Value::Str("{{%post}}".into())));
        let author = c.method("getAuthor").unwrap().relation.clone().unwrap();
        assert_eq!(author, Relation { many: false, class: Some("app\\models\\User".into()), via: false });
        let tags = c.method("getTags").unwrap().relation.clone().unwrap();
        assert!(tags.many && tags.via);
        assert!(c.method("getFullTitle").unwrap().relation.is_none());
        let b = c.method("behaviors").unwrap().returns.clone().unwrap();
        let arr = b.as_array().unwrap();
        assert_eq!(arr.get("ts").unwrap().value.as_str(), Some("yii\\behaviors\\TimestampBehavior"));
        assert!(matches!(c.prop("tmp").unwrap().default, Some(Value::Array(_))));
    }

    #[test]
    fn hierarchy_falls_back_to_known_framework_parents() {
        let idx = ClassIndex::default();
        assert!(idx.is_a("yii\\db\\ActiveRecord", "yii\\base\\Model"));
        assert!(idx.is_a("yii\\rest\\ActiveController", "yii\\web\\Controller"));
        assert!(!idx.is_a("yii\\web\\Controller", "yii\\base\\Model"));
    }
}
