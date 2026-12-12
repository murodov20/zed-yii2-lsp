//! Layer 2 (off unless `php.enabled`): run the application's entry script
//! with PHP to read the configuration the static reader could not work out.
//!
//! A helper file is put before the entry script (`auto_prepend_file`). It
//! declares `yii\base\Application` (and the web/console subclasses) itself,
//! so `new Application($config)` only prints the config and stops: no
//! request is handled and no command runs. Only the project's own bootstrap
//! code (the entry script, config files and what they include) runs.

use crate::project::{Alias, App, Component, ComponentSource};
use crate::settings::PhpSettings;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const MARKER: &str = "@@YII2LSP-CONFIG@@";
pub const HELPER: &str = "capture.php";

pub const HELPER_SOURCE: &str = r#"<?php
// Written by yii2-lsp (php.enabled). It is prepended to the application's
// entry script: the application object only reports its config and exits.
namespace yii\base {
    if (!class_exists('yii\base\Application', false)) {
        class Application
        {
            public function __construct($config = [])
            {
                \Yii2LspCapture::report($this, $config);
            }

            public function run()
            {
                return 0;
            }
        }
    }
}

namespace yii\web {
    if (!class_exists('yii\web\Application', false)) {
        class Application extends \yii\base\Application
        {
        }
    }
}

namespace yii\console {
    if (!class_exists('yii\console\Application', false)) {
        class Application extends \yii\base\Application
        {
        }
    }
}

namespace {
    final class Yii2LspCapture
    {
        private static function clean($v, $depth = 0)
        {
            if ($depth > 12) {
                return null;
            }
            if ($v instanceof \Closure) {
                $r = new \ReflectionFunction($v);
                $t = $r->getReturnType();
                return ['__closure' => $t instanceof \ReflectionNamedType ? $t->getName() : null];
            }
            if (is_object($v)) {
                return ['__object' => get_class($v)];
            }
            if (is_array($v)) {
                $out = [];
                foreach ($v as $k => $x) {
                    $out[$k] = self::clean($x, $depth + 1);
                }
                return $out;
            }
            if (is_resource($v)) {
                return null;
            }
            return $v;
        }

        public static function report($app, $config)
        {
            $aliases = [];
            if (class_exists('Yii', false) && isset(\Yii::$aliases) && is_array(\Yii::$aliases)) {
                foreach (\Yii::$aliases as $root => $v) {
                    if (is_array($v)) {
                        foreach ($v as $name => $path) {
                            $aliases[$name] = $path;
                        }
                    } else {
                        $aliases[$root] = $v;
                    }
                }
            }
            $data = ['class' => get_class($app), 'config' => self::clean($config), 'aliases' => $aliases];
            echo "\n@@YII2LSP-CONFIG@@" . json_encode($data, JSON_PARTIAL_OUTPUT_ON_ERROR | JSON_UNESCAPED_SLASHES) . "\n";
            exit(0);
        }
    }
}
"#;

/// What PHP reported for one application.
#[derive(Debug, Default)]
pub struct Captured {
    pub class: String,
    pub config: serde_json::Value,
    pub aliases: BTreeMap<String, String>,
}

/// Host path -> path as PHP sees it.
pub fn to_php(p: &Path, map: &BTreeMap<String, String>) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    for (host, guest) in map {
        let host = host.trim_end_matches('/');
        if s == host || s.starts_with(&format!("{host}/")) {
            return format!("{}{}", guest.trim_end_matches('/'), &s[host.len()..]);
        }
    }
    s
}

/// Path as PHP reports it -> host path.
pub fn from_php(s: &str, map: &BTreeMap<String, String>) -> String {
    for (host, guest) in map {
        let guest = guest.trim_end_matches('/');
        if s == guest || s.starts_with(&format!("{guest}/")) {
            return format!("{}{}", host.trim_end_matches('/'), &s[guest.len()..]);
        }
    }
    s.to_string()
}

