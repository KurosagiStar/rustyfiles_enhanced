//! Tags as a GPUI global, persisted to %APPDATA%\rustyfiles\tags.json.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;

use gpui_kit::*;
use rf_core::tags::TagStore;

pub struct Tags(pub TagStore);
impl Global for Tags {}

/// Generation counter + single background writer so rapid edits never write an older snapshot
/// over a newer one (issue #1633).
static SAVE_GEN: AtomicU64 = AtomicU64::new(0);
static LOAD_FAILED: AtomicBool = AtomicBool::new(false);

fn save_tx() -> &'static mpsc::Sender<(u64, TagStore)> {
    static TX: OnceLock<mpsc::Sender<(u64, TagStore)>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<(u64, TagStore)>();
        let _ = std::thread::Builder::new().name("rf-tags-save".into()).spawn(move || {
            while let Ok((mut seq, mut snapshot)) = rx.recv() {
                // Coalesce any queued newer snapshots so we only persist the latest state.
                while let Ok((next_seq, next_snap)) = rx.try_recv() {
                    if next_seq >= seq {
                        seq = next_seq;
                        snapshot = next_snap;
                    }
                }
                if seq < SAVE_GEN.load(Ordering::Acquire) {
                    continue;
                }
                if let Some(p) = path()
                    && let Err(e) = snapshot.save(&p)
                {
                    log::warn!("tags save: {e}");
                }
            }
        });
        tx
    })
}

fn path() -> Option<PathBuf> {
    crate::settings::app_dir().map(|d| d.join("tags.json"))
}

pub fn load() -> Tags {
    let Some(p) = path() else {
        return Tags(TagStore::default());
    };
    match TagStore::try_load(&p) {
        Ok(store) => {
            LOAD_FAILED.store(false, Ordering::Release);
            Tags(store)
        }
        Err(e) => {
            // Issue #1633: a transient read lock (e.g. antivirus or cloud sync) must not wipe
            // `tags.json` on the next edit.
            LOAD_FAILED.store(true, Ordering::Release);
            log::warn!("tags load failed transiently ({e}); deferring saves until readable");
            Tags(TagStore::default())
        }
    }
}

pub fn update(cx: &mut App, f: impl FnOnce(&mut TagStore)) {
    // If startup hit a transient read lock, retry loading before applying the edit so we don't
    // overwrite the user's existing tags with an empty store.
    if LOAD_FAILED.load(Ordering::Acquire)
        && let Some(p) = path()
    {
        match TagStore::try_load(&p) {
            Ok(store) => {
                LOAD_FAILED.store(false, Ordering::Release);
                cx.update_global::<Tags, _>(|t, _| t.0 = store);
            }
            Err(e) => {
                log::warn!("tags reload still blocked ({e}); skipping disk write to preserve existing file");
                cx.update_global::<Tags, _>(|t, _| f(&mut t.0));
                cx.refresh_windows();
                return;
            }
        }
    }
    cx.update_global::<Tags, _>(|t, _| f(&mut t.0));
    let snapshot = cx.global::<Tags>().0.clone();
    let seq = SAVE_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    let _ = save_tx().send((seq, snapshot));
    cx.refresh_windows();
}

/// After a deletion of ours: the deleted items that carried a tag (or held tagged items) are looked at on the disk, off this thread,
/// and the ones that are really gone leave the tags. Home counted them still, and the tag's list showed them (issue 1722).
pub fn forget_deleted(cx: &mut App, paths: Vec<PathBuf>) {
    let store = &cx.global::<Tags>().0;
    let tagged: Vec<PathBuf> = paths.into_iter().filter(|p| store.holds(p)).collect();
    if tagged.is_empty() {
        return;
    }
    cx.spawn(async move |cx| {
        let gone: Vec<PathBuf> =
            cx.background_spawn(async move { tagged.into_iter().filter(|p| std::fs::symlink_metadata(p).is_err()).collect() }).await;
        if !gone.is_empty() {
            let _ = cx.update(|cx| update(cx, |t| t.forget(&gone)));
        }
    })
    .detach();
}

pub fn color(c: u32) -> Hsla {
    rgb(c).into()
}

/// Color of the first defined tag assigned to `path`, if any.
pub fn first_color(path: &std::path::Path, cx: &App) -> Option<Hsla> {
    cx.global::<Tags>().0.first_color(path).map(color)
}

/// Colored badge dot placed at the top-right corner of a `relative()` folder icon container.
pub fn corner_dot(tag_color: Hsla, ring: Hsla) -> Div {
    div()
        .absolute()
        .top(px(-2.))
        .right(px(-2.))
        .size(px(7.))
        .rounded_full()
        .bg(tag_color)
        .border_1()
        .border_color(ring)
}

