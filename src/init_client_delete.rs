//! The init deletion-parking family of `lib/dot/init-client.sh`: the
//! same-parent park path, the worktree-content match gate, the three
//! per-kind delete validators, the two private-directory gates, and
//! the parked-generation remover.
//!
//! This module owns the functions from
//! `_dot_init_delete_park_path` through
//! `_dot_init_delete_parked_generation`, plus the two small match
//! gates they call that no lane has claimed: the worktree-content
//! gate `_dot_init_candidate_matches_git` (used by the leaf
//! validator) and the private-directory pair
//! `_dot_init_private_directory_matches` /
//! `_dot_init_private_empty_directory_matches` (used by the parent
//! validator). Transaction lifecycle, host-git identity,
//! git-generation binding, per-entry staging, candidate planning,
//! and record journal families live in sibling modules; rollback, publish,
//! status and command-dispatch families live in adjacent native modules.
//!
//! The implementation stays MSRV-clean (Rust 1.85): no let-chains, no
//! `Command::envs`.
//!
//! Engine boundary: the shell reads the run identity from the
//! `DOT_INIT_NONCE`, `DOT_INIT_COMMIT`, `DOT_INIT_IDENTITY`, and
//! `DOT_INIT_BRANCH` globals and the worktree root from `HOME`.
//! Library code must not mutate the process environment behind the
//! engine, so those cross here as explicit parameters. The shell
//! passes its verifier by function name (`"$verifier" "$park" "$@"`)
//! with trailing match arguments; here the verifier crosses as a
//! `&dyn Fn(&Path) -> bool` closure with those arguments already
//! bound, and the remover name (`leaf`/`parent`/`tree`) crosses as a
//! plain string. `REPLY` outputs surface as return values.

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::SystemTime;

use crate::errors::{Error, Result};
use crate::persisted_identity;
use crate::temp;

/// File name of the staged-generation marker inside a git directory.
const GENERATION_MARKER_NAME: &str = "dot-init-generation-v1";

/// First line of a generation marker, proving its format before any
/// field is trusted.
const GENERATION_HEADER: &str = "cgraf78 dot client generation v1";

/// A path that exists as anything but a missing name: the shell's
/// `[[ -e $path || -L $path ]]`, which also sees dangling symlinks.
/// `symlink_metadata` never follows, so a link reports itself.
fn exists_lexical(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// A symlink of any kind (dangling included): the shell's
/// `[[ -L $path ]]`.
fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_symlink())
}

/// A real directory, never a symlink: the shell's
/// `[[ -d $path && ! -L $path ]]`.
fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// A real regular file, never a symlink: the shell's
/// `[[ -f $path && ! -L $path ]]`.
fn is_real_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
}

/// Effective-uid ownership (`test -O`): the shell gate requires the
/// path to be ours. An unreadable identity fails closed, like the
/// shell's failed `stat`.
fn owned_by_us(path: &Path) -> bool {
    match (temp::current_uid(), temp::path_uid(path)) {
        (Some(uid), Ok(owner)) => uid == owner,
        _ => false,
    }
}

/// `stat -c '%d:%i'` of the object itself, never following links,
/// or `None` when the stat fails.
/// The restore check below compares the parked and replaced
/// identities of the same object; a parked link is that object,
/// not its target, and a dangling link has no followed identity
/// at all. For regular files and directories `lstat` and `stat`
/// agree, so this changes nothing for them.
fn leaf_identity_string(path: &Path) -> Option<String> {
    persisted_identity::LiveIdentity::of_leaf(path)
        .ok()
        .map(|live| format!("{}:{}", live.dev, live.ino))
}

/// Raw bytes of a path, so `$HOME/` prefix checks and `$HOME/$path`
/// joins behave like shell string operations even when `home` has a
/// trailing slash (the doubled separator is preserved, never
/// normalized away).
fn path_bytes(path: &Path) -> &[u8] {
    path.as_os_str().as_bytes()
}

/// `$HOME/$path` by byte concatenation, like the shell's
/// `target=$HOME/$5`.
fn join_home(home: &Path, path: &str) -> PathBuf {
    let mut joined = path_bytes(home).to_vec();
    joined.push(b'/');
    joined.extend_from_slice(path.as_bytes());
    PathBuf::from(OsString::from_vec(joined))
}

