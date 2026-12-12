# zed-yii2-lsp

A language server for the [Yii 2](https://www.yiiframework.com/) PHP framework, plus a
[Zed](https://zed.dev) extension that runs it.

It runs **next to** your normal PHP language server (phpactor, Intelephense, ...) and only
adds what those servers cannot know: the components configured for your Yii 2
applications. It is quiet everywhere else.

> Status: **phase 1** (foundation). It understands your project; editor features are
> limited to `Yii::$app->` components for now.

## What it does today

- **Finds your Yii 2 applications** by reading entry scripts (`web/index.php`, `yii`) and
  config files statically: basic and advanced templates, several applications in one
  repository, custom application classes, `ArrayHelper::merge()`, `require`, `__DIR__`,
  `::class`, `$config['components'][...] = ...`, `if (YII_ENV_DEV)` blocks (marked as
  conditional), `UnsetArrayValue`, `Yii::setAlias()`, extension aliases. It never runs
  your PHP code and never reads `vendor/` sources.
- **Keeps Yii 1, Yii 2 and Yii 3 apart.** Each composer root is checked (`composer.lock`,
  `vendor/composer/installed.json`, `composer.json`, Yii 1 framework copies). Files in a
  Yii 1 or Yii 3 part of the repository get nothing from this server, even if they contain
  `Yii::$app`. In a root that uses both Yii 1 and Yii 2, each file is judged by what it
  uses. When unsure, the server stays silent.
- **`Yii::$app->` completion** for components configured in *your* config (for example
  `Yii::$app->settings`), with the class and where it is configured. Stock properties such
  as `db`, `cache` or `user` are left to your PHP server, which already knows them.
- **Hover** on `Yii::$app->component`: the configured class per application and the config
  file and line.
- **Go to definition** on `Yii::$app->component`: jumps to the component's entry in the
  config file.

### Playing nicely with other PHP servers

- In a project without Yii 2 the server announces **no features at all**.
- It never announces rename, document symbols/outline, document highlight or formatting
  (Zed sends those to the first PHP server only, and they belong to phpactor/Intelephense).
- Completion, hover and definition answer only inside `Yii::$app->...` in Yii 2 files; for
  anything else they return nothing.
- It writes no files into your project.

## Install in Zed (dev extension)

The extension is not in the Zed extension registry yet.

1. Install the server binary (Rust toolchain needed):

   ```sh
   cargo install --git https://github.com/murodov20/zed-yii2-lsp yii2-lsp
   ```

   Make sure `~/.cargo/bin` is on the `PATH` Zed sees. (Once there is a GitHub release,
   the extension downloads the binary itself.)

2. Install the Rust target the extension needs:

   ```sh
   rustup target add wasm32-wasip2
   ```

3. Clone this repository. In Zed run **zed: install dev extension** and pick the
   `zed-extension` folder.

4. Open a Yii 2 project. Zed's PHP `language_servers` default ends with `"..."`, which
   enables extra servers like this one. If you set your own list, add `"yii2"`:

   ```json
   {
     "languages": {
       "PHP": {
         "language_servers": ["phpactor", "yii2", "..."]
       }
     }
   }
   ```

Optional Zed settings:

```json
{
  "lsp": {
    "yii2": {
      "binary": { "path": "/path/to/yii2-lsp" },
      "initialization_options": {
        "logLevel": "debug",
        "env": { "YII_ENV": "dev" }
      }
    }
  }
}
```

Logs go to Zed's language server log (**dev: open language server logs**).

## Project settings: `.yii2-lsp.json`

Put this file in a project root (next to `composer.json`) when detection needs help. The
same keys work in `lsp.yii2.initialization_options`; the file wins for its directory.

```json
{
  "enabled": true,
  "include": ["src/**", "config/**"],
  "exclude": ["legacy-scripts/**"],
  "versionOverrides": { "old/**": "yii1", "tools/**": "none" },
  "env": { "YII_ENV": "dev" },
  "components": { "cache": "yii\\redis\\Cache" },
  "aliases": { "@uploads": "storage/uploads" },
  "applications": [
    {
      "name": "api",
      "type": "web",
      "class": "app\\api\\Application",
      "paths": ["api"],
      "bootstrap": ["common/config/bootstrap.php"],
      "config": ["common/config/main.php", "api/config/main.php"]
    }
  ]
}
```

- `include` / `exclude`: globs (`**`, `*`, `?`) relative to the file's directory.
- `versionOverrides`: glob to `yii1`, `yii2`, `yii3`, `mixed` or `none`.
- `env`: constants used to decide `if (YII_ENV_DEV)` style branches.
- `components`, `aliases`: added to every application of the project.
- `applications`: an entry with the same name as a detected application replaces it;
  others are added.

## See what the server sees

```sh
yii2-lsp inspect path/to/project
yii2-lsp inspect path/to/project --file path/to/project/controllers/SiteController.php
```

prints the detected roots, Yii versions, applications, components, aliases and, with
`--file`, which version and applications a file belongs to and why.

## Not done yet

- Model/ActiveRecord attributes, relations, `render()` view paths, routes, behaviors,
  DI container, migrations, i18n, diagnostics: later phases.
- Configs that are built at runtime (values from a database, complex functions) are only
  partly understood; unknown parts are skipped, not guessed.
- The extension has been built for `wasm32-wasip2`, but has not yet been tried inside a
  running Zed.

## Repository layout

- `crates/yii2-lsp`: the language server (Rust, LSP over stdio).
- `crates/yii2-lsp/tests/fixtures`: basic, advanced, custom and mixed Yii 1/2/3 projects
  used by the tests.
- `zed-extension`: the Zed extension (Rust, compiled to WebAssembly).
- `scripts/check-licenses.sh`: fails if any dependency is not permissively licensed.

Development:

```sh
cargo test
cargo clippy --all-targets
(cd zed-extension && cargo build --release --target wasm32-wasip2)
./scripts/check-licenses.sh
```

## License

MIT, see [LICENSE](LICENSE). All dependencies are MIT, Apache-2.0 or similarly
permissive licenses; `scripts/check-licenses.sh` checks this in CI.

---

## O'zbekcha

**zed-yii2-lsp** — Yii 2 uchun til serveri va Zed kengaytmasi. U phpactor yoki
Intelephense o'rniga emas, ular bilan **birga** ishlaydi va faqat ular bilmaydigan narsani
qo'shadi: sizning konfiguratsiyangizdagi `Yii::$app` komponentlarini.

- Yii 1, Yii 2 va Yii 3 bitta repoda bo'lsa ham bir-biriga aralashmaydi: Yii 1 va Yii 3
  fayllarida server hech narsa qilmaydi. Ishonchi komil bo'lmasa, jim turadi.
- Loyihadagi PHP kodini ishga tushirmaydi, konfiguratsiyani statik o'qiydi.
- Yii 2 bo'lmagan loyihada hech qanday imkoniyat e'lon qilmaydi.

O'rnatish (dev extension):

1. `cargo install --git https://github.com/murodov20/zed-yii2-lsp yii2-lsp`
2. `rustup target add wasm32-wasip2`
3. Reponi klon qiling, Zed'da **zed: install dev extension** buyrug'ini ishga tushirib,
   `zed-extension` papkasini tanlang.
4. Agar PHP uchun `language_servers` ro'yxatini o'zingiz yozgan bo'lsangiz, unga `"yii2"`
   qo'shing.

Loyihaga moslash uchun `.yii2-lsp.json` faylidan foydalaning (yuqoridagi namuna).
Server nimani ko'rayotganini bilish uchun: `yii2-lsp inspect <papka>`.
