//! Translations: `Yii::t('category', 'message')`. Categories come from the
//! `i18n` component's `translations` and from message files on disk;
//! messages from `PhpMessageSource` files (`basePath/<lang>/<category>.php`).

use crate::engine::{Ctx, Diag, Item, ItemKind, Target};
use crate::eval::{Evaluator, PhpArray, Value};
use crate::settings::Severity;
use crate::syntax::{self, CallKind, Place, StringContext};
use crate::text::span_at;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

/// One `translations` entry.
#[derive(Clone, Debug)]
pub struct Source {
    /// The pattern as written: `app`, `app*`, `*`.
    pub pattern: String,
    /// `PhpMessageSource` (or a subclass we can read); others are opaque.
    pub php_files: bool,
    pub base_path: Option<PathBuf>,
    pub file_map: BTreeMap<String, String>,
    pub source_language: String,
}

impl Source {
    pub fn matches(&self, category: &str) -> bool {
        match self.pattern.strip_suffix('*') {
            Some(prefix) => category.starts_with(prefix),
            None => self.pattern == category,
        }
    }

    pub fn file_for(&self, category: &str, lang: &str) -> Option<PathBuf> {
        let base = self.base_path.as_ref()?;
        let name = match self.file_map.get(category) {
            Some(f) => f.clone(),
            None => format!("{}.php", category.replace('\\', "/")),
        };
        Some(base.join(lang).join(name))
    }

    /// Language folders under `basePath`.
    pub fn languages(&self) -> Vec<String> {
        let Some(base) = &self.base_path else { return vec![] };
        let mut out: Vec<String> = std::fs::read_dir(base)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| !n.starts_with('.'))
            .collect();
        out.sort();
        out
    }
}

fn str_entry<'a>(a: &'a PhpArray, key: &str) -> Option<&'a str> {
    a.get(key).and_then(|e| e.value.as_str())
}

/// The translation sources of the file's applications, in Yii's lookup
/// order: exact names first, then patterns, then the defaults Yii adds.
pub fn sources(ctx: &Ctx) -> Vec<Source> {
    let mut out: Vec<Source> = vec![];
    for app in &ctx.apps {
        let app_lang = str_entry(&app.config, "sourceLanguage").unwrap_or("en-US").to_string();
        let translations = app
            .config
            .get("components")
            .and_then(|c| c.value.as_array())
            .and_then(|c| c.get("i18n"))
            .and_then(|i| i.value.as_array())
            .and_then(|i| i.get("translations"))
            .and_then(|t| t.value.as_array());
        if let Some(t) = translations {
            for e in &t.entries {
                let Some(pattern) = e.key.as_str() else { continue };
                if out.iter().any(|s| s.pattern == pattern) {
                    continue;
                }
                let cfg = e.value.as_array();
                let class = cfg.and_then(|c| str_entry(c, "class")).unwrap_or("yii\\i18n\\PhpMessageSource");
                let php_files = class.trim_start_matches('\\').eq_ignore_ascii_case("yii\\i18n\\PhpMessageSource")
                    || ctx.index.is_a(class, "yii\\i18n\\PhpMessageSource");
                let base = cfg.and_then(|c| str_entry(c, "basePath")).unwrap_or("@app/messages");
                let file_map = cfg
                    .and_then(|c| c.get("fileMap"))
                    .and_then(|f| f.value.as_array())
                    .map(|f| {
                        f.entries
                            .iter()
                            .filter_map(|e| Some((e.key.as_str()?.to_string(), e.value.as_str()?.to_string())))
                            .collect()
                    })
                    .unwrap_or_default();
                out.push(Source {
                    pattern: pattern.to_string(),
                    php_files,
                    base_path: ctx.resolve_alias(base),
                    file_map,
                    source_language: cfg.and_then(|c| str_entry(c, "sourceLanguage")).unwrap_or(&app_lang).to_string(),
                });
            }
        }
        for (pattern, base) in [("yii", "@yii/messages"), ("app", "@app/messages")] {
            if !out.iter().any(|s| s.pattern == pattern || s.pattern == format!("{pattern}*")) {
                out.push(Source {
                    pattern: pattern.to_string(),
                    php_files: true,
                    base_path: ctx.resolve_alias(base),
                    file_map: BTreeMap::new(),
                    source_language: if pattern == "yii" { "en-US".into() } else { app_lang.clone() },
                });
            }
        }
    }
    // Exact names win over patterns; longer patterns over shorter ones.
    out.sort_by_key(|s| (s.pattern.ends_with('*'), std::cmp::Reverse(s.pattern.len())));
    out
}

