//! User settings: `.yii2-lsp.json` in a project directory, and the
//! `initialization_options` the editor sends (Zed: `lsp.yii2.initialization_options`).
//! Both use the same shape; values in `.yii2-lsp.json` win for that directory.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

pub const SETTINGS_FILE: &str = ".yii2-lsp.json";

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    /// Set to `false` to switch the server off for this directory.
    pub enabled: Option<bool>,
    /// If non-empty, only files matching one of these globs are handled.
    pub include: Vec<String>,
    /// Files matching these globs are never handled.
    pub exclude: Vec<String>,
    /// Glob -> "yii1" | "yii2" | "yii3" | "mixed" | "none". Wins over detection.
    pub version_overrides: BTreeMap<String, String>,
    /// Explicit applications. An entry with the same name as a discovered
    /// application replaces it; others are added.
    pub applications: Vec<AppSettings>,
    /// Constants used to decide `if (YII_ENV_DEV)` style branches, e.g. {"YII_ENV": "dev"}.
    pub env: BTreeMap<String, serde_json::Value>,
    /// Component ID -> class, applied to every application of the project.
    pub components: BTreeMap<String, String>,
    /// Alias -> path (relative to the settings file's directory, or absolute).
    pub aliases: BTreeMap<String, String>,
    /// Optional second layer: run PHP to read what static analysis can't.
    pub php: Option<PhpSettings>,
    /// IDE helper stubs in `.zed/.yii2-lsp/`.
    pub stubs: Option<StubSettings>,
    /// Diagnostic code -> "error" | "warning" | "info" | "hint" | "off".
    pub diagnostics: BTreeMap<String, String>,
    /// Logging verbosity: "error", "warn", "info" (default), "debug".
    pub log_level: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct PhpSettings {
    /// Off unless the user turns it on: it runs the project's bootstrap code.
    pub enabled: bool,
    /// Command that runs PHP, e.g. `["php"]` or
    /// `["docker", "compose", "exec", "-T", "app", "php"]`.
    pub command: Vec<String>,
    /// Milliseconds before the PHP process is stopped.
    pub timeout_ms: u64,
    /// Host path prefix -> path prefix as PHP sees it (for containers).
    pub path_map: BTreeMap<String, String>,
}

impl Default for PhpSettings {
    fn default() -> Self {
        PhpSettings { enabled: false, command: vec!["php".into()], timeout_ms: 10_000, path_map: BTreeMap::new() }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct StubSettings {
    /// Write the IDE helper files in `.zed/.yii2-lsp/` automatically (default true).
    pub write: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
    Info,
    Hint,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct AppSettings {
    pub name: String,
    /// "web" | "console"
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub class: Option<String>,
    /// Directories (relative) whose files belong to this application.
    pub paths: Vec<String>,
    pub entry: Option<String>,
    /// Config files merged in order with `ArrayHelper::merge()`.
    pub config: Vec<String>,
    /// Files run before the config (they usually call `Yii::setAlias()`).
    pub bootstrap: Vec<String>,
}

impl Settings {
    pub fn from_json(value: &serde_json::Value) -> Result<Settings, String> {
        serde_json::from_value(value.clone()).map_err(|e| e.to_string())
    }

    /// Reads `.yii2-lsp.json` from `dir`, if present.
    pub fn load_dir(dir: &Path) -> Option<Result<Settings, String>> {
        let path = dir.join(SETTINGS_FILE);
        let text = std::fs::read_to_string(&path).ok()?;
        Some(serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display())))
    }

    pub fn php_settings(&self) -> PhpSettings {
        self.php.clone().unwrap_or_default()
    }

    pub fn write_stubs(&self) -> bool {
        self.stubs.as_ref().and_then(|s| s.write).unwrap_or(true)
    }

    /// Severity for a diagnostic code, `None` when switched off.
    pub fn severity(&self, code: &str, default: Option<Severity>) -> Option<Severity> {
        match self.diagnostics.get(code).map(|s| s.to_ascii_lowercase()) {
            Some(s) => match s.as_str() {
                "error" => Some(Severity::Error),
                "warning" | "warn" => Some(Severity::Warning),
                "info" | "information" => Some(Severity::Info),
                "hint" => Some(Severity::Hint),
                "off" | "none" | "false" => None,
                _ => default,
            },
            None => default,
        }
    }

    /// Fields set in `other` replace ours (maps are merged key by key).
    pub fn overlay(&self, other: &Settings) -> Settings {
        let mut s = self.clone();
        if other.enabled.is_some() {
            s.enabled = other.enabled;
        }
        if !other.include.is_empty() {
            s.include = other.include.clone();
        }
        s.exclude.extend(other.exclude.iter().cloned());
        s.version_overrides.extend(other.version_overrides.clone());
        if !other.applications.is_empty() {
            s.applications = other.applications.clone();
        }
        s.env.extend(other.env.clone());
        s.components.extend(other.components.clone());
        s.aliases.extend(other.aliases.clone());
        if other.php.is_some() {
            s.php = other.php.clone();
        }
        if other.stubs.is_some() {
            s.stubs = other.stubs.clone();
        }
        s.diagnostics.extend(other.diagnostics.clone());
        if other.log_level.is_some() {
            s.log_level = other.log_level.clone();
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_documented_shape() {
        let json = serde_json::json!({
            "applications": [{
                "name": "frontend", "type": "web", "class": "common\\components\\WebApplication",
                "paths": ["frontend", "common"], "entry": "frontend/web/index.php",
                "config": ["common/config/main.php", "frontend/config/main.php"],
                "bootstrap": ["common/config/bootstrap.php"]
            }],
            "env": {"YII_ENV": "dev"},
            "components": {"cache": "yii\\redis\\Cache"},
            "aliases": {"@uploads": "storage/uploads"},
            "php": {"enabled": false, "command": ["php"], "timeoutMs": 5000},
            "diagnostics": {"view-not-found": "error", "unknown-route": "off"},
            "stubs": {"write": true},
            "include": ["app/**"],
            "exclude": ["legacy/**"],
            "versionOverrides": {"legacy/**": "yii1"}
        });
        let s = Settings::from_json(&json).unwrap();
        assert_eq!(s.applications[0].kind.as_deref(), Some("web"));
        assert_eq!(s.version_overrides["legacy/**"], "yii1");
        assert_eq!(s.components["cache"], "yii\\redis\\Cache");
        assert_eq!(s.php_settings().timeout_ms, 5000);
        assert!(s.write_stubs());
        assert_eq!(s.severity("view-not-found", None), Some(Severity::Error));
        assert_eq!(s.severity("unknown-route", Some(Severity::Warning)), None);
        assert_eq!(s.severity("other", Some(Severity::Hint)), Some(Severity::Hint));
    }
}
