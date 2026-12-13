//! Project-model tests against the fixture projects in `tests/fixtures`.

use std::path::{Path, PathBuf};

use yii2_lsp::features;
use yii2_lsp::project::{AppKind, ComponentSource, Workspace};
use yii2_lsp::settings::Settings;
use yii2_lsp::version::FileVersion;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

fn build(name: &str) -> Workspace {
    let ws = Workspace::build(&[fixture(name)], &Settings::default());
    assert!(ws.errors.is_empty(), "errors: {:?}", ws.errors);
    ws
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn version_of(ws: &Workspace, path: &Path) -> FileVersion {
    ws.context_for(path, &read(path)).version
}

fn app_names(ws: &Workspace, path: &Path) -> Vec<String> {
    let mut names: Vec<String> = ws.context_for(path, &read(path)).apps.iter().map(|a| a.name.clone()).collect();
    names.sort();
    names
}

/// Completion ids offered at the first `Yii::$app->` (cursor right after `->`).
fn complete_after_app(ws: &Workspace, path: &Path) -> Vec<String> {
    let src = read(path);
    let offset = src.find("Yii::$app->").expect("no Yii::$app-> in file") + "Yii::$app->".len();
    let tree = features::parse(&src).unwrap();
    let ctx = ws.context_for(path, &src);
    features::complete(&src, &tree, offset, &ctx.apps).into_iter().map(|c| c.id).collect()
}

#[test]
fn basic_template() {
    let ws = build("basic");
    assert!(ws.has_yii2());
    let root = &ws.roots[0];
    let names: Vec<_> = root.apps.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["basic", "basic-console"]);

    let web = &root.apps[0];
    assert_eq!(web.kind, AppKind::Web);
    assert_eq!(web.discovered_by, "entry-script");
    let c = |id: &str| web.components.get(id).unwrap_or_else(|| panic!("missing {id}"));
    assert_eq!(c("settings").class.as_deref(), Some("app\\components\\Settings"));
    assert_eq!(c("mailer").class.as_deref(), Some("yii\\symfonymailer\\Mailer"));
    assert_eq!(c("clock").class.as_deref(), Some("app\\components\\Clock"));
    assert_eq!(c("db").class.as_deref(), Some("yii\\db\\Connection"));
    assert_eq!(c("user").identity_class.as_deref(), Some("app\\models\\User"));
    assert!(c("profiler").conditional, "profiler is only set when YII_ENV_DEV");
    assert!(!c("cache").conditional);
    assert_eq!(c("cache").source, ComponentSource::Config);
    let origin = c("cache").origin.as_ref().unwrap();
    assert!(origin.file.ends_with("config/web.php"));

    assert_eq!(web.aliases["@uploads"].value.as_deref().map(|v| v.ends_with("web/uploads")), Some(true));

    let console = &root.apps[1];
    assert_eq!(console.kind, AppKind::Console);
    assert_eq!(console.components["queue"].class.as_deref(), Some("app\\components\\Queue"));
    assert!(!console.components.contains_key("settings"));

    let ctrl = fixture("basic/controllers/SiteController.php");
    assert_eq!(version_of(&ws, &ctrl), FileVersion::Yii2);
    let ids = complete_after_app(&ws, &ctrl);
    for id in ["settings", "clock", "profiler", "queue"] {
        assert!(ids.contains(&id.to_string()), "{id} not offered: {ids:?}");
    }
    // Stock application properties are left to the generic PHP servers.
    for id in ["cache", "db", "user", "request", "mailer"] {
        assert!(!ids.contains(&id.to_string()), "{id} should be left to other servers");
    }
}

#[test]
fn advanced_template() {
    let ws = build("advanced");
    let root = &ws.roots[0];
    let names: Vec<_> = root.apps.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["backend", "console", "frontend"]);
    for app in &root.apps {
        assert_eq!(app.discovered_by, "template:advanced");
        // environments/dev/frontend/web/index.php is a template, not an entry.
        assert!(app.entry.is_none());
        assert!(app.aliases.contains_key("@common"));
        assert!(app.aliases.contains_key("@yii/bootstrap5"), "extension alias");
        assert!(app.components.contains_key("db"), "db from environments/dev main-local");
    }
    let app = |n: &str| root.apps.iter().find(|a| a.name == n).unwrap();
    assert_eq!(app("console").kind, AppKind::Console);
    assert_eq!(app("frontend").components["cart"].class.as_deref(), Some("frontend\\components\\Cart"));
    assert_eq!(app("frontend").components["user"].identity_class.as_deref(), Some("common\\models\\User"));
    assert_eq!(app("backend").components["cache"].class.as_deref(), Some("yii\\redis\\Cache"));
    assert!(!app("backend").components.contains_key("storage"), "UnsetArrayValue");
    assert!(app("frontend").components.contains_key("storage"));
    assert!(!app("backend").components.contains_key("cart"));

    assert_eq!(app_names(&ws, &fixture("advanced/common/models/User.php")), ["backend", "console", "frontend"]);
    assert_eq!(app_names(&ws, &fixture("advanced/frontend/controllers/SiteController.php")), ["frontend"]);
}