pub fn parse_output(out: &str, map: &BTreeMap<String, String>) -> Option<Captured> {
    let at = out.rfind(MARKER)?;
    let json = out[at + MARKER.len()..].lines().next()?;
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let mut c = Captured {
        class: v.get("class")?.as_str()?.to_string(),
        config: v.get("config").cloned().unwrap_or_default(),
        ..Default::default()
    };
    if let Some(a) = v.get("aliases").and_then(|a| a.as_object()) {
        for (k, p) in a {
            if let Some(p) = p.as_str() {
                let host = if p.starts_with('/') { from_php(p, map) } else { p.to_string() };
                c.aliases.insert(k.clone(), host);
            }
        }
    }
    Some(c)
}

/// Runs the entry script and returns what it reported, or why it failed.
pub fn capture(root: &Path, entry: &Path, php: &PhpSettings) -> Result<Captured, String> {
    let dir = root.join(crate::feat::stubs::DIR);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let ignore = dir.join(".gitignore");
    if !ignore.exists() {
        let _ = std::fs::write(&ignore, "*\n");
    }
    let helper = dir.join(HELPER);
    if std::fs::read_to_string(&helper).ok().as_deref() != Some(HELPER_SOURCE) {
        std::fs::write(&helper, HELPER_SOURCE).map_err(|e| e.to_string())?;
    }
    let (program, pre) = php.command.split_first().ok_or("php.command is empty")?;
    let prepend = to_php(&helper, &php.path_map);
    if prepend.contains('"') {
        return Err(format!("{prepend}: the path contains a double quote"));
    }
    let mut cmd = Command::new(program);
    cmd.args(pre)
        .arg("-d")
        // Quoted: unquoted ini values treat `~` (Windows short names), `!`, `|`
        // and `&` as operators.
        .arg(format!("auto_prepend_file=\"{prepend}\""))
        .arg("-d")
        .arg("display_errors=stderr")
        .arg(to_php(entry, &php.path_map))
        .current_dir(entry.parent().unwrap_or(root))
        .env("YII2_LSP", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("{program}: {e}"))?;
    let mut stdout = child.stdout.take().ok_or("no stdout")?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + Duration::from_millis(php.timeout_ms.max(100));
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("PHP did not finish in {} ms", php.timeout_ms));
            }
        }
    }
    let out = String::from_utf8_lossy(&reader.join().unwrap_or_default()).into_owned();
    parse_output(&out, &php.path_map).ok_or_else(|| {
        let mut err = String::new();
        if let Some(mut e) = child.stderr.take() {
            let _ = e.read_to_string(&mut err);
        }
        let first = err.lines().find(|l| !l.trim().is_empty()).unwrap_or("no config was reported");
        format!("{}: {first}", entry.display())
    })
}

fn class_of(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => Some(s.trim_start_matches('\\').to_string()),
        serde_json::Value::Object(o) => o
            .get("class")
            .or_else(|| o.get("__class"))
            .or_else(|| o.get("__object"))
            .or_else(|| o.get("__closure"))
            .and_then(|c| c.as_str())
            .map(|s| s.trim_start_matches('\\').to_string()),
        _ => None,
    }
}

/// Fills what the static reader left open with what PHP reported. Static
/// results with a known value stay as they are (they carry source positions).
pub fn merge(app: &mut App, c: &Captured) {
    if app.class.is_empty() || app.class == "yii\\base\\Application" {
        app.class = c.class.clone();
    }
    if let Some(comps) = c.config.get("components").and_then(|v| v.as_object()) {
        for (id, v) in comps {
            let class = class_of(v);
            let identity =
                v.get("identityClass").and_then(|i| i.as_str()).map(|s| s.trim_start_matches('\\').to_string());
            let entry = app.components.entry(id.clone()).or_insert_with(|| Component {
                id: id.clone(),
                class: None,
                source: ComponentSource::Runtime,
                origin: None,
                conditional: false,
                identity_class: None,
            });
            if entry.class.is_none() {
                entry.class = class;
            }
            if entry.identity_class.is_none() {
                entry.identity_class = identity;
            }
        }
    }
    for (name, value) in &c.aliases {
        let a = app.aliases.entry(name.clone()).or_insert_with(|| Alias {
            value: None,
            origin: None,
            source: "php".into(),
        });
        if a.value.is_none() {
            a.value = Some(value.clone());
        }
    }
    if let Ok(cfg) = serde_json::from_value::<serde_json::Value>(c.config.clone()) {
        merge_config(&mut app.config, &cfg);
    }
}