/// The shell's `${candidate#"$HOME"/}` guarded by
/// `[[ $candidate == "$HOME/"* ]]`: byte-prefix match only, so a
/// `home` with a trailing slash demands its doubled separator.
fn strip_home_prefix<'a>(home: &Path, candidate: &'a Path) -> Option<&'a str> {
    let home = path_bytes(home);
    let candidate = path_bytes(candidate);
    if candidate.len() <= home.len()
        || candidate[home.len()] != b'/'
        || candidate[..home.len()] != *home
    {
        return None;
    }
    std::str::from_utf8(&candidate[home.len() + 1..]).ok()
}

/// Strip every trailing newline, exactly like command substitution:
/// git prints its object ids followed by one newline, and the shell
/// compares the chomped text.
fn chomp_newlines(bytes: &[u8]) -> &[u8] {
    let mut text = bytes;
    while text.last() == Some(&b'\n') {
        text = &text[..text.len() - 1];
    }
    text
}

/// Run `git --git-dir=<git_dir> <args>`, pinning `LC_ALL=C` like
/// every other lane. The directory crosses as one `--git-dir=`
/// argument built from raw bytes (never a lossy `display`), and
/// `stdin_bytes` feeds the child's stdin when present. `None` when
/// git cannot start, fails, or (for callers that need stdout) emits
/// nothing usable — the shell's `|| return 1` / empty-substitution
/// failure modes. For read-only builtins only: it does not wait for
/// processes that a command might leave behind.
fn run_git_dir(git_dir: &Path, args: &[&str], stdin_bytes: Option<&[u8]>) -> Option<Vec<u8>> {
    crate::cancellation::check().ok()?;
    let mut dir_arg = OsString::from("--git-dir=");
    dir_arg.push(git_dir);
    let mut command = crate::init_client_identity::host_git_command();
    command
        .arg(dir_arg)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // Read-only Git builtins that start no helpers: Detach skips the host-wide
    // completion scan, while cancellation still takes the strict path. A Git
    // wrapper's stragglers may outlive it, and no caller needs them gone.
    let output = match stdin_bytes {
        Some(payload) => crate::cleanup::run_session_output_with_input(
            command,
            payload,
            None,
            crate::cleanup::COMMAND_CAPTURE_LIMIT_BYTES,
            crate::cleanup::LingerPolicy::Detach,
        ),
        None => crate::cleanup::run_session_output(
            command,
            None,
            crate::cleanup::COMMAND_CAPTURE_LIMIT_BYTES,
            crate::cleanup::LingerPolicy::Detach,
        ),
    }
    .ok()?;
    crate::cancellation::check().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(output.stdout)
}

/// `git hash-object --stdin` over raw bytes (content hashing is
/// store-independent, so no `--git-dir`): the shell's
/// `printf ... | git hash-object --stdin`.
fn hash_stdin_bytes(payload: &[u8]) -> Result<String> {
    let mut command = crate::init_client_identity::host_git_command();
    command
        .args(["hash-object", "--stdin"])
        .env("LC_ALL", "C")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // Read-only Git builtin that starts no helpers: Detach skips the host-wide
    // completion scan, while cancellation still takes the strict path. A Git
    // wrapper's stragglers may outlive it, and no caller needs them gone.
    let output = crate::cleanup::run_session_output_with_input(
        command,
        payload,
        None,
        crate::cleanup::COMMAND_CAPTURE_LIMIT_BYTES,
        crate::cleanup::LingerPolicy::Detach,
    )
    .map_err(|source| Error::Io {
        context: "reap git hash-object",
        source,
    })?;
    crate::cancellation::check().map_err(|_| Error::Usage {
        message: "git hash-object interrupted",
    })?;
    if !output.status.success() {
        return Err(Error::Command {
            command: "git hash-object --stdin".to_string(),
            status: Some(output.status.to_string()),
        });
    }
    Ok(String::from_utf8_lossy(chomp_newlines(&output.stdout)).into_owned())
}

/// `git --git-dir=<git_dir> hash-object --stdin` over raw bytes,
/// chomped like the shell's `actual_oid=$(...)`.
fn hash_stdin_git_dir(git_dir: &Path, payload: &[u8]) -> Option<String> {
    run_git_dir(git_dir, &["hash-object", "--stdin"], Some(payload))
        .map(|stdout| String::from_utf8_lossy(chomp_newlines(&stdout)).into_owned())
}