pub fn source_for<'s>(sources: &'s [Source], category: &str) -> Option<&'s Source> {
    sources.iter().find(|s| s.matches(category))
}

type Cached = (SystemTime, Arc<PhpArray>);

thread_local! {
    static FILES: RefCell<HashMap<PathBuf, Cached>> = RefCell::new(HashMap::new());
}

/// The messages of one message file (cached by modification time).
pub fn messages(root: &Path, file: &Path) -> Option<Arc<PhpArray>> {
    let mtime = std::fs::metadata(file).ok()?.modified().ok()?;
    if let Some(hit) = FILES.with(|f| f.borrow().get(file).filter(|(t, _)| *t == mtime).map(|(_, a)| a.clone())) {
        return Some(hit);
    }
    let mut ev = Evaluator::new(root);
    let arr = match ev.eval_file(file) {
        Value::Array(a) => Arc::new(a),
        _ => return None,
    };
    FILES.with(|f| f.borrow_mut().insert(file.to_path_buf(), (mtime, arr.clone())));
    Some(arr)
}

/// Categories with message files under a source's `basePath` (for `app*`).
fn categories_on_disk(src: &Source) -> BTreeSet<String> {
    fn walk(dir: &Path, prefix: &str, out: &mut BTreeSet<String>, depth: usize) {
        if depth > 4 {
            return;
        }
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if p.is_dir() {
                walk(&p, &format!("{prefix}{name}/"), out, depth + 1);
            } else if let Some(stem) = name.strip_suffix(".php") {
                out.insert(format!("{prefix}{stem}"));
            }
        }
    }
    let mut out = BTreeSet::new();
    let Some(base) = &src.base_path else { return out };
    for lang in src.languages() {
        walk(&base.join(lang), "", &mut out, 0);
    }
    let reverse: BTreeMap<&String, &String> = src.file_map.iter().map(|(k, v)| (v, k)).collect();
    out.into_iter()
        .map(|c| reverse.get(&format!("{c}.php")).map(|k| k.to_string()).unwrap_or(c))
        .filter(|c| src.matches(c))
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
pub enum TRef {
    Category,
    Message { category: String },
}

fn is_yii_class(class: Option<&str>) -> bool {
    class.map(|c| c.eq_ignore_ascii_case("Yii") || c.eq_ignore_ascii_case("yii\\BaseYii")).unwrap_or(false)
}

pub fn detect(ctx: &Ctx, sc: &StringContext) -> Option<TRef> {
    if ctx.apps.is_empty() || !sc.slots.is_empty() {
        return None;
    }
    let Place::Arg(call) = &sc.place else { return None };
    if call.kind != CallKind::Static || !call.name.eq_ignore_ascii_case("t") || !is_yii_class(call.class.as_deref()) {
        return None;
    }
    match call.arg_index {
        0 => Some(TRef::Category),
        1 => {
            let cat = call.args.first().copied().and_then(syntax::arg_value)?;
            let category = crate::php::string_value(cat, ctx.src)?;
            Some(TRef::Message { category })
        }
        _ => None,
    }
}

/// (language, file, messages) for each language of the category.
fn translations(ctx: &Ctx, category: &str) -> Vec<(String, PathBuf, Arc<PhpArray>)> {
    let sources = sources(ctx);
    let Some(src) = source_for(&sources, category) else { return vec![] };
    if !src.php_files {
        return vec![];
    }
    let mut out = vec![];
    for lang in src.languages() {
        let Some(file) = src.file_for(category, &lang) else { continue };
        if let Some(m) = messages(&ctx.root.path, &file) {
            out.push((lang, file, m));
        }
    }
    out
}

pub fn complete(ctx: &Ctx, sc: &StringContext, r: &TRef) -> Vec<Item> {
    let span = span_at(ctx.src, sc.lit.content_start, sc.lit.content_end);
    match r {
        TRef::Category => {
            let mut cats = BTreeSet::new();
            for s in sources(ctx) {
                if s.pattern.ends_with('*') {
                    if s.php_files {
                        cats.extend(categories_on_disk(&s));
                    }
                } else if s.pattern != "yii" {
                    cats.insert(s.pattern.clone());
                }
            }
            cats.into_iter().map(|c| Item::new(c, ItemKind::Module, span).detail("translation category")).collect()
        }
        TRef::Message { category } => {
            let mut msgs: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
            for (lang, _, arr) in translations(ctx, category) {
                for e in &arr.entries {
                    if let Some(k) = e.key.as_str() {
                        let t = e.value.as_str().unwrap_or("").to_string();
                        msgs.entry(k.to_string()).or_default().push((lang.clone(), t));
                    }
                }
            }
            msgs.into_iter()
                .map(|(k, ts)| {
                    let detail =
                        ts.iter().find(|(_, t)| !t.is_empty()).map(|(l, t)| format!("{l}: {t}")).unwrap_or_default();
                    let doc = ts.iter().map(|(l, t)| format!("- **{l}**: {t}")).collect::<Vec<_>>().join("\n");
                    Item::new(k, ItemKind::Text, span).detail(detail).doc(doc)
                })
                .collect()
        }
    }
}

