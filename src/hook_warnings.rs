//! Merge-hook warnings that an update did not show.
//!
//! A merge hook that warns and succeeds leaves no other trace: the run is
//! `ok`, and `--quiet` and `--cron` drop its warnings. A host updated only by
//! cron could then warn about a failed config merge twice an hour for weeks
//! without anyone seeing it. Such a run therefore keeps its warnings in
//! `$XDG_STATE_HOME/dot/update.hook-warnings`, and `dot doctor` shows them.
//!
//! The file holds the epoch of the run on its first line, then one line per
//! warning, `item<TAB><since><TAB><hook><TAB><text>`, where `since` is the
//! epoch of the first recorded run that gave this warning, and
//! `more<TAB><count>` when some did not fit. Every run that finished its hooks
//! replaces it, and no file means no warnings, so a repaired problem and
//! one-time advice are gone after the next run. A run that showed its warnings
//! adds none: its reader has seen them, and on a host without cron nothing
//! would take advice that was followed long ago out of the file again.
//!
//! Like the rest of this state the file is owner-only, holds no URL
//! credentials, and is written best-effort under the update lock.

use std::path::{Path, PathBuf};

use crate::update_status::{dot_dir, read_private, record_field, remove_file, write_stamp};

/// Warnings kept from one run. A working client has none or a few; the rest
/// are counted.
const MAX_ITEMS: usize = 20;

/// Largest file written or read. All kept warnings fit at their longest.
const MAX_BYTES: usize = 16 * 1024;

/// Longest hook name kept (bytes, cut on a character boundary).
const HOOK_MAX_BYTES: usize = 120;

/// Longest warning kept: what a merge hook's warning is cut to anyway.
pub(crate) const TEXT_MAX_BYTES: usize = 400;

/// One kept warning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// Epoch seconds of the first recorded run in a row that gave it.
    pub since: i64,
    /// The merge-hook key.
    pub hook: String,
    /// The warning on one line.
    pub text: String,
}

/// The warnings of the last run that finished its hooks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookWarnings {
    /// Epoch seconds of that run.
    pub at: i64,
    /// The kept warnings in the order the run met them.
    pub items: Vec<Item>,
    /// Warnings counted but not kept.
    pub omitted: usize,
}

/// The file (`dot/update.hook-warnings`).
pub fn path(state_home: &Path) -> PathBuf {
    dot_dir(state_home).join("update.hook-warnings")
}

/// Keep `warnings`, pairs of hook key and text, of a run that finished its
/// hooks at `now`. `shown` says that the run printed them: then only those stay
/// that an earlier run had already recorded.
pub fn record(state_home: &Path, now: i64, warnings: &[(String, String)], shown: bool) {
    let before = read(state_home);
    let before = before.as_ref().map_or(&[][..], |before| &before.items);
    let mut items: Vec<Item> = Vec::new();
    let mut omitted = 0usize;
    for (hook, text) in warnings {
        let hook = record_field(hook, HOOK_MAX_BYTES);
        let text = record_field(text, TEXT_MAX_BYTES);
        let same = |item: &&Item| item.hook == hook && item.text == text;
        if text.is_empty() || items.iter().any(|item| same(&item)) {
            continue;
        }
        let since = match before.iter().find(same) {
            Some(item) => item.since,
            None if shown => continue,
            None => now,
        };
        if items.len() == MAX_ITEMS {
            omitted += 1;
        } else {
            items.push(Item { since, hook, text });
        }
    }
    let path = path(state_home);
    if items.is_empty() {
        remove_file(&path);
        return;
    }
    let mut body = format!("{now}\n");
    for Item { since, hook, text } in &items {
        body.push_str(&format!("item\t{since}\t{hook}\t{text}\n"));
    }
    if omitted > 0 {
        body.push_str(&format!("more\t{omitted}\n"));
    }
    write_stamp(&path, &body);
}

/// Read the file, or `None` when it is missing, unreadable, or holds no
/// warning. Unknown lines are skipped, and every field is cleaned again, so
/// hostile text never reaches doctor's output whoever wrote the file.
pub fn read(state_home: &Path) -> Option<HookWarnings> {
    let content = read_private(&path(state_home), MAX_BYTES)?;
    let mut lines = content.lines();
    let at = lines.next()?.parse::<i64>().ok()?;
    let mut items = Vec::new();
    let mut omitted = 0usize;
    for line in lines {
        let fields: Vec<&str> = line.split('\t').collect();
        match fields[..] {
            ["item", since, hook, text] if items.len() < MAX_ITEMS => {
                let Ok(since) = since.parse::<i64>() else {
                    continue;
                };
                items.push(Item {
                    since,
                    hook: record_field(hook, HOOK_MAX_BYTES),
                    text: record_field(text, TEXT_MAX_BYTES),
                });
            }
            ["more", count] => omitted = omitted.saturating_add(count.parse().unwrap_or(0)),
            _ => {}
        }
    }
    (!items.is_empty()).then_some(HookWarnings { at, items, omitted })
}

#[cfg(test)]
mod tests {
    use super::{HOOK_MAX_BYTES, Item, MAX_BYTES, MAX_ITEMS, TEXT_MAX_BYTES, path, read, record};
    use dot_test_support::TempDir;
    use std::os::unix::fs::PermissionsExt as _;

    fn pairs(warnings: &[(&str, &str)]) -> Vec<(String, String)> {
        warnings
            .iter()
            .map(|(hook, text)| (hook.to_string(), text.to_string()))
            .collect()
    }