/// `_dot_init_delete_park_path`: the same-parent park name for one
/// doomed path: `<parent>/.dot-init-delete.<nonce>.<kind>.<hash>`
/// where `hash` is `git hash-object --stdin` over `"<kind>\t<key>"`
/// (no trailing newline, exactly like the shell's
/// `printf '%s\t%s'`). Only `leaf`, `parent`, and `git` kinds park;
/// anything else is a usage error, also like the shell's `case`
/// gate.
///
/// The parent is the shell's `${target%/*}` on bytes: the text
/// before the last slash. A target with no slash, an empty parent,
/// or a target that already equals its parent (a bare `/`-less
/// name) fails, so the park always stays beside its target and a
/// rename can never cross filesystems. `nonce` is `DOT_INIT_NONCE`.
pub fn delete_park_path(target: &Path, kind: &str, key: &str, nonce: &str) -> Result<PathBuf> {
    match kind {
        "leaf" | "parent" | "git" => {}
        _ => {
            return Err(Error::Usage {
                message: "delete park kind must be leaf, parent, or git",
            });
        }
    }
    let mut payload = Vec::with_capacity(kind.len() + key.len() + 1);
    payload.extend_from_slice(kind.as_bytes());
    payload.push(b'\t');
    payload.extend_from_slice(key.as_bytes());
    let hash = hash_stdin_bytes(&payload)?;
    let target = path_bytes(target);
    let slash = target.iter().rposition(|byte| *byte == b'/');
    let parent = match slash {
        Some(position) => &target[..position],
        None => target,
    };
    if parent.is_empty() || parent == target {
        return Err(Error::Usage {
            message: "delete target has no parent directory",
        });
    }
    let mut park = parent.to_vec();
    park.push(b'/');
    park.extend_from_slice(b".dot-init-delete.");
    park.extend_from_slice(nonce.as_bytes());
    park.push(b'.');
    park.extend_from_slice(kind.as_bytes());
    park.push(b'.');
    park.extend_from_slice(hash.as_bytes());
    Ok(PathBuf::from(OsString::from_vec(park)))
}

/// `_dot_init_candidate_matches_git`: the `$HOME/$path` worktree
/// entry carries exactly the tracked `mode`/`oid` generation. The
/// `commit` revision selects nothing here — the shell binds `$2` and
/// never reads it — but the arity stays so callers map positionally.
///
/// Symlinks hash their bare `readlink` bytes: git stores a symlink
/// blob as exactly the target bytes, with no trailing newline. The
/// shell-era check hashed `"<target>\n"` instead — its
/// `link_target=$(readlink "$target"; printf .)` trick preserved
/// `readlink`'s own newline (`${link_target%.}` only drops the
/// sentinel dot) — so a live symlink could never match its tree
/// blob and init publication of any symlink always failed. That
/// defect stayed latent because no tracked tree carried a symlink
/// until dotfiles gained one, and the Rust port reproduced it byte
/// for byte. This engine deliberately breaks that parity: hashing
/// the bare bytes makes a live symlink match its tree blob, the
/// same convention `init_client_candidate` and the pull path
/// (`file_text_digest` over raw link bytes) already use.
/// Regular files hash through `git hash-object --no-filters` with an
/// owner-execute check (`100755` needs any execute bit,
/// `100644` needs none); any other mode fails outright.
pub fn candidate_matches_git(
    git_dir: &Path,
    _commit: &str,
    mode: &str,
    oid: &str,
    path: &str,
    home: &Path,
) -> bool {
    let target = join_home(home, path);
    match mode {
        "120000" => {
            if !is_symlink(&target) {
                return false;
            }
            let link = match std::fs::read_link(&target) {
                Ok(link) => link,
                Err(_) => return false,
            };
            let payload = link.as_os_str().as_bytes().to_vec();
            match hash_stdin_git_dir(git_dir, &payload) {
                Some(actual) => actual == oid,
                None => false,
            }
        }
        "100644" | "100755" => {
            if !is_real_file(&target) {
                return false;
            }
            match hash_live_file(git_dir, &target) {
                Some(actual) => {
                    if actual != oid {
                        return false;
                    }
                }
                None => return false,
            }
            let raw = match temp::file_mode(&target) {
                Ok(mode) => mode,
                Err(_) => return false,
            };
            if mode == "100755" {
                raw & 0o111 != 0
            } else {
                raw & 0o111 == 0
            }
        }
        _ => false,
    }
}