/// Adds keys PHP reported that the static config lacks or left unknown.
fn merge_config(arr: &mut crate::eval::PhpArray, v: &serde_json::Value) {
    use crate::eval::{Entry, Key, Value};
    let Some(obj) = v.as_object() else { return };
    for (k, x) in obj {
        let pos = arr.entries.iter().position(|e| e.key.as_str() == Some(k.as_str()));
        match pos {
            Some(i) => match (&mut arr.entries[i].value, x) {
                (Value::Array(inner), serde_json::Value::Object(_)) => merge_config(inner, x),
                (val @ Value::Unknown, _) => *val = from_json(x),
                _ => {}
            },
            None => arr.entries.push(Entry {
                key: Key::Str(k.clone()),
                value: from_json(x),
                origin: None,
                conditional: false,
            }),
        }
    }
}

fn from_json(v: &serde_json::Value) -> crate::eval::Value {
    use crate::eval::{Entry, Key, PhpArray, Value};
    match v {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(b) => Value::Bool(*b),
        serde_json::Value::Number(n) => {
            n.as_i64().map(Value::Int).unwrap_or_else(|| Value::Float(n.as_f64().unwrap_or(0.0)))
        }
        serde_json::Value::String(s) => Value::Str(s.clone()),
        serde_json::Value::Array(a) => Value::Array(PhpArray {
            entries: a
                .iter()
                .enumerate()
                .map(|(i, x)| Entry { key: Key::Int(i as i64), value: from_json(x), origin: None, conditional: false })
                .collect(),
            partial: false,
        }),
        serde_json::Value::Object(o) if o.contains_key("__closure") || o.contains_key("__object") => Value::Unknown,
        serde_json::Value::Object(o) => Value::Array(PhpArray {
            entries: o
                .iter()
                .map(|(k, x)| Entry { key: Key::Str(k.clone()), value: from_json(x), origin: None, conditional: false })
                .collect(),
            partial: false,
        }),
    }
}

/// Runs layer 2 for every application with an entry script.
pub fn enrich(root: &Path, apps: &mut [App], php: &PhpSettings, notes: &mut Vec<String>) {
    for app in apps.iter_mut() {
        let Some(entry) = app.entry.clone() else { continue };
        match capture(root, &entry, php) {
            Ok(c) => merge(app, &c),
            Err(e) => notes.push(format!("php: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_mapping() {
        let map: BTreeMap<String, String> = [("/home/me/site".to_string(), "/app".to_string())].into_iter().collect();
        assert_eq!(to_php(Path::new("/home/me/site/web/index.php"), &map), "/app/web/index.php");
        assert_eq!(to_php(Path::new("/home/me/sites/x"), &map), "/home/me/sites/x");
        assert_eq!(from_php("/app/vendor/x", &map), "/home/me/site/vendor/x");
        let out = "noise\n@@YII2LSP-CONFIG@@{\"class\":\"yii\\\\web\\\\Application\",\"config\":{},\"aliases\":{\"@app\":\"/app\"}}\n";
        let c = parse_output(out, &map).unwrap();
        assert_eq!(c.class, "yii\\web\\Application");
        assert_eq!(c.aliases["@app"], "/home/me/site");
    }
}
