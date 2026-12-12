//! Moving or renaming view files: the view names in `render()`,
//! `renderPartial()`, `renderAjax()`, `mailer->compose()` and layouts that
//! point to a moved file are rewritten to its new place.
//!
//! Only plain string names that resolve to exactly one file are changed.
//! Names built from variables, conditional view paths and themed views are
//! left as they are (and reported by the `view-not-found` diagnostic).

use crate::engine::Ctx;
use crate::feat::views::{self, ViewBase};
use crate::syntax::{self, StringLit};
use crate::text::{span_at, Span};
use std::path::{Path, PathBuf};

/// One file or directory move.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Move {
    pub from: PathBuf,
    pub to: PathBuf,
}

impl Move {
    pub fn new(from: &Path, to: &Path) -> Move {
        Move { from: crate::eval::normalize(from), to: crate::eval::normalize(to) }
    }
}

/// Where `p` ends up after the moves (a file move, or a move of a directory
/// that contains it).
pub fn moved(p: &Path, moves: &[Move]) -> Option<PathBuf> {
    for m in moves {
        if p == m.from {
            return Some(m.to.clone());
        }
        if let Ok(rest) = p.strip_prefix(&m.from) {
            return Some(m.to.join(rest));
        }
    }
    None
}

/// True when a file could mention view names (a cheap text check).
pub fn may_reference_views(src: &str) -> bool {
    src.contains("render") || src.contains("layout") || src.contains("compose")
}