/// `git --git-dir=<git_dir> hash-object --no-filters -- <target>`,
/// chomped like the shell's `actual_oid=$(...)`.
fn hash_live_file(git_dir: &Path, target: &Path) -> Option<String> {
    crate::cancellation::check().ok()?;
    let target = target.as_os_str().to_os_string();
    let mut dir_arg = OsString::from("--git-dir=");
    dir_arg.push(git_dir);
    let mut command = crate::init_client_identity::host_git_command();
    command
        .arg(dir_arg)
        .args(["hash-object", "--no-filters", "--"])
        .arg(target)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // Read-only Git builtin that starts no helpers: Detach skips the host-wide
    // completion scan, while cancellation still takes the strict path. A Git
    // wrapper's stragglers may outlive it, and no caller needs them gone.
    let output = crate::cleanup::run_session_output(
        command,
        None,
        crate::cleanup::COMMAND_CAPTURE_LIMIT_BYTES,
        crate::cleanup::LingerPolicy::Detach,
    )
    .ok()?;
    crate::cancellation::check().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(chomp_newlines(&output.stdout)).into_owned())
}

/// `_dot_init_private_directory_matches`: a real directory owned by
/// us whose permission bits grant nothing to group or other
/// (`mode & 077 == 0`). The optional identity (`dev:ino` text) and
/// mode (bare octal text like `stat` prints, so `"0700"` never equals
/// `"700"`) narrow the match when present, exactly like the shell's
/// `${2:-}` / `${3:-}` defaults. `journaled` bounds a renumbered device
/// in a journaled identity (see [`persisted_identity`]).
pub fn private_directory_matches(
    path: &Path,
    expected_identity: Option<&str>,
    expected_mode: Option<&str>,
    journaled: Option<SystemTime>,
) -> bool {
    if !is_real_dir(path) || !owned_by_us(path) {
        return false;
    }
    let raw = match temp::file_mode(path) {
        Ok(mode) => mode,
        Err(_) => return false,
    };
    let text = format!("{raw:o}");
    if !text.bytes().all(|byte| (b'0'..=b'7').contains(&byte)) {
        return false;
    }
    if raw & 0o77 != 0 {
        return false;
    }
    if expected_mode.is_some_and(|mode| mode != text) {
        return false;
    }
    if expected_identity
        .is_some_and(|identity| !persisted_identity::path_matches(path, identity, journaled))
    {
        return false;
    }
    true
}

/// `_dot_init_private_empty_directory_matches`: the private-directory
/// gate above, plus no entries at all. The shell globs with
/// `nullglob` and `dotglob` (dotfiles count, `.`/`..` never do), so
/// an unreadable directory also reports empty — a failed read here
/// matches that, and per-entry read errors simply skip, the way the
/// glob skips names it cannot see.
pub fn private_empty_directory_matches(
    path: &Path,
    expected_identity: Option<&str>,
    expected_mode: Option<&str>,
    journaled: Option<SystemTime>,
) -> bool {
    if !private_directory_matches(path, expected_identity, expected_mode, journaled) {
        return false;
    }
    match std::fs::read_dir(path) {
        Ok(entries) => entries.filter_map(|entry| entry.ok()).count() == 0,
        Err(_) => true,
    }
}

/// `_dot_init_leaf_delete_matches`: the parked candidate still has
/// the recorded identity, still lives under `home`, and still
/// carries the tracked `mode`/`oid` generation. A failed stat never
/// matches, like the shell's empty `$(... || true)`; `journaled` bounds
/// a renumbered device (see [`persisted_identity`]).
#[allow(clippy::too_many_arguments)]
pub fn leaf_delete_matches(
    candidate: &Path,
    expected_identity: &str,
    git_dir: &Path,
    commit: &str,
    mode: &str,
    oid: &str,
    home: &Path,
    journaled: Option<SystemTime>,
) -> bool {
    if !persisted_identity::path_matches_mode(mode, candidate, expected_identity, journaled) {
        return false;
    }
    let relative = match strip_home_prefix(home, candidate) {
        Some(relative) => relative,
        None => return false,
    };
    candidate_matches_git(git_dir, commit, mode, oid, relative, home)
}