pub fn hover(ctx: &Ctx, sc: &StringContext, r: &TRef) -> Option<String> {
    let v = sc.lit.value.as_deref()?;
    match r {
        TRef::Category => {
            let sources = sources(ctx);
            let s = source_for(&sources, v)?;
            let mut md = format!("**Translation category** `{v}` (source `{}`)", s.pattern);
            if let Some(b) = &s.base_path {
                md.push_str(&format!("\n\nMessages: `{}`", ctx.rel(b)));
            }
            Some(md)
        }
        TRef::Message { category } => {
            let ts = translations(ctx, category);
            if ts.is_empty() {
                return None;
            }
            let mut md = format!("**Yii::t** `{category}`\n");
            for (lang, _, arr) in &ts {
                match arr.get(v).map(|e| &e.value) {
                    Some(Value::Str(t)) if !t.is_empty() => md.push_str(&format!("\n- **{lang}**: {t}")),
                    Some(_) => md.push_str(&format!("\n- **{lang}**: _(empty)_")),
                    None => md.push_str(&format!("\n- **{lang}**: _(missing)_")),
                }
            }
            Some(md)
        }
    }
}

pub fn definition(ctx: &Ctx, sc: &StringContext, r: &TRef) -> Vec<Target> {
    let Some(v) = sc.lit.value.as_deref() else { return vec![] };
    match r {
        TRef::Category => translations(ctx, v).into_iter().map(|(_, f, _)| Target::file(f)).collect(),
        TRef::Message { category } => translations(ctx, category)
            .into_iter()
            .filter_map(|(_, f, arr)| {
                let e = arr.get(v)?;
                Some(e.origin.as_ref().map(Target::from).unwrap_or_else(|| Target::file(f)))
            })
            .collect(),
    }
}

pub const DIAG_MISSING_TRANSLATION: &str = "missing-translation";

pub fn diagnostics(ctx: &Ctx) -> Vec<Diag> {
    let Some(sev) = ctx.severity(DIAG_MISSING_TRANSLATION, Some(Severity::Hint)) else { return vec![] };
    let mut out = vec![];
    let mut cache: HashMap<String, Vec<(String, PathBuf, Arc<PhpArray>)>> = HashMap::new();
    let sources = sources(ctx);
    for node in syntax::strings_in(ctx.tree.root_node()) {
        let Some(lit) = syntax::lit_of(node, ctx.src) else { continue };
        let sc = syntax::context_of(lit, ctx.src, &ctx.scope);
        let Some(TRef::Message { category }) = detect(ctx, &sc) else { continue };
        if category == "yii" {
            continue;
        }
        let Some(v) = sc.lit.value.as_deref() else { continue };
        let Some(src) = source_for(&sources, &category) else { continue };
        let ts = cache.entry(category.clone()).or_insert_with(|| translations(ctx, &category));
        let missing: Vec<&str> = ts
            .iter()
            .filter(|(lang, _, arr)| *lang != src.source_language && !arr.partial && arr.get(v).is_none())
            .map(|(l, _, _)| l.as_str())
            .collect();
        if !missing.is_empty() {
            out.push(Diag {
                span: span_at(ctx.src, sc.lit.content_start, sc.lit.content_end),
                code: DIAG_MISSING_TRANSLATION,
                message: format!("No '{category}' translation in: {}", missing.join(", ")),
                severity: sev,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        let s = Source {
            pattern: "app*".into(),
            php_files: true,
            base_path: Some("/p/messages".into()),
            file_map: [("app/error".to_string(), "error.php".to_string())].into_iter().collect(),
            source_language: "en-US".into(),
        };
        assert!(s.matches("app") && s.matches("app/error") && !s.matches("yii"));
        assert_eq!(s.file_for("app/error", "uz").unwrap(), PathBuf::from("/p/messages/uz/error.php"));
        assert_eq!(s.file_for("app/main", "uz").unwrap(), PathBuf::from("/p/messages/uz/app/main.php"));
    }
}