/// The path below `dir` with `/` separators, without `..`.
fn rel_below(dir: &Path, p: &Path) -> Option<String> {
    let rest = p.strip_prefix(dir).ok()?;
    let parts: Vec<String> = rest
        .components()
        .map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Option<_>>()?;
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Writes `target` as a view name in the style of `old` (relative, `/`,
/// `//` or `@alias/`), falling back to `//` when the old style can't reach
/// the new place.
fn express(ctx: &Ctx, base: &ViewBase, target: &Path, old: &str) -> Option<String> {
    let old_has_ext = Path::new(old.rsplit('/').next().unwrap_or(old)).extension().is_some();
    let target_is_php = target.extension().is_some_and(|e| e == "php");
    let strip = |s: String| -> String {
        if !old_has_ext && target_is_php {
            s.strip_suffix(".php").map(str::to_string).unwrap_or(s)
        } else {
            s
        }
    };
    let same_style = if old.starts_with('@') {
        let alias = old.split('/').next().unwrap_or(old);
        let root = ctx.resolve_alias(alias)?;
        rel_below(&crate::eval::normalize(&root), target).map(|r| format!("{alias}/{r}"))
    } else if old.starts_with("//") {
        base.app_dir.as_ref().and_then(|d| rel_below(d, target)).map(|r| format!("//{r}"))
    } else if old.starts_with('/') {
        base.module_dir.as_ref().or(base.app_dir.as_ref()).and_then(|d| rel_below(d, target)).map(|r| format!("/{r}"))
    } else {
        match base.dirs.as_slice() {
            [d] => rel_below(d, target),
            _ => None,
        }
    };
    let name =
        same_style.or_else(|| base.app_dir.as_ref().and_then(|d| rel_below(d, target)).map(|r| format!("//{r}")))?;
    let name = strip(name);
    if name.contains(['\'', '"', '\\', '$', '{']) {
        return None;
    }
    // The new name must mean exactly the new file.
    (views::resolve_all(ctx, base, &name) == [target.to_path_buf()]).then_some(name)
}

/// The view name strings of the file, with how each one resolves. Only
/// direct arguments and layout assignments (no variables or branches).
fn view_refs<'t>(ctx: &Ctx<'t>) -> Vec<(StringLit<'t>, ViewBase)> {
    let mut out: Vec<(StringLit<'t>, ViewBase)> = views::view_strings(ctx)
        .into_iter()
        .filter(|(_, base, _, direct)| *direct && base.confident)
        .map(|(lit, base, _, _)| (lit, base))
        .collect();
    for node in syntax::strings_in(ctx.tree.root_node()) {
        let Some(lit) = syntax::lit_of(node, ctx.src) else { continue };
        let sc = syntax::context_of(lit, ctx.src, &ctx.scope);
        if !matches!(sc.place, syntax::Place::Assign { .. } | syntax::Place::PropertyDefault { .. }) {
            continue;
        }
        if let Some(base) = views::detect_layout(ctx, &sc) {
            out.push((sc.lit, base));
        }
    }
    out
}

/// Edits for the file in `ctx` (read at its place before the moves) after
/// `moves`: each changed view name with its new text.
pub fn edits(ctx: &Ctx, moves: &[Move]) -> Vec<(Span, String)> {
    let file_moved = moved(&ctx.path, moves);
    let old_dir = ctx.path.parent().map(Path::to_path_buf);
    let mut out = vec![];
    for (lit, base) in view_refs(ctx) {
        let Some(name) = lit.value.as_deref() else { continue };
        if name.is_empty() || name.contains('$') {
            continue;
        }
        let found = views::resolve_all(ctx, &base, name);
        let [target] = found.as_slice() else { continue };
        if !target.is_file() {
            continue;
        }
        let new_target = moved(target, moves);
        // A view that renders a sibling by a relative name: its own folder
        // is the base, and it moves with the file.
        let mut new_base = base.clone();
        if let (Some(f), Some(od)) = (&file_moved, &old_dir) {
            if views::is_view_file(ctx) && base.dirs == [od.clone()] {
                new_base.dirs = f.parent().map(Path::to_path_buf).into_iter().collect();
                if let Some(nd) = new_base.dirs.first() {
                    new_base.module_dir = views::view_root_of(nd).or(new_base.module_dir);
                }
            }
        }
        if new_target.is_none() && new_base == base {
            continue;
        }
        let dest = new_target.unwrap_or_else(|| target.clone());
        let Some(new_name) = express(ctx, &new_base, &dest, name) else { continue };
        if new_name != name {
            out.push((span_at(ctx.src, lit.content_start, lit.content_end), new_name));
        }
    }
    out.sort_by_key(|(s, _)| (s.start.line, s.start.col8));
    out.dedup();
    out
}

/// Edits in every Yii 2 file of the workspace for `moves`. `read` gives a
/// file's current text (the editor's buffer when it is open).
pub fn workspace_edits(
    ws: &crate::project::Workspace,
    moves: &[Move],
    read: &dyn Fn(&Path) -> Option<String>,
) -> Vec<(PathBuf, Vec<(Span, String)>)> {
    // Only view files and folders can be view targets.
    let moves: Vec<Move> =
        moves.iter().filter(|m| m.from.is_dir() || m.from.extension().is_some_and(|e| e == "php")).cloned().collect();
    if moves.is_empty() {
        return vec![];
    }
    let mut files = vec![];
    for root in &ws.roots {
        if root.enabled && root.versions.yii2 {
            crate::index::collect_php_files(&root.path, &mut files, 0);
        }
    }
    files.sort();
    files.dedup();
    let mut out = vec![];
    for path in files {
        let path = crate::eval::normalize(&path);
        let Some(src) = read(&path) else { continue };
        if !may_reference_views(&src) {
            continue;
        }
        let Some(tree) = crate::php::parse(&src) else { continue };
        let fc = ws.context_for(&path, &src);
        let Some(ctx) = Ctx::new(ws, &fc, &path, &src, &tree) else { continue };
        let e = edits(&ctx, &moves);
        if !e.is_empty() {
            out.push((path.clone(), e));
        }
    }
    out
}

/// Quick fix for a view name whose file is missing because it was moved
/// outside the editor: when exactly one view file in the project has the
/// same file name, point the name to it.
pub fn actions(ctx: &Ctx, start: usize, _end: usize) -> Vec<crate::engine::Action> {
    use crate::engine::{Action, ActionKind, Change};
    let Some((lit, base)) =
        view_refs(ctx).into_iter().find(|(l, _)| l.content_start <= start && start <= l.content_end)
    else {
        return vec![];
    };
    let Some(name) = lit.value.as_deref().filter(|n| !n.contains('$')) else { return vec![] };
    let found = views::resolve_all(ctx, &base, name);
    let [missing] = found.as_slice() else { return vec![] };
    if missing.exists() {
        return vec![];
    }
    let Some(file_name) = missing.file_name() else { return vec![] };
    let mut files = vec![];
    crate::index::collect_php_files(&ctx.root.path, &mut files, 0);
    let same: Vec<PathBuf> = files
        .into_iter()
        .map(|p| crate::eval::normalize(&p))
        .filter(|p| p.file_name() == Some(file_name) && views::view_root_of(p).is_some())
        .collect();
    let [only] = same.as_slice() else { return vec![] };
    let Some(new_name) = express(ctx, &base, only, name) else { return vec![] };
    vec![Action {
        title: format!("Yii2: use moved view '{new_name}'"),
        kind: ActionKind::QuickFix,
        changes: vec![Change::Insert {
            path: ctx.path.clone(),
            at: span_at(ctx.src, lit.content_start, lit.content_end),
            text: new_name,
        }],
        command: None,
        fixes: Some(views::DIAG_VIEW_NOT_FOUND),
    }]
}
