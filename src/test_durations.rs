//! Remembered suite durations and the launch order they give `dot test`.
//!
//! A parallel run ends when its last suite does, so a long suite that starts
//! late leaves the other workers idle at the end. Starting the longest suites
//! first avoids that, but the runner can only know which ones are long from
//! earlier runs. This module owns that memory and the ordering rule.
//!
//! The file is a hint, never an input to a result: a missing, damaged, stale
//! or unwritable one changes only when suites start. No failure here is
//! reported, and suite output is replayed in the same order whatever the file
//! says.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// First line of the file. A reader that does not find it exactly ignores the
/// file, so a later format can change the rows by changing this line.
const HEADER: &str = "dot-test-durations-v1";

/// Longest file worth reading. [`MAX_SUITES`] rows fit even with names at the
/// usual 255-byte file name limit.
const MAX_BYTES: u64 = 1024 * 1024;

/// Most suites remembered. Renamed and deleted suites leave rows behind, so
/// without a bound the file would only ever grow.
const MAX_SUITES: usize = 2000;

/// Suite name to its duration in milliseconds, from its latest passing run.
///
/// Names, not paths, are the key: the same suite in another checkout takes
/// about as long, and a new worktree would otherwise start with no history.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Durations(BTreeMap<String, u64>);

/// `$XDG_STATE_HOME/dot/test-durations`.
fn path(state_home: &Path) -> PathBuf {
    crate::update_status::dot_dir(state_home).join("test-durations")
}

impl Durations {
    /// Read the remembered durations, or none if the file cannot be used.
    pub(crate) fn load(state_home: &Path) -> Self {
        Self::read(&path(state_home)).unwrap_or_default()
    }

    fn read(path: &Path) -> Option<Self> {
        let mut options = std::fs::OpenOptions::new();
        // A FIFO planted at this path must not block the run.
        options.read(true).custom_flags(libc::O_NONBLOCK);
        let file = crate::update_status::open_state_file(&options, path)?;
        let mut text = String::new();
        file.take(MAX_BYTES + 1).read_to_string(&mut text).ok()?;
        if text.len() as u64 > MAX_BYTES {
            return None;
        }
        Self::parse(&text)
    }

