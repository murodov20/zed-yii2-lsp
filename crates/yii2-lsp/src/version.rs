//! Telling Yii 1.1, Yii 2 and Yii 3 apart.
//!
//! Detection happens at two levels:
//! 1. Project roots: every directory with a `composer.json` (outside `vendor/`
//!    and `node_modules/`), plus composer-less Yii 1 copies (`framework/yii.php`).
//!    The installed packages say which Yii versions a root uses.
//! 2. Files: each file belongs to its nearest root. When a root uses more than
//!    one version, or a file looks unlike its root, signals inside the file
//!    decide (`use yii\...`, `Yii::$app` vs `Yii::app()`, `CController`, `Yiisoft\`).
//!
//! When the answer is not clear the file is `Unknown`, and the server stays silent.

use serde::Serialize;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Yii {
    Yii1,
    Yii2,
    Yii3,
}

/// The versions a project root uses.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct VersionSet {
    pub yii1: bool,
    pub yii2: bool,
    pub yii3: bool,
    /// Human-readable reasons, for logs and `yii2-lsp inspect`.
    pub evidence: Vec<String>,
}

impl VersionSet {
    pub fn is_empty(&self) -> bool {
        !(self.yii1 || self.yii2 || self.yii3)
    }

    pub fn only_yii2(&self) -> bool {
        self.yii2 && !self.yii1 && !self.yii3
    }

    fn add(&mut self, v: Yii, why: impl Into<String>) {
        match v {
            Yii::Yii1 => self.yii1 = true,
            Yii::Yii2 => self.yii2 = true,
            Yii::Yii3 => self.yii3 = true,
        }
        let why = why.into();
        if !self.evidence.contains(&why) {
            self.evidence.push(why);
        }
    }
}

/// What a single file is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FileVersion {
    Yii1,
    Yii2,
    Yii3,
    /// Yii 1 and Yii 2 in the same file (the official migration setup).
    /// Only Yii 2 constructs are handled there.
    Mixed,
    Unknown,
}

impl FileVersion {
    /// Whether Yii 2 features may run in this file.
    pub fn allows_yii2(self) -> bool {
        matches!(self, FileVersion::Yii2 | FileVersion::Mixed)
    }

    pub fn parse(s: &str) -> Option<FileVersion> {
        match s.trim().to_ascii_lowercase().as_str() {
            "yii1" | "1" | "yii1.1" => Some(FileVersion::Yii1),
            "yii2" | "2" => Some(FileVersion::Yii2),
            "yii3" | "3" => Some(FileVersion::Yii3),
            "mixed" => Some(FileVersion::Mixed),
            "none" | "unknown" | "off" => Some(FileVersion::Unknown),
            _ => None,
        }
    }
}

/// Classifies a composer package name.
pub fn package_version(name: &str) -> Option<Yii> {
    let name = name.to_ascii_lowercase();
    if name == "yiisoft/yii2" || name == "yiisoft/yii2-dev" {
        return Some(Yii::Yii2);
    }
    if name == "yiisoft/yii" {
        return Some(Yii::Yii1);
    }
    // Yii 3 application packages. Standalone yiisoft/* libraries (arrays,
    // strings, ...) can also be used by Yii 2 projects, so they don't count.
    if name.starts_with("yiisoft/yii-") || name == "yiisoft/config" || name == "yiisoft/app" {
        return Some(Yii::Yii3);
    }
    None
}

/// Reads which Yii versions a directory with a `composer.json` uses.
pub fn detect_root_versions(dir: &Path) -> VersionSet {
    let mut set = VersionSet::default();
    let mut found_lock = false;
    if let Some(names) = read_lock_packages(&dir.join("composer.lock")) {
        found_lock = true;
        for n in names {
            if let Some(v) = package_version(&n) {
                set.add(v, format!("composer.lock: {n}"));
            }
        }
    } else if let Some(names) = read_installed_json(&dir.join("vendor/composer/installed.json")) {
        found_lock = true;
        for n in names {
            if let Some(v) = package_version(&n) {
                set.add(v, format!("vendor/composer/installed.json: {n}"));
            }
        }
    }
    if !found_lock {
        if let Some(names) = read_composer_requires(&dir.join("composer.json")) {
            for n in names {
                if let Some(v) = package_version(&n) {
                    set.add(v, format!("composer.json: {n}"));
                }
            }
        }
    }
    if dir.join("vendor/yiisoft/yii2/BaseYii.php").is_file() {
        set.add(Yii::Yii2, "vendor/yiisoft/yii2/BaseYii.php");
    }
    if dir.join("vendor/yiisoft/yii/framework/YiiBase.php").is_file() {
        set.add(Yii::Yii1, "vendor/yiisoft/yii/framework/YiiBase.php");
    }
    if is_yii1_framework_copy(dir) {
        set.add(Yii::Yii1, "framework/YiiBase.php");
    }
    set
}

