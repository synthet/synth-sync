//! Filesystem watcher: change notifications are hints that trigger a scan soon ([S-SM-2]).
//! Correctness never depends on them; the periodic full scan stays the safety net.
use crate::Inner;
use notify::{RecursiveMode, Watcher};
use std::path::Path;
use std::sync::{Arc, Weak};
use synth_core::RelPath;
use synth_core::path::RESERVED_DIR;

/// Start one recursive watcher per attached share. The callbacks hold only a weak reference,
/// so a stopped node is not kept alive by its watchers.
pub(crate) fn start(inner: &Arc<Inner>) -> Vec<notify::RecommendedWatcher> {
    let mut out = Vec::new();
    for rt in inner.shares.values() {
        let root = rt.cfg.root.clone();
        if synth_fs::check_share_root(&root).is_err() {
            continue; // detached ([S-SM-4]); the periodic scan reports it
        }
        let weak: Weak<Inner> = Arc::downgrade(inner);
        let share = rt.cfg.id;
        let root2 = root.clone();
        let handler = move |res: notify::Result<notify::Event>| {
            let Ok(ev) = res else { return };
            let Some(inner) = weak.upgrade() else { return };
            let ignore = &inner.shares[&share].ignore;
            if ev.paths.iter().any(|p| relevant(&root2, p, ignore)) {
                inner.scan_notify.notify_one();
            }
        };
        match notify::recommended_watcher(handler) {
            Ok(mut w) => match w.watch(&root, RecursiveMode::Recursive) {
                Ok(()) => out.push(w),
                Err(e) => tracing::warn!(root = %root.display(), "cannot watch: {e}"),
            },
            Err(e) => tracing::warn!("cannot create watcher: {e}"),
        }
    }
    out
}

/// Is a change at `p` worth a scan? Not for `.synth` (our own staging and versions) or for
/// ignored paths ([S-IG-3]).
fn relevant(root: &Path, p: &Path, ignore: &synth_core::IgnoreSet) -> bool {
    let Ok(rel) = p.strip_prefix(root) else {
        return false;
    };
    if rel
        .components()
        .next()
        .is_some_and(|c| c.as_os_str() == RESERVED_DIR)
    {
        return false;
    }
    match RelPath::from_fs_relative(rel) {
        Ok(r) => !ignore.is_ignored(&r),
        Err(_) => rel.as_os_str().is_empty(), // the root itself changed
    }
}
