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
    /// Reserved for later phases (running PHP to read the config).
    pub php: Option<serde_json::Value>,
    /// Reserved for later phases (stub generation).
    pub stubs: Option<serde_json::Value>,
    /// Logging verbosity: "error", "warn", "info" (default), "debug".
    pub log_level: Option<String>,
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
            "php": {"enabled": false, "command": ["php"]},
            "stubs": {"write": true},
            "include": ["app/**"],
            "exclude": ["legacy/**"],
            "versionOverrides": {"legacy/**": "yii1"}
        });
        let s = Settings::from_json(&json).unwrap();
        assert_eq!(s.applications[0].kind.as_deref(), Some("web"));
        assert_eq!(s.version_overrides["legacy/**"], "yii1");
        assert_eq!(s.components["cache"], "yii\\redis\\Cache");
    }
}