/// A Yii 1.1 framework copied into the repository (common before Composer).
pub fn is_yii1_framework_copy(dir: &Path) -> bool {
    dir.join("framework/YiiBase.php").is_file() || dir.join("framework/yii.php").is_file()
}

fn read_json(path: &Path) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn names_from(list: Option<&serde_json::Value>) -> Vec<String> {
    list.and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|p| p.get("name").and_then(|n| n.as_str()).map(String::from)).collect())
        .unwrap_or_default()
}

fn read_lock_packages(path: &Path) -> Option<Vec<String>> {
    let json = read_json(path)?;
    let mut names = names_from(json.get("packages"));
    names.extend(names_from(json.get("packages-dev")));
    Some(names)
}

fn read_installed_json(path: &Path) -> Option<Vec<String>> {
    let json = read_json(path)?;
    // Composer 2: {"packages": [...]}, Composer 1: [...]
    if json.is_array() {
        Some(names_from(Some(&json)))
    } else {
        Some(names_from(json.get("packages")))
    }
}

fn read_composer_requires(path: &Path) -> Option<Vec<String>> {
    let json = read_json(path)?;
    let mut names = Vec::new();
    for key in ["require", "require-dev"] {
        if let Some(obj) = json.get(key).and_then(|v| v.as_object()) {
            names.extend(obj.keys().cloned());
        }
    }
    Some(names)
}

/// Version hints found inside one file's text.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct FileSignals {
    pub yii1: bool,
    pub yii2: bool,
    pub yii3: bool,
}

/// Cheap textual scan for version hints. It deliberately looks only for
/// constructs that exist in exactly one Yii version.
pub fn file_signals(text: &str) -> FileSignals {
    let mut s = FileSignals::default();
    // Yii 2: the `yii\` namespace and the static `$app` property.
    if text.contains("Yii::$app") || contains_ns_ref(text, "yii\\") {
        s.yii2 = true;
    }
    // Yii 3: the `Yiisoft\` namespace.
    if contains_ns_ref(text, "Yiisoft\\") {
        s.yii3 = true;
    }
    // Yii 1.1: `Yii::app()`, `Yii::import()`, and core classes prefixed with C.
    if text.contains("Yii::app()") || text.contains("Yii::import(") || has_yii1_base_class(text) {
        s.yii1 = true;
    }
    s
}

/// Finds `prefix` used as the start of a namespace (after `use `, `\`, `new `,
/// a quote, or `extends `), case-sensitively.
fn contains_ns_ref(text: &str, prefix: &str) -> bool {
    let bytes = text.as_bytes();
    let mut start = 0;
    while let Some(i) = text[start..].find(prefix) {
        let at = start + i;
        let prev = if at == 0 { b' ' } else { bytes[at - 1] };
        if matches!(prev, b' ' | b'\\' | b'\'' | b'"' | b'(' | b'\t' | b'\n' | b',' | b'|') {
            return true;
        }
        start = at + prefix.len();
    }
    false
}

const YII1_BASE_CLASSES: &[&str] = &[
    "CController",
    "CActiveRecord",
    "CFormModel",
    "CModel",
    "CWidget",
    "CComponent",
    "CApplicationComponent",
    "CConsoleCommand",
    "CWebModule",
    "CModule",
    "CBehavior",
    "CActiveRecordBehavior",
    "CPortlet",
    "CAction",
    "CWebUser",
    "CUserIdentity",
    "CDbMigration",
    "CValidator",
    "CFilter",
];

fn has_yii1_base_class(text: &str) -> bool {
    YII1_BASE_CLASSES.iter().any(|c| {
        let pat = format!("extends {c}");
        text.match_indices(&pat).any(|(i, _)| {
            let after = text[i + pat.len()..].chars().next();
            !matches!(after, Some(ch) if ch.is_alphanumeric() || ch == '_' || ch == '\\')
        })
    }) || text.contains("CHtml::")
}