#[test]
fn custom_application() {
    let ws = build("custom");
    let root = &ws.roots[0];
    assert_eq!(root.apps.len(), 1);
    let app = &root.apps[0];
    assert_eq!(app.class, "acme\\core\\WebApplication");
    assert_eq!(app.kind, AppKind::Web, "kind follows the extends chain via PSR-4");
    assert_eq!(app.components["billing"].class.as_deref(), Some("acme\\services\\Billing"));
    assert_eq!(app.components["search"].class.as_deref(), Some("acme\\services\\Search"));
    assert_eq!(app.components["geo"].class.as_deref(), Some("acme\\services\\Geo"));
    assert_eq!(app.components["cache"].class.as_deref(), Some("yii\\redis\\Cache"));
    assert_eq!(app.components["cache"].source, ComponentSource::Settings);
    assert!(app.aliases.contains_key("@uploads"));

    let excluded = fixture("custom/legacy-scripts/run.php");
    assert!(!version_of(&ws, &excluded).allows_yii2());
    assert_eq!(version_of(&ws, &fixture("custom/src/services/Billing.php")), FileVersion::Yii2);
}

#[test]
fn mixed_repository_keeps_versions_apart() {
    let ws = build("mixed");
    let v = |p: &str| version_of(&ws, &fixture(&format!("mixed/{p}")));
    assert_eq!(v("legacy/protected/controllers/SiteController.php"), FileVersion::Yii1);
    // Contains `Yii::$app` but lives in a Yii 1 root: we stay silent.
    assert_eq!(v("legacy/protected/views/site/index.php"), FileVersion::Yii1);
    assert_eq!(v("app/controllers/SiteController.php"), FileVersion::Yii2);
    assert_eq!(v("new/src/HomeController.php"), FileVersion::Yii3);
    assert_eq!(v("bridge/protected/controllers/OldController.php"), FileVersion::Yii1);
    assert_eq!(v("bridge/src/NewService.php"), FileVersion::Yii2);
    assert_eq!(v("bridge/src/Both.php"), FileVersion::Mixed);
    assert_eq!(v("bridge/src/helpers.php"), FileVersion::Unknown);

    let legacy_view = fixture("mixed/legacy/protected/views/site/index.php");
    assert!(complete_after_app(&ws, &legacy_view).is_empty());

    let app_ctrl = fixture("mixed/app/controllers/SiteController.php");
    assert_eq!(app_names(&ws, &app_ctrl), ["app"]);
    assert!(complete_after_app(&ws, &app_ctrl).contains(&"payments".to_string()));
}

#[test]
fn no_yii2_means_no_features() {
    let ws = build("mixed/new");
    assert!(!ws.has_yii2());
    let ws = build("mixed/legacy");
    assert!(!ws.has_yii2());
}

fn has_php() -> bool {
    std::process::Command::new("php").arg("-v").output().map(|o| o.status.success()).unwrap_or(false)
}

/// Copies a fixture into a fresh temporary folder.
fn temp_copy(name: &str) -> PathBuf {
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("yii2-lsp-model-{}-{stamp}", std::process::id()));
    copy_dir(&fixture(name), &dir);
    dir
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            copy_dir(&p, &to.join(e.file_name()));
        } else {
            std::fs::copy(&p, to.join(e.file_name())).unwrap();
        }
    }
}