/// `_dot_init_parent_delete_matches`: the parked candidate is still
/// the unchanged empty mode-locked directory the intent recorded —
/// nothing more than the empty-directory gate above.
pub fn parent_delete_matches(
    candidate: &Path,
    expected_identity: &str,
    expected_mode: &str,
    journaled: Option<SystemTime>,
) -> bool {
    private_empty_directory_matches(
        candidate,
        Some(expected_identity),
        Some(expected_mode),
        journaled,
    )
}

/// `_dot_init_git_delete_matches`: the parked candidate still has
/// the recorded git-directory identity and still carries this run's
/// generation marker and branch tip. The generation check requires
/// the marker header plus one
/// `nonce=`/`commit=`/`identity=` line each, then
/// `refs/heads/<branch>` resolving to `commit`. Like the shell, the
/// generation gate runs against the candidate itself (the parked
/// generation), so there is no separate store parameter.
///
/// `nonce`, `commit`, `identity`, and `branch` are `DOT_INIT_NONCE`,
/// `DOT_INIT_COMMIT`, `DOT_INIT_IDENTITY`, and `DOT_INIT_BRANCH`.
///
/// `journaled` bounds a renumbered device in the recorded identity (see
/// [`persisted_identity`]).
pub fn git_delete_matches(
    candidate: &Path,
    expected_identity: &str,
    nonce: &str,
    commit: &str,
    identity: &str,
    branch: &str,
    journaled: Option<SystemTime>,
) -> bool {
    if !persisted_identity::path_matches(candidate, expected_identity, journaled) {
        return false;
    }
    generation_matches(candidate, nonce, commit, identity, branch)
}

/// `<git_dir>/dot-init-generation-v1` by byte concatenation, like the
/// shell's `printf '%s/...'`.
fn generation_marker(git_dir: &Path) -> PathBuf {
    let mut marker = git_dir.as_os_str().to_os_string();
    marker.push("/");
    marker.push(GENERATION_MARKER_NAME);
    PathBuf::from(marker)
}

/// Validate that the marker sits under
/// a real `git_dir`, is a real file owned by us, and holds exactly
/// the header plus one `nonce=`, one `commit=`, and one `identity=`
/// line equal to this run. Duplicate or unknown keys, lines without
/// `=`, and any line-count other than four all fail.
///
/// Line splitting follows the shell's `read`: bytes divide on `\n`,
/// a missing trailing newline still yields its final line, a
/// trailing newline adds no phantom empty line, and carriage returns
/// stay put.
fn generation_marker_matches(git_dir: &Path, nonce: &str, commit: &str, identity: &str) -> bool {
    if !is_real_dir(git_dir) {
        return false;
    }
    let marker = generation_marker(git_dir);
    if !is_real_file(&marker) || !owned_by_us(&marker) {
        return false;
    }
    let bytes = match std::fs::read(&marker) {
        Ok(bytes) => bytes,
        Err(_) => return false,
    };
    let mut lines: Vec<&[u8]> = bytes.split(|byte| *byte == b'\n').collect();
    if lines.last().is_some_and(|last| last.is_empty()) {
        lines.pop();
    }
    if lines.is_empty() || lines[0] != GENERATION_HEADER.as_bytes() {
        return false;
    }
    let mut seen_nonce = false;
    let mut seen_commit = false;
    let mut seen_identity = false;
    for line in &lines[1..] {
        let Some(equal) = line.iter().position(|byte| *byte == b'=') else {
            return false;
        };
        let (key, value) = (&line[..equal], &line[equal + 1..]);
        match key {
            b"nonce" if !seen_nonce => {
                seen_nonce = true;
                if value != nonce.as_bytes() {
                    return false;
                }
            }
            b"commit" if !seen_commit => {
                seen_commit = true;
                if value != commit.as_bytes() {
                    return false;
                }
            }
            b"identity" if !seen_identity => {
                seen_identity = true;
                if value != identity.as_bytes() {
                    return false;
                }
            }
            _ => return false,
        }
    }
    lines.len() == 4 && seen_nonce && seen_commit && seen_identity
}

/// Require that the marker matches and `refs/heads/<branch>`
/// resolves to `commit`. The rev-parse comparison chomps trailing
/// newlines exactly like the shell's `$(...)`; a failed git run
/// fails the match, also like the shell.
fn generation_matches(
    git_dir: &Path,
    nonce: &str,
    commit: &str,
    identity: &str,
    branch: &str,
) -> bool {
    if !generation_marker_matches(git_dir, nonce, commit, identity) {
        return false;
    }
    let reference = format!("refs/heads/{branch}");
    let stdout = match run_git_dir(git_dir, &["rev-parse", &reference], None) {
        Some(stdout) => stdout,
        None => return false,
    };
    chomp_newlines(&stdout) == commit.as_bytes()
}