/// Combines what the root uses with what the file contains.
pub fn classify(root: &VersionSet, signals: &FileSignals) -> FileVersion {
    if !root.yii2 {
        // Nothing of ours here. Report the root's version when unambiguous.
        return match (root.yii1, root.yii3) {
            (true, false) => FileVersion::Yii1,
            (false, true) => FileVersion::Yii3,
            _ => FileVersion::Unknown,
        };
    }
    let y2 = signals.yii2;
    let y1 = signals.yii1;
    let y3 = signals.yii3;
    if root.only_yii2() {
        return match (y1, y2) {
            (true, true) => FileVersion::Mixed,
            (true, false) => FileVersion::Yii1,
            _ => FileVersion::Yii2,
        };
    }
    // The root uses Yii 2 and another version: only the file can tell.
    if y2 && y1 && root.yii1 {
        return FileVersion::Mixed;
    }
    if y2 && !y1 {
        // `Yii::$app` and the `yii\` namespace exist only in Yii 2, even when the
        // same file also uses a standalone Yii 3 era library.
        return FileVersion::Yii2;
    }
    if y1 && !y2 && root.yii1 {
        return FileVersion::Yii1;
    }
    if y3 && !y2 && root.yii3 {
        return FileVersion::Yii3;
    }
    FileVersion::Unknown
}

/// Directories never scanned when looking for project roots.
pub fn skip_dir(name: &str) -> bool {
    name.starts_with('.')
        || matches!(name, "vendor" | "node_modules" | "runtime" | "bower_components" | "target" | "storage")
}

/// Finds candidate project roots under `dir` (inclusive), up to `max_depth` levels.
pub fn find_roots(dir: &Path, max_depth: usize) -> BTreeSet<PathBuf> {
    let mut out = BTreeSet::new();
    walk_roots(dir, 0, max_depth, &mut out);
    out
}

fn walk_roots(dir: &Path, depth: usize, max_depth: usize, out: &mut BTreeSet<PathBuf>) {
    if dir.join("composer.json").is_file() || is_yii1_framework_copy(dir) {
        out.insert(dir.to_path_buf());
    }
    if depth >= max_depth {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .filter(|e| !skip_dir(&e.file_name().to_string_lossy()))
        .map(|e| e.path())
        .collect();
    dirs.sort();
    for d in dirs {
        // A Yii 1 framework copy is not itself a project to scan into.
        if d.file_name().map(|n| n == "framework").unwrap_or(false) && is_yii1_framework_copy(dir) {
            continue;
        }
        walk_roots(&d, depth + 1, max_depth, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_names() {
        assert_eq!(package_version("yiisoft/yii2"), Some(Yii::Yii2));
        assert_eq!(package_version("yiisoft/yii2-debug"), None);
        assert_eq!(package_version("yiisoft/yii"), Some(Yii::Yii1));
        assert_eq!(package_version("yiisoft/yii-runner-http"), Some(Yii::Yii3));
        assert_eq!(package_version("yiisoft/config"), Some(Yii::Yii3));
        assert_eq!(package_version("yiisoft/arrays"), None);
    }

    #[test]
    fn signals() {
        let s = file_signals("<?php\nnamespace app\\controllers;\nuse yii\\web\\Controller;\n");
        assert!(s.yii2 && !s.yii1 && !s.yii3);
        let s = file_signals("<?php\nclass SiteController extends CController {}\n");
        assert!(s.yii1 && !s.yii2);
        let s = file_signals("<?php\nclass A extends CControllerX {}\n");
        assert!(!s.yii1);
        let s = file_signals("<?php\nuse Yiisoft\\Router\\Route;\n");
        assert!(s.yii3 && !s.yii2);
        let s = file_signals("<?php echo Yii::app()->name; echo Yii::$app->name;");
        assert!(s.yii1 && s.yii2);
        // `myyii\` is not `yii\`
        let s = file_signals("<?php use myyii\\Foo;");
        assert!(!s.yii2);
    }

    #[test]
    fn classification() {
        let yii2 = VersionSet { yii2: true, ..Default::default() };
        let mixed = VersionSet { yii1: true, yii2: true, ..Default::default() };
        let none = VersionSet::default();
        let y1 = FileSignals { yii1: true, ..Default::default() };
        let y2 = FileSignals { yii2: true, ..Default::default() };
        let both = FileSignals { yii1: true, yii2: true, ..Default::default() };
        let nothing = FileSignals::default();
        assert_eq!(classify(&yii2, &nothing), FileVersion::Yii2);
        assert_eq!(classify(&yii2, &y1), FileVersion::Yii1);
        assert_eq!(classify(&mixed, &nothing), FileVersion::Unknown);
        assert_eq!(classify(&mixed, &y2), FileVersion::Yii2);
        assert_eq!(classify(&mixed, &both), FileVersion::Mixed);
        assert_eq!(classify(&none, &y2), FileVersion::Unknown);
    }
}