    fn item(since: i64, hook: &str, text: &str) -> Item {
        Item {
            since,
            hook: hook.to_string(),
            text: text.to_string(),
        }
    }

    #[test]
    fn the_next_run_replaces_the_warnings_and_keeps_since_when_they_stand() {
        let scope = TempDir::new("hook-warnings").expect("fixture");
        let state = scope.path();
        assert_eq!(read(state), None, "no file");
        record(state, 100, &pairs(&[("a", "broken"), ("b", "once")]), false);
        assert_eq!(
            std::fs::read_to_string(path(state)).expect("file"),
            "100\nitem\t100\ta\tbroken\nitem\t100\tb\tonce\n"
        );
        record(state, 200, &pairs(&[("c", "new"), ("a", "broken")]), false);
        let kept = read(state).expect("warnings");
        assert_eq!(kept.at, 200);
        assert_eq!(
            kept.items,
            [item(200, "c", "new"), item(100, "a", "broken")]
        );
        // The same words from another hook are another problem.
        record(state, 300, &pairs(&[("b", "broken")]), false);
        assert_eq!(
            read(state).expect("warnings").items,
            [item(300, "b", "broken")]
        );
        record(state, 400, &[], false);
        assert!(!path(state).exists(), "no warnings leave no file");
    }

    #[test]
    fn a_run_that_showed_its_warnings_only_removes() {
        let scope = TempDir::new("hook-warnings-shown").expect("fixture");
        let state = scope.path();
        record(state, 100, &pairs(&[("a", "advice")]), true);
        assert!(!path(state).exists(), "a shown warning is not recorded");
        record(state, 200, &pairs(&[("a", "stays"), ("a", "goes")]), false);
        record(state, 300, &pairs(&[("a", "advice"), ("a", "stays")]), true);
        let kept = read(state).expect("warnings");
        assert_eq!((kept.at, kept.items), (300, vec![item(200, "a", "stays")]));
        record(state, 400, &pairs(&[("a", "advice")]), true);
        assert!(!path(state).exists());
    }

    #[test]
    fn many_and_long_warnings_stay_within_the_file() {
        let scope = TempDir::new("hook-warnings-many").expect("fixture");
        let state = scope.path();
        let long = "x".repeat(2 * TEXT_MAX_BYTES);
        let warnings: Vec<(String, String)> = (0..MAX_ITEMS + 7)
            .map(|n| {
                (
                    format!("{n}{}", "h".repeat(2 * HOOK_MAX_BYTES)),
                    long.clone(),
                )
            })
            .collect();
        record(state, i64::MAX, &warnings, false);
        let size = std::fs::metadata(path(state)).expect("file").len();
        assert!(size <= MAX_BYTES as u64, "{size}");
        let kept = read(state).expect("warnings");
        assert_eq!((kept.items.len(), kept.omitted), (MAX_ITEMS, 7));
        // The same text, cut the same way, is still the same warning.
        record(state, 5, &warnings, false);
        assert_eq!(read(state).expect("warnings").items[0].since, i64::MAX);
        // Repeats within one run are one warning.
        record(state, 6, &pairs(&[("a", "twice"), ("a", "twice")]), false);
        assert_eq!(read(state).expect("warnings").items.len(), 1);
    }

    #[test]
    fn the_file_is_private_and_holds_no_credentials_or_controls() {
        let scope = TempDir::new("hook-warnings-private").expect("fixture");
        let state = scope.path();
        let text = "https://me:hunter2@example.com/x\tfailed\n\u{1b}[31mitem";
        record(state, 100, &pairs(&[("a\tb", text)]), false);
        let mode = std::fs::metadata(path(state)).expect("file").permissions();
        assert_eq!(mode.mode() & 0o777, 0o600);
        assert_eq!(
            read(state).expect("warnings").items,
            [item(100, "a b", "https://***@example.com/x failed item")]
        );
        let raw = std::fs::read_to_string(path(state)).expect("file");
        assert!(!raw.contains("hunter2"), "{raw}");
    }

    #[test]
    fn a_damaged_file_reads_as_far_as_it_is_whole() {
        let scope = TempDir::new("hook-warnings-damaged").expect("fixture");
        let state = scope.path();
        std::fs::create_dir(state.join("dot")).expect("state dir");
        for (body, expected) in [
            ("", None),
            ("soon\nitem\t1\ta\tb\n", None),
            ("100\n", None),
            ("100\nmore\t3\n", None),
            ("100\nitem\tx\ta\tb\nitem\t1\ta\n", None),
            (
                "100\nnew\tthing\nitem\t1\ta\tb\nitem\t2\tc\tcut of",
                Some("b"),
            ),
            ("100\nitem\t1\ta\t\u{1b}[2Jb\u{7}\n", Some("b")),
        ] {
            std::fs::write(path(state), body).expect("file");
            let texts = read(state).map(|kept| {
                let texts: Vec<String> = kept.items.into_iter().map(|item| item.text).collect();
                texts.join(",")
            });
            assert_eq!(texts.as_deref(), expected, "{body:?}");
        }
        // A folder in its place is left alone, and nothing fails.
        std::fs::remove_file(path(state)).expect("remove");
        std::fs::create_dir(path(state)).expect("folder");
        record(state, 100, &pairs(&[("a", "b")]), false);
        record(state, 200, &[], false);
        assert_eq!(read(state), None);
        assert!(path(state).is_dir());
    }
}