/// `_dot_init_delete_parked_generation`: remove exactly one validated
/// generation. Deleting by pathname is unsafe after validation —
/// another process can replace that pathname before `rm` runs — so
/// the caller first selects one generation with an exclusive
/// same-parent rename into `park`, the `verifier` validates the
/// parked inode and contents (twice: before and right before
/// removal, so a changed parked generation is preserved rather than
/// deleted merely for occupying the park name), and only that parked
/// generation goes to the `remover`: `leaf` (`rm -f`), `parent`
/// (`rmdir`), or `tree` (`rm -rf`); anything else fails.
///
/// When `park` starts vacant and the target exists, the move happens
/// here; when both start vacant there is nothing to do (success,
/// like the shell's early `return 0`). When validation fails after
/// this call parked the target, the original is moved back — but
/// only while the destination stayed vacant and only when the
/// restored identity still matches, exactly like the shell. A
/// `target` that reappears between validation and removal
/// (`target_won`) fails the call even after a clean removal, also
/// like the shell's trailing gate.
///
/// `cache` backs both `_dot_move_noreplace` steps.
pub fn delete_parked_generation(
    target: &Path,
    park: &Path,
    remover: &str,
    verifier: &dyn Fn(&Path) -> bool,
    cache: &mut temp::MoveCache,
) -> bool {
    let mut parked_now = false;
    if !exists_lexical(park) {
        if !exists_lexical(target) {
            return true;
        }
        if temp::move_noreplace_cached(target, park, cache).is_err() {
            return false;
        }
        parked_now = true;
    }
    if !verifier(park) {
        if parked_now && !exists_lexical(target) {
            let Some(parked_identity) = leaf_identity_string(park) else {
                return false;
            };
            if temp::move_noreplace_cached(park, target, cache).is_err() {
                return false;
            }
            if leaf_identity_string(target).as_deref() != Some(parked_identity.as_str()) {
                return false;
            }
        }
        return false;
    }
    let target_won = exists_lexical(target);
    // Revalidate immediately before removal so a changed parked
    // generation is preserved rather than deleted merely because it
    // occupies the park name.
    if !verifier(park) {
        return false;
    }
    match remover {
        "leaf" => {
            if let Err(source) = std::fs::remove_file(park) {
                if source.kind() != std::io::ErrorKind::NotFound {
                    return false;
                }
            }
        }
        "parent" => {
            if std::fs::remove_dir(park).is_err() {
                return false;
            }
        }
        "tree" => {
            if let Err(source) = std::fs::remove_dir_all(park) {
                if source.kind() != std::io::ErrorKind::NotFound {
                    return false;
                }
            }
        }
        _ => return false,
    }
    !exists_lexical(park) && !target_won
}

#[cfg(test)]
mod tests {
    use super::*;
    use dot_test_support::TempDir;

    #[test]
    fn content_hashes_run_without_host_process_snapshot() {
        crate::cleanup::reset_global_process_snapshot_calls();
        let dir = TempDir::new("delete-hash-no-scan").expect("scratch");
        let status = dot_test_support::git()
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .expect("git init fixture");
        assert!(status.success());
        let git_dir = dir.path().join(".git");
        let file = dir.path().join("empty");
        std::fs::write(&file, b"").expect("file");
        assert_eq!(
            hash_stdin_bytes(b"").expect("hash"),
            "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
        );
        assert_eq!(
            hash_stdin_git_dir(&git_dir, b"").as_deref(),
            Some("e69de29bb2d1d6434b8b29ae775ad8c2e48c5391")
        );
        assert_eq!(
            hash_live_file(&git_dir, &file).as_deref(),
            Some("e69de29bb2d1d6434b8b29ae775ad8c2e48c5391")
        );
        // The branch check before a parked repository is deleted runs without
        // input, which is a separate path through `run_git_dir`.
        assert_eq!(
            run_git_dir(&git_dir, &["rev-parse", "--git-dir"], None).map(|out| !out.is_empty()),
            Some(true)
        );
        assert_eq!(
            crate::cleanup::global_process_snapshot_calls(),
            0,
            "a content hash must not pay a host-wide process walk"
        );
    }
}