#[test]
fn php_layer_fills_dynamic_config() {
    // Static only: the components are unknown.
    let ws = build("dynamic");
    let app = &ws.roots[0].apps[0];
    assert!(!app.components.contains_key("queue"));

    if !has_php() {
        eprintln!("php not found, skipping the layer-2 part");
        return;
    }
    let dir = temp_copy("dynamic");
    let settings = Settings::from_json(&serde_json::json!({"php": {"enabled": true}})).unwrap();
    let ws = Workspace::build(std::slice::from_ref(&dir), &settings);
    let root = &ws.roots[0];
    assert!(root.notes.iter().all(|n| !n.starts_with("php:")), "{:?}", root.notes);
    let app = &root.apps[0];
    assert_eq!(app.components["queue"].class.as_deref(), Some("app\\components\\Queue"));
    assert_eq!(app.components["search"].class.as_deref(), Some("app\\components\\Search"));
    assert_eq!(app.components["queue"].source, ComponentSource::Runtime);
    assert_eq!(app.aliases["@storage"].value.as_deref(), Some("/srv/storage"));
    assert_eq!(root.stub_dir, dir.join(".zed/.yii2-lsp").join(dir.file_name().unwrap()));
    assert!(root.stub_dir.join("capture.php").is_file());
    assert!(!dir.join(".yii2-lsp").exists());

    // A broken entry script is reported, not fatal.
    let entry = dir.join("web/index.php");
    let good = std::fs::read_to_string(&entry).unwrap();
    std::fs::write(&entry, good.replace("(new yii", "throw new Exception('boom');\n(new yii")).unwrap();
    let ws = Workspace::build(std::slice::from_ref(&dir), &settings);
    assert!(ws.roots[0].notes.iter().any(|n| n.starts_with("php:")), "{:?}", ws.roots[0].notes);

    // Timeout.
    std::fs::write(&entry, good.replace("(new yii", "sleep(5);\n(new yii")).unwrap();
    let slow = Settings::from_json(&serde_json::json!({"php": {"enabled": true, "timeoutMs": 300}})).unwrap();
    let ws = Workspace::build(std::slice::from_ref(&dir), &slow);
    assert!(ws.roots[0].notes.iter().any(|n| n.contains("did not finish")), "{:?}", ws.roots[0].notes);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn helper_files_live_in_dot_zed_per_project() {
    use yii2_lsp::feat::stubs;
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let ws_dir = std::env::temp_dir().join(format!("yii2-lsp-multi-{}-{stamp}", std::process::id()));
    copy_dir(&fixture("basic"), &ws_dir.join("sites/shop"));
    copy_dir(&fixture("advanced"), &ws_dir.join("admin"));
    // Left by an older version: our files go, the user's file stays.
    let legacy = ws_dir.join("sites/shop/.yii2-lsp");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join("_ide_helper.php"), "<?php\n// Generated by yii2-lsp so that\n").unwrap();
    std::fs::write(legacy.join(".gitignore"), "*\n").unwrap();
    let legacy_admin = ws_dir.join("admin/.yii2-lsp");
    std::fs::create_dir_all(&legacy_admin).unwrap();
    std::fs::write(legacy_admin.join("_ide_helper.php"), "<?php\n// Generated by yii2-lsp so that\n").unwrap();
    std::fs::write(legacy_admin.join("notes.txt"), "mine").unwrap();
    // A project that is gone.
    let gone = ws_dir.join(".zed/.yii2-lsp/old-site");
    std::fs::create_dir_all(&gone).unwrap();
    std::fs::write(gone.join("_ide_helper.php"), "<?php\n// Generated by yii2-lsp so that\n").unwrap();

    let ws = Workspace::build(std::slice::from_ref(&ws_dir), &Settings::default());
    let base = ws_dir.join(".zed/.yii2-lsp");
    let dirs: Vec<PathBuf> = ws.roots.iter().filter(|r| r.versions.yii2).map(|r| r.stub_dir.clone()).collect();
    assert_eq!(dirs, [base.join("admin"), base.join("sites-shop")]);
    let (written, errors) = stubs::write_workspace(&ws, false);
    assert!(errors.is_empty(), "{errors:?}");
    assert!(written.contains(&base.join("_ide_helper.php")));

    let shop = read(&base.join("sites-shop/_ide_helper.php"));
    assert!(shop.contains("namespace yii2lsp\\SitesShop {"), "{shop}");
    assert!(shop.contains("@property \\app\\components\\Settings $settings"), "{shop}");
    assert!(!shop.contains("class Yii "), "{shop}");
    let admin = read(&base.join("admin/_ide_helper.php"));
    assert!(admin.contains("namespace yii2lsp\\Admin {"), "{admin}");
    // One class Yii for the workspace, with every project's applications.
    let shared = read(&base.join("_ide_helper.php"));
    assert_eq!(shared.matches("class Yii ").count(), 1);
    assert!(shared.contains("\\yii2lsp\\SitesShop\\"), "{shared}");
    assert!(shared.contains("\\yii2lsp\\Admin\\"), "{shared}");
    assert!(base.join(".phpstorm.meta.php").is_file());
    assert_eq!(read(&base.join(".gitignore")), "*\n");

    assert!(!legacy.exists());
    assert!(legacy_admin.join("notes.txt").is_file());
    assert!(!legacy_admin.join("_ide_helper.php").exists());
    assert!(!gone.exists());

    // Nothing changes on a second run.
    let (written, _) = stubs::write_workspace(&ws, false);
    assert!(written.is_empty(), "{written:?}");
    let _ = std::fs::remove_dir_all(&ws_dir);
}