    /// Parse the whole file or nothing. Half of a damaged file would give a
    /// confident but wrong order, while no history gives the default one.
    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.strip_suffix('\n')?.split('\n');
        if lines.next() != Some(HEADER) {
            return None;
        }
        lines
            .map(|line| {
                let (name, millis) = line.split_once('\t')?;
                Some((name.to_string(), millis.parse().ok()?))
            })
            .collect::<Option<_>>()
            .map(Self)
    }

    /// Indexes of `suites` in the order to start them, given each suite's name
    /// and whether its header asks to start early.
    ///
    /// Suites with no history start first, because starting a short one early
    /// costs little while starting a long one last costs its whole length. The
    /// header orders only those: it is its author's guess that a suite is long,
    /// which a measured time replaces. Otherwise a repository with more marked
    /// suites than workers would hold back suites that take longer than any of
    /// them. The rest go longest first. The sort is stable, so with no history
    /// at all this is discovery order after the marked suites.
    pub(crate) fn launch_order(&self, suites: &[(&str, bool)]) -> Vec<usize> {
        let mut order: Vec<usize> = (0..suites.len()).collect();
        order.sort_by_key(|&index| {
            let (name, early) = suites[index];
            match self.0.get(name) {
                None => (false, !early, Reverse(0)),
                Some(&millis) => (true, false, Reverse(millis)),
            }
        });
        order
    }

    /// Merge one run's passing suites into the file.
    ///
    /// The file is read again here because another run may have finished since
    /// this one started. Two runs finishing together can still lose one's
    /// rows, which the next run puts back; the rename keeps the file whole.
    pub(crate) fn record(state_home: &Path, passed: &[(&str, Duration)]) {
        if passed.is_empty() {
            return;
        }
        let mut merged = Self::load(state_home);
        merged.merge(passed);
        let _ = merged.write(&path(state_home));
    }

    fn merge(&mut self, passed: &[(&str, Duration)]) {
        let millis = |elapsed: Duration| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        self.0.extend(
            passed
                .iter()
                .map(|(name, elapsed)| ((*name).to_string(), millis(*elapsed))),
        );
        if self.0.len() > MAX_SUITES {
            // Only this run's suites are known to still exist.
            self.0
                .retain(|name, _| passed.iter().any(|(kept, _)| kept == name));
        }
    }

    fn write(&self, path: &Path) -> crate::Result<()> {
        let io = |context| move |source| crate::Error::Io { context, source };
        if let Some(parent) = path.parent() {
            crate::update_status::ensure_private_dir(parent)
                .map_err(io("create test duration directory"))?;
        }
        let mut text = format!("{HEADER}\n");
        for (name, millis) in &self.0 {
            text.push_str(&format!("{name}\t{millis}\n"));
        }
        let temporary = crate::temp::sibling_tmp_for(path)?;
        let written = std::fs::OpenOptions::new()
            .write(true)
            .open(&temporary)
            .and_then(|mut file| file.write_all(text.as_bytes()))
            .and_then(|()| std::fs::rename(&temporary, path));
        if written.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        written.map_err(io("write test durations"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn durations(rows: &[(&str, u64)]) -> Durations {
        Durations(
            rows.iter()
                .map(|(name, millis)| ((*name).to_string(), *millis))
                .collect(),
        )
    }

    fn scratch() -> dot_test_support::TempDir {
        dot_test_support::TempDir::new("test-durations").unwrap()
    }

    fn names(directory: &Path) -> Vec<String> {
        std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    #[test]
    fn no_history_keeps_discovery_order() {
        let order = Durations::default().launch_order(&[("c", false), ("a", false), ("b", false)]);
        assert_eq!(order, [0, 1, 2]);
    }

    #[test]
    fn known_suites_start_longest_first() {
        let known = durations(&[("a", 10), ("b", 3000), ("c", 200)]);
        let order = known.launch_order(&[("a", false), ("b", false), ("c", false)]);
        assert_eq!(order, [1, 2, 0]);
    }

    #[test]
    fn equal_durations_keep_discovery_order() {
        let known = durations(&[("a", 10), ("b", 10), ("c", 10)]);
        let order = known.launch_order(&[("c", false), ("a", false), ("b", false)]);
        assert_eq!(order, [0, 1, 2]);
    }

    #[test]
    fn unknown_suites_start_before_known_ones() {
        let known = durations(&[("a", 9000)]);
        assert_eq!(known.launch_order(&[("a", false), ("new", false)]), [1, 0]);
    }

    #[test]
    fn early_header_orders_only_suites_without_history() {
        let known = durations(&[("long", 9000), ("known-early", 1)]);
        let suites = [
            ("known-early", true),
            ("long", false),
            ("new", false),
            ("new-early", true),
        ];
        assert_eq!(known.launch_order(&suites), [3, 2, 1, 0]);
    }

    #[test]
    fn records_merge_with_earlier_runs() {
        let scope = scratch();
        let state = scope.path();
        Durations::record(state, &[("a", Duration::from_millis(1500))]);
        Durations::record(
            state,
            &[
                ("a", Duration::from_millis(20)),
                ("b", Duration::from_secs(3)),
            ],
        );
        assert_eq!(Durations::load(state), durations(&[("a", 20), ("b", 3000)]));
        assert_eq!(names(&state.join("dot")), ["test-durations"]);
    }

    #[test]
    fn recording_nothing_writes_nothing() {
        let scope = scratch();
        Durations::record(scope.path(), &[]);
        assert!(names(scope.path()).is_empty());
    }

    #[test]
    fn damaged_files_count_as_no_history() {
        for text in [
            "",
            "a\t1\n",
            "dot-test-durations-v2\na\t1\n",
            "dot-test-durations-v1\na\t1",
            "dot-test-durations-v1\na\n",
            "dot-test-durations-v1\na\tsoon\n",
            "dot-test-durations-v1\na\t-1\n",
            "dot-test-durations-v1\na\t1\nb\t99999999999999999999999\n",
        ] {
            assert_eq!(Durations::parse(text), None, "{text:?}");
        }
        assert_eq!(
            Durations::parse("dot-test-durations-v1\n"),
            Some(Durations::default())
        );
    }

    #[test]
    fn a_damaged_file_is_replaced_by_the_next_run() {
        let scope = scratch();
        let file = path(scope.path());
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"\xff\xfe not text").unwrap();
        assert_eq!(Durations::load(scope.path()), Durations::default());
        Durations::record(scope.path(), &[("a", Duration::from_millis(7))]);
        assert_eq!(Durations::load(scope.path()), durations(&[("a", 7)]));
    }

    #[test]
    fn an_oversized_file_counts_as_no_history() {
        let scope = scratch();
        let file = path(scope.path());
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        // The last row ends exactly one byte past the limit, where the capped
        // read stops, so only the length check can reject this file.
        let rows = "a\t1\n".repeat(1000);
        let name = "b".repeat(MAX_BYTES as usize + 1 - HEADER.len() - 1 - rows.len() - 3);
        let text = format!("{HEADER}\n{rows}{name}\t1\n");
        assert_eq!(text.len() as u64, MAX_BYTES + 1);
        assert!(Durations::parse(&text).is_some());
        std::fs::write(&file, text).unwrap();
        assert_eq!(Durations::load(scope.path()), Durations::default());
    }

    #[test]
    fn a_fifo_does_not_block_loading() {
        let scope = scratch();
        let file = path(scope.path());
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let name = std::ffi::CString::new(file.to_str().unwrap()).unwrap();
        // SAFETY: `name` is a valid NUL-terminated path for the whole call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert_eq!(Durations::load(scope.path()), Durations::default());
    }

    #[test]
    fn a_failed_write_leaves_no_temporary_file() {
        let scope = scratch();
        let file = path(scope.path());
        // A directory at the target makes the final rename fail.
        std::fs::create_dir_all(file.join("occupied")).unwrap();
        Durations::record(scope.path(), &[("a", Duration::from_millis(7))]);
        assert_eq!(names(file.parent().unwrap()), ["test-durations"]);
    }

    #[test]
    fn too_many_suites_keep_only_the_current_run() {
        let mut full = Durations(
            (0..MAX_SUITES)
                .map(|index| (format!("old-{index}"), 1))
                .collect(),
        );
        full.merge(&[("old-1", Duration::from_millis(5))]);
        assert_eq!(full.0.len(), MAX_SUITES);
        full.merge(&[("new", Duration::from_millis(9))]);
        assert_eq!(full, durations(&[("new", 9)]));
    }
}
