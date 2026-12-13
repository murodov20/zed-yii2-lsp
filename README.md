# zed-yii2-lsp

A language server for the [Yii 2](https://www.yiiframework.com/) PHP framework, plus a
[Zed](https://zed.dev) extension that runs it.

It runs **next to** your normal PHP language server (phpactor, Intelephense, ...) and only
adds what those servers cannot know: the components configured for your Yii 2
applications. It is quiet everywhere else.

## What it does

All features answer only in Yii 2 files and only at Yii-specific places. Everywhere
else the server returns nothing, so your PHP server's answers are the only ones you see.

**Project model**

- **Finds your Yii 2 applications** by reading entry scripts (`web/index.php`, `yii`) and
  config files statically: basic and advanced templates, several applications in one
  repository, custom application classes, `ArrayHelper::merge()`, `require`, `__DIR__`,
  `::class`, `$config['components'][...] = ...`, `if (YII_ENV_DEV)` blocks (marked as
  conditional), `UnsetArrayValue`, `Yii::setAlias()`, extension aliases.
- **Keeps Yii 1, Yii 2 and Yii 3 apart.** Each composer root is checked (`composer.lock`,
  `vendor/composer/installed.json`, `composer.json`, Yii 1 framework copies). Files in a
  Yii 1 or Yii 3 part of the repository get nothing from this server, even if they contain
  `Yii::$app`. When unsure, the server stays silent.
- **Class index** of your project (and, on demand, of `vendor/` via composer autoload):
  properties, setters, `@property` tags, relations (`hasOne`/`hasMany`), and database
  tables replayed from your migrations (`createTable`, `addColumn`, `dropColumn`, ...).

**Completion, hover and go to definition** (with document links and diagnostics where it
helps):

| Where | What |
| --- | --- |
| `Yii::$app->...` | components from your config (class, config file and line) |
| `$this->render('...')`, `renderPartial`, `renderAjax`, layouts, `mailer->compose()` | view files; missing view warning and a quick fix that creates the view with `@var` tags |
| `Url::to(['site/...'])`, `redirect`, `Html::a`, `errorAction`, URL rules, `AccessControl` `only`/`except` | routes from controllers, modules and `controllerMap` |
| `Yii::$app->params['...']`, `ArrayHelper::getValue($params, 'a.b')` | params keys with their values |
| `'@alias/...'` strings | aliases and the files below them |
| `rules()`, `attributeLabels()`, `scenarios()`, `$form->field($model, '...')`, `Html::active*()`, `where([...])`, `with('...')`, `DetailView`/`GridView` | model attributes, columns from migrations, relations; validator names and scenarios |
| `$model->...` | columns, relations and getters that the class does not declare itself |
| `Yii::t('category', 'message')` | categories and messages from `PhpMessageSource` files, translations on hover |
| `Alert::widget([...])`, `new Foo([...])`, `['class' => Foo::class, ...]`, component configs, validator options in `rules()`, app config keys | properties and setters you can configure |
| `->can('...')`, `'roles' => [...]`, `$auth->getRole('...')` | RBAC roles and permissions created in migrations or `rbac/items.php` |
| `AssetBundle::$css`, `$js`, `$depends` | asset files and bundles |
| `'class' => '...'`, `'identityClass' => '...'`, `Yii::createObject('...')` | class names written as strings |

**Views that depend on a condition.** Nothing is run, and `if`/`else` is not decided:
every value the code may produce is kept, and go to definition returns all the view
files that exist, so Zed shows a list to pick from.

- A `getViewPath()` override (in the controller, a base controller, a trait or a widget)
  gives one view folder per `return`. `parent::getViewPath()`, `$this->id`,
  `$this->module->getViewPath()`, `Yii::getAlias()`, `__DIR__`, `dirname()`, class
  constants, local variables and `.=` are understood. `setViewPath()` and
  `$this->viewPath = ...` add their folders too.
- The view name in `render()` may be a ternary, `?:`, `??`, `match`, a variable assigned
  in several branches (`switch` cases included), a concatenation, `sprintf('%s', ...)`
  or an interpolated string. Each branch's string is a view name with its own completion
  and go to definition; on a variable, go to definition lists every file it may render.
- A part that is only known at run time (a database value, a method call) drops just the
  candidates that need it; the others are still offered.
- `view-not-found` is reported only when none of the candidates exists and every value
  is known, and the quick fix offers one "Create view" per candidate folder (in the
  order the code returns them). At most 32 candidates are kept for one place.

**Model and object types.** Hover on these calls shows the type that only a Yii-aware
server can work out:

- `Post::find()` (and the custom query class a model's `find()` returns, with its own
  scopes like `->published()`), `->where()`, `->with()`, ... keep the active query;
  `->one()` is `Post|null`, `->all()` is `Post[]`, `Post::findOne()` / `findAll()` the
  same. Relation getters (`$post->getComments()`) give a query for the related model.
  `->asArray()` drops the model type.
- `Yii::createObject(Foo::class)`, `Yii::createObject('app\Foo')`,
  `Yii::createObject(['class' => Foo::class, ...])` and `Yii::$container->get(Foo::class)`
  are a `Foo`.

Member completion after `->` stays with phpactor/Intelephense (view files aside, see below). To let them know these
types too:

- Yii 2.0.53 and newer already describe `find()`, `one()`, `all()` and `createObject()`
  with generics in their own PHPDoc (relations since 2.0.54), which phpactor and
  Intelephense read.
- For older Yii releases, the stub file types `Yii::createObject()` with `@template`, and
  `.zed/.yii2-lsp/.phpstorm.meta.php` does the same for Intelephense (and PhpStorm).
- A code action on `$post = Post::find()->...->one();` adds `/** @var \app\models\Post|null $post */`,
  and one on the header of a custom query class adds `@method Post|null one($db = null)` and
  `@method Post[] all($db = null)` (as Gii does), when exactly one model's `find()`
  returns that class. Both work with every PHP server and every Yii release.

**Moving view files.** When you rename or move a view file or folder in Zed's project
panel, Zed asks the server first (`workspace/willRenameFiles`) and the view names that
point to it are rewritten: `render()`, `renderPartial()`, `renderAjax()`, layouts and
`mailer->compose()`, in controllers, widgets and other views (open files are edited in
their buffers). The name keeps its style (`'index'`, `'/site/x'`, `'//shared/x'`,
`'@app/views/x'`); a relative name that can't reach the new folder becomes `'//...'`. A
view's own relative names are fixed when it moves away from its partials. Only plain
names that point to exactly one file are changed: names built from variables or
conditions, and themed or conditional view folders, are left as they are. Files moved
outside Zed (in a terminal or by git) are not seen; then the `view-not-found` quick fix
"use moved view" points the name to the file when exactly one view in the project has
that file name.

**Inside view files.** The server reads which code renders each view (controllers,
widgets, other views, any `ViewContextInterface` that calls `render()`, `renderPartial()`,
`renderAjax()` or `renderFile()`), and from that it knows:

- `$this`: the application's `view` component class from your config
  (`components.view.class`), else `yii\web\View`. Its members (protected ones too, since
  a view runs inside `View`) are offered after `$this->`, with hover and go to definition.
- `$this->context`: the controller or widget that renders the view. A view rendered from
  another view with `$this->render()` keeps the outer view's context, followed through
  nested views (with a depth limit and protection against views that render each other).
  When several callers render the view, members of all of them are offered and hover on
  `context` lists who renders it; go to definition opens the class. A layout nobody
  renders by name gets the application's controller class.
- Variables passed in `$params` (`['post' => $post]` or `compact('post')`): their types,
  unioned across callers. `$post->` offers the class members, hover shows the type and
  which calls pass it, and go to definition on `$post` lists those calls.
- Code actions: "Add @var tags for $this and the view's variables" (it also replaces
  `mixed` and the stock `View` class in existing tags) and "Add a typed $context variable"
  (`/** @var \app\controllers\SiteController $context */ $context = $this->context;`),
  so phpactor and Intelephense know these types too.

To avoid duplicates with phpactor or Intelephense, nothing is offered for `$this->` or
`$var->` members that an existing `@var` tag already gives them. Files that call
`render()` are re-read from disk when they are saved.

**View parameters.** In `render('view', ['...' => ...])` the keys complete with the
variables the view reads but never sets, and with those it documents in `@var` tags (from
every candidate view). When the call and the view are fully known, a parameter the view
needs but the call does not pass gives `view-missing-param`, and one the view never uses
gives `view-unused-param`; quick fixes add the missing key (with the caller's variable of
that name, or `null`) or remove the unused one. Views using `extract()`, `$$name`,
`include`, `get_defined_vars()` or `$_params_`, and calls passing a variable array, are not
checked. Reads guarded by `isset()`, `empty()` or `??` count as optional.

**Workspace symbols**: components, routes, tables, params, aliases and RBAC items.

**IDE helper stubs**: the server writes its generated files into the `.zed` folder of
the folder you opened in Zed, so that phpactor or Intelephense know the type of each
`Yii::$app->component` and of `Yii::$app->user->identity`:

```
.zed/.yii2-lsp/
├── .gitignore            # "*": nothing here is committed
├── _ide_helper.php       # the stub class Yii: $app is any of the applications below
├── .phpstorm.meta.php    # Yii::createObject() types
├── shop/                 # one folder per Yii 2 project, named after its path
│   └── _ide_helper.php   # namespace yii2lsp\Shop: one class per application
└── sites-admin/          # the project in sites/admin
    └── _ide_helper.php   # namespace yii2lsp\SitesAdmin
```

The project folder is the project's path inside the opened folder with `/` turned into
`-`; a project in the opened folder itself uses the folder's name. Each project's classes
live in their own namespace, so several Yii 2 projects in one folder don't clash. The files
are never loaded by your application, they are rewritten only when your config changes, and
`class Yii` is declared only for projects that don't have their own. Folders of projects that
are gone are removed, and so is the `.yii2-lsp/` folder older versions wrote into the
project itself (only the files the server wrote; anything else stays). Turn writing off with
`"stubs": {"write": false}`; then the code action on `Yii::$app` creates the files on demand.

With several Yii 2 projects in one opened folder there is one `class Yii` for all of them,
so phpactor or Intelephense see `Yii::$app` as any of the projects' applications and offer
components of the other projects too. Open each project as its own Zed folder if that
bothers you.

Intelephense (`intelephense.files.exclude`) and phpactor (`indexer.exclude_patterns`) don't
exclude `.zed` by default, so they index these files. If you changed those settings and the
types don't show up, add the folder back: in phpactor set
`"indexer.stub_paths": ["%project_root%/.zed/.yii2-lsp"]`; in Intelephense add the folder to
`intelephense.environment.includePaths`.

### Diagnostics

Each diagnostic has a code. Set its severity (`error`, `warning`, `info`, `hint`) or
`off` in `diagnostics`:

| Code | Default | When |
| --- | --- | --- |
| `view-not-found` | warning | a rendered view file does not exist (in any of the possible view folders) |
| `unknown-route` | warning | a route matches no controller action (only when all controllers could be read) |
| `unknown-attribute` | warning | an attribute or relation the model does not have (only when the model and its table are fully known) |
| `unknown-property` | warning | a config key the class can't set (only when the whole class hierarchy is known and has no custom `__set`) |
| `unknown-class` | warning | a class string that composer autoload covers but no file defines |
| `missing-config-file` | warning, hint for `*-local.php` | a config `require`s a file that does not exist |
| `asset-not-found` | warning | a css/js file of an asset bundle is missing |
| `missing-translation` | hint | a message has no translation in some language |
| `view-missing-param` | warning | a view reads a variable that a fully known `render()` call does not pass |
| `view-unused-param` | hint | a `render()` call passes a parameter that the view never uses |
| `unknown-param` | off | a params key that is not configured |
| `unknown-rbac-item` | off | an RBAC name that no migration or `items.php` creates |

```json
{ "diagnostics": { "unknown-route": "off", "missing-translation": "info" } }
```

### Commands

- `yii2.generateStubs`: write the IDE helper file now.
- `yii2.reloadProject`: read the project again.
- `yii2.showFileContext`: show the Yii version and applications of a file.

### Optional: let PHP read dynamic config (layer 2)

Some configs are built at run time (from JSON files, environment, databases). The static
reader skips those parts. If you allow it, the server can run your entry script with PHP
to read the final config:

```json
{
  "php": {
    "enabled": true,
    "command": ["php"],
    "timeoutMs": 10000,
    "pathMap": {}
  }
}
```

This **runs your project's bootstrap code** (entry script, config files and what they
include), so it is off by default. The server puts a helper before the entry script
(`-d auto_prepend_file=.zed/.yii2-lsp/<project>/capture.php`) that replaces `yii\base\Application`, so
the application only reports its config and exits: no request is handled and no console
command runs. For Docker, use for example
`"command": ["docker", "compose", "exec", "-T", "app", "php"]` and
`"pathMap": {"/home/me/project": "/app"}` (the container must see the opened folder,
since the helper lives in its `.zed` folder). Problems are reported in the server log; the
static result is kept.

### Playing nicely with other PHP servers

- In a project without Yii 2 the server announces **no features at all**.
- It never announces rename, document symbols/outline, document highlight or formatting
  (Zed sends those to the first PHP server only, and they belong to phpactor/Intelephense).
- It answers only at the Yii-specific places listed above.
- The only files it writes are in `.zed/.yii2-lsp/` (stubs, `.phpstorm.meta.php` and, with
  `php.enabled`, the capture helper); other files change only through code actions you
  pick and view renames you make. Intelephense may report the stub's `class Yii` as a duplicate of
  `vendor/yiisoft/yii2/Yii.php`; that warning is harmless. If it bothers you, exclude
  `**/vendor/yiisoft/yii2/Yii.php` in Intelephense or set `"stubs": {"write": false}`.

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
        "env": { "YII_ENV": "dev" },
        "diagnostics": { "unknown-route": "off" },
        "stubs": { "write": true }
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

- Code lens, find references, inlay hints, renaming routes, Zed
  tasks for `yii` console commands, Gii integration, reading the schema from a live
  database, and event name completion.
- Layer 2 (PHP) reads applications that have an entry script; template-only
  applications are read statically.
- The extension has been built for `wasm32-wasip2` and tested over LSP, but has not yet
  been tried inside a running Zed.

## Repository layout

- `crates/yii2-lsp`: the language server (Rust, LSP over stdio).
- `crates/yii2-lsp/tests/fixtures`: basic, advanced, custom, mixed Yii 1/2/3, vendored,
  dynamic and conditional view path projects used by the tests.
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
qo'shadi: `Yii::$app` komponentlari, view fayllari, route'lar, params, alias'lar, model
atributlari (migratsiyalardan), `Yii::t` tarjimalari, widget va komponent sozlamalari
kalitlari, RBAC nomlari, asset fayllari.

- Yii 1, Yii 2 va Yii 3 bitta repoda bo'lsa ham bir-biriga aralashmaydi: Yii 1 va Yii 3
  fayllarida server hech narsa qilmaydi. Ishonchi komil bo'lmasa, jim turadi.
- Odatda loyihadagi PHP kodini ishga tushirmaydi, konfiguratsiyani statik o'qiydi.
  `"php": {"enabled": true}` yoqilsa, dinamik konfiguratsiyani o'qish uchun entry
  skriptni ishga tushiradi (ilova so'rovni bajarmaydi).
- Yii 2 bo'lmagan loyihada hech qanday imkoniyat e'lon qilmaydi.
- `getViewPath()` yoki `render()` dagi view nomi shartga bog'liq bo'lsa, `if`/`else`
  hisoblanmaydi: hamma mumkin bo'lgan variantlar yig'iladi va "ta'rifga o'tish" mavjud
  bo'lgan barcha view fayllarini qaytaradi, Zed esa ro'yxatdan tanlatadi. Faqat runtime'da
  ma'lum bo'ladigan qism o'z variantini tashlab yuboradi, qolganlari ko'rsatiladi.
- View fayllarida `$this` konfiguratsiyadagi `view` komponenti klassi (bo'lmasa
  `yii\web\View`), `$this->context` esa view'ni chaqirgan controller yoki widget
  (ichma-ich view'lar orqali ham) deb aniqlanadi; `render()` orqali uzatilgan
  o'zgaruvchilarning turlari ham chaqiruvchilardan olinadi. `render()` parametrlari
  kalitlari view ishlatadigan o'zgaruvchilar bilan to'ldiriladi, yetishmagan
  (`view-missing-param`) va ishlatilmagan (`view-unused-param`) parametrlar haqida
  ogohlantiriladi.
- `Post::find()->...->one()` (`Post|null`), `->all()` (`Post[]`), relation'lar, custom
  query klasslar va `Yii::createObject()` turlari hover'da ko'rinadi. phpactor/Intelephense
  ham bilishi uchun: Yii 2.0.53+ buni o'zi yozadi; eskiroq versiyalar uchun stub va
  `.phpstorm.meta.php` bor, `@var` va `@method` qo'shadigan code action'lar esa har qanday
  versiyada ishlaydi.
- View fayli yoki papkasini Zed'ning project panel'ida ko'chirsangiz yoki nomini
  o'zgartirsangiz, unga ishora qiluvchi `render()`, layout va `compose()` nomlari
  yangilanadi (faqat aniq bitta faylga ishora qiluvchi oddiy nomlar). Zed'dan tashqarida
  ko'chirilgan fayllar uchun `view-not-found` quick fix bor.
- Faqat ochilgan papkaning `.zed/.yii2-lsp/` papkasiga yozadi (`Yii::$app` turlari uchun
  stub fayllar). Bitta papkada bir nechta Yii 2 loyiha bo'lsa, har biriga alohida ichki
  papka ochiladi va ularning klasslari aralashmaydi.
- Har bir diagnostikani `diagnostics` sozlamasida o'chirish yoki darajasini o'zgartirish
  mumkin.

O'rnatish (dev extension):

1. `cargo install --git https://github.com/murodov20/zed-yii2-lsp yii2-lsp`
2. `rustup target add wasm32-wasip2`
3. Reponi klon qiling, Zed'da **zed: install dev extension** buyrug'ini ishga tushirib,
   `zed-extension` papkasini tanlang.
4. Agar PHP uchun `language_servers` ro'yxatini o'zingiz yozgan bo'lsangiz, unga `"yii2"`
   qo'shing.

Loyihaga moslash uchun `.yii2-lsp.json` faylidan foydalaning (yuqoridagi namuna).
Server nimani ko'rayotganini bilish uchun: `yii2-lsp inspect <papka>`.