/// Submenu items listing all defined tags with their colors to attribute/toggle on `paths`.
pub fn menu_items(paths: &[PathBuf], cx: &App) -> Vec<crate::fluent_menu::Item> {
    use crate::fluent_menu::{Item, MenuIcon};
    let store = &cx.global::<Tags>().0;
    store
        .defs
        .iter()
        .map(|d| {
            let all = !paths.is_empty() && paths.iter().all(|p| store.has(p, d.id));
            let (paths, id) = (paths.to_vec(), d.id);
            Item::action(crate::i18n::td(&d.name), MenuIcon::Dot(color(d.color)), move |_, cx| {
                update(cx, |t| t.toggle(&paths, id));
            })
            .checked(all)
        })
        .collect()
}

/// How a tag joins the result of a tag query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Join {
    /// Items that have this tag too.
    And,
    /// Also the items that have this tag.
    Or,
    /// Without the items that have this tag.
    Not,
}

/// The tags of a query like `kırmızı AND iş`, `kırmızı OR mavi NOT bitti` (after `tag:`), in
/// order. Operators are AND / OR / NOT, VE / VEYA / DEĞİL (any case) or `&`, `|`, `!`; a tag
/// name may have spaces. The first tag joins with OR unless the query starts with NOT.
/// `text` is case-folded already.
pub fn parse_query(text: &str) -> Vec<(Join, String)> {
    let mut out: Vec<(Join, String)> = Vec::new();
    let mut join = Join::Or;
    let mut name = String::new();
    let flush = |join: Join, name: &mut String, out: &mut Vec<(Join, String)>| {
        if !name.is_empty() {
            out.push((join, std::mem::take(name)));
        }
    };
    for word in text.split_whitespace() {
        let op = match word {
            "and" | "ve" | "&" | "&&" => Some(Join::And),
            "or" | "veya" | "|" | "||" => Some(Join::Or),
            "not" | "değil" | "degil" | "!" => Some(Join::Not),
            _ => None,
        };
        match op {
            Some(op) => {
                flush(join, &mut name, &mut out);
                join = op;
            }
            None => {
                if !name.is_empty() {
                    name.push(' ');
                }
                name.push_str(word);
            }
        }
    }
    flush(join, &mut name, &mut out);
    out
}

/// The paths a tag query gives: the terms are applied left to right (no brackets). `with`
/// gives the paths of a tag by its (case-folded) name, empty for a name no tag has; `all` is
/// every tagged path (what a query starting with NOT takes from).
pub fn eval_query(terms: &[(Join, String)], with: &dyn Fn(&str) -> Vec<PathBuf>, all: &dyn Fn() -> Vec<PathBuf>) -> Vec<PathBuf> {
    use std::collections::BTreeSet;
    let mut set: BTreeSet<PathBuf> = BTreeSet::new();
    for (i, (join, name)) in terms.iter().enumerate() {
        let tagged: BTreeSet<PathBuf> = with(name).into_iter().collect();
        match join {
            Join::Or => set.extend(tagged),
            Join::And => set.retain(|p| tagged.contains(p)),
            Join::Not => {
                if i == 0 {
                    set = all().into_iter().collect();
                }
                set.retain(|p| !tagged.contains(p));
            }
        }
    }
    set.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::{Join, eval_query, parse_query};
    use std::path::PathBuf;

    #[test]
    fn tag_queries_with_and_or_not() {
        assert_eq!(parse_query("kırmızı"), vec![(Join::Or, "kırmızı".into())]);
        assert_eq!(parse_query("kırmızı and iş dosyası"), vec![(Join::Or, "kırmızı".into()), (Join::And, "iş dosyası".into())]);
        assert_eq!(parse_query("kırmızı veya mavi değil bitti"), vec![(Join::Or, "kırmızı".into()), (Join::Or, "mavi".into()), (Join::Not, "bitti".into())]);
        assert_eq!(parse_query("not bitti"), vec![(Join::Not, "bitti".into())]);
        assert_eq!(parse_query("  "), vec![]);

        let p = |s: &str| PathBuf::from(s);
        let with = |name: &str| -> Vec<PathBuf> {
            match name {
                "kırmızı" => vec![p("a"), p("b")],
                "mavi" => vec![p("b"), p("c")],
                "bitti" => vec![p("c")],
                _ => Vec::new(),
            }
        };
        let all = || vec![p("a"), p("b"), p("c")];
        let run = |q: &str| eval_query(&parse_query(q), &with, &all);
        assert_eq!(run("kırmızı"), vec![p("a"), p("b")]);
        assert_eq!(run("kırmızı and mavi"), vec![p("b")]);
        assert_eq!(run("kırmızı or mavi"), vec![p("a"), p("b"), p("c")]);
        assert_eq!(run("kırmızı or mavi not bitti"), vec![p("a"), p("b")]);
        assert_eq!(run("not kırmızı"), vec![p("c")]);
        // a name no tag has: nothing with AND, no change with OR / NOT
        assert!(run("kırmızı and yok").is_empty());
        assert_eq!(run("kırmızı or yok"), vec![p("a"), p("b")]);
    }
}
