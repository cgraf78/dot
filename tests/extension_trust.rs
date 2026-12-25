//! Native security contracts for extension files and retiring overlays.

use dot::extension_trust::{self as trust, Inputs};
use dot_test_support::TempDir;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;
use std::process::{Command, Stdio};

fn euid() -> u32 {
    unsafe { libc::geteuid() }
}
fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}
fn dir(root: &Path, name: &str, mode: u32) -> std::path::PathBuf {
    let path = root.join(name);
    std::fs::create_dir_all(&path).unwrap();
    chmod(&path, mode);
    path
}
fn file(root: &Path, name: &str, bytes: &[u8], mode: u32) -> std::path::PathBuf {
    let path = root.join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, bytes).unwrap();
    chmod(&path, mode);
    path
}
fn isolated_git() -> Command {
    let mut command = Command::new(dot_test_support::real_tool("git"));
    command
        .env_clear()
        .env("LC_ALL", "C")
        .env("PATH", std::env::var_os("PATH").unwrap_or_default());
    dot_test_support::isolate_git(&mut command);
    command
}
fn git_repo(path: &Path, origin: &str) {
    dir(
        path.parent().unwrap(),
        path.file_name().unwrap().to_str().unwrap(),
        0o700,
    );
    assert!(
        isolated_git()
            .arg("init")
            .arg("-q")
            .arg("--template=")
            .arg(path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    );
    assert!(
        isolated_git()
            .arg("-C")
            .arg(path)
            .args(["remote", "add", "origin", origin])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    );
}
fn inputs(home: &Path) -> Inputs {
    let h = home.to_string_lossy().into_owned();
    Inputs {
        euid: euid(),
        home: h.clone(),
        extensions_dir: format!("{h}/ext"),
        manifest: String::new(),
    }
}

#[test]
fn stat_root_and_component_walk_reject_writable_links_and_bad_shapes() {
    let fixture = TempDir::new("trust-stat").unwrap();
    let root = dir(fixture.path(), "ext", 0o700);
    let root_s = root.to_string_lossy();
    let good = file(&root, "good/tool", b"x", 0o644);
    assert!(trust::file_stat(&good, euid()));
    assert!(trust::directory_stat(&root, euid()));
    assert!(trust::root_validate(&root_s, euid()));
    assert!(trust::parent_components_validate(&good, &root_s, euid()));
    chmod(&good, 0o666);
    assert!(!trust::file_stat(&good, euid()));
    chmod(&good, 0o644);
    std::fs::hard_link(&good, root.join("hard")).unwrap();
    assert!(!trust::file_stat(&good, euid()));
    for bad in [
        "",
        "/",
        "relative",
        "/tmp/",
        "/tmp//x",
        "/tmp/./x",
        "/tmp/../x",
        "/tmp\nx",
    ] {
        assert!(!trust::root_validate(bad, euid()));
    }
    chmod(&root.join("good"), 0o722);
    assert!(!trust::parent_components_validate(&good, &root_s, euid()));
    std::os::unix::fs::symlink(&root, fixture.path().join("ext-link")).unwrap();
    assert!(!trust::root_validate(
        &fixture.path().join("ext-link").to_string_lossy(),
        euid()
    ));
}

fn authorized(home: &Path) -> (Inputs, String, std::path::PathBuf) {
    let mut input = inputs(home);
    let ext = dir(home, "ext", 0o700);
    input.extensions_dir = ext.to_string_lossy().into();
    let checkout = home.join(".dotfiles-web");
    git_repo(&checkout, "file:///repo/web.git");
    file(&checkout, "home/ext/tool", b"tool\n", 0o644);
    let manifest = file(home, "manifest", b"ext/tool\tweb\n", 0o644);
    input.manifest = manifest.to_string_lossy().into();
    let link = ext.join("tool");
    std::os::unix::fs::symlink("../.dotfiles-web/home/ext/tool", &link).unwrap();
    let h = home.to_string_lossy();
    let record =
        format!("web|{h}/.dotfiles-web|file:///repo/web.git|{h}/conf/10-web.conf|false|git");
    (input, record, link)
}

#[test]
fn symlink_authority_binds_manifest_owner_target_checkout_and_origin() {
    let fixture = TempDir::new("trust-link").unwrap();
    let home = fixture.path();
    let (input, record, link) = authorized(home);
    assert!(trust::symlink_authorized(
        &link,
        &input.home,
        &input.manifest,
        std::slice::from_ref(&record),
        euid()
    ));
    for bad in [
        record.replace("web|", "ghost|"),
        record.replace("web.git", "other.git"),
        record.replace("|false|git", "|false|none"),
    ] {
        assert!(!trust::symlink_authorized(
            &link,
            &input.home,
            &input.manifest,
            &[bad],
            euid()
        ));
    }
    std::fs::write(&input.manifest, b"other\tweb\n").unwrap();
    assert!(!trust::symlink_authorized(
        &link,
        &input.home,
        &input.manifest,
        &[record],
        euid()
    ));
}

#[test]
fn symlink_authority_rejects_inactive_writable_and_outside_implementations() {
    let fixture = TempDir::new("trust-link-boundaries").unwrap();
    let home = fixture.path();
    let (input, record, link) = authorized(home);
    assert!(!trust::symlink_authorized(
        &link,
        &input.home,
        &input.manifest,
        &[],
        euid()
    ));

    let implementation_parent = home.join(".dotfiles-web/home/ext");
    chmod(&implementation_parent, 0o775);
    assert!(!trust::symlink_authorized(
        &link,
        &input.home,
        &input.manifest,
        std::slice::from_ref(&record),
        euid()
    ));
    chmod(&implementation_parent, 0o700);

    let outside = file(home, "outside.sh", b"merge() { :; }\n", 0o644);
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    std::fs::write(
        &input.manifest,
        format!("ext/tool\tweb\t{}\n", outside.display()),
    )
    .unwrap();
    assert!(!trust::symlink_authorized(
        &link,
        &input.home,
        &input.manifest,
        &[record],
        euid()
    ));
}

#[test]
fn file_and_directory_validation_revalidate_every_entry() {
    let fixture = TempDir::new("trust-entry").unwrap();
    let home = fixture.path();
    let (input, record, link) = authorized(home);
    assert!(trust::file_validate(
        &link,
        &input,
        std::slice::from_ref(&record)
    ));
    let plain = file(Path::new(&input.extensions_dir), "plain", b"x", 0o644);
    assert!(trust::file_validate(&plain, &input, &[]));
    chmod(&plain, 0o666);
    assert!(!trust::file_validate(&plain, &input, &[]));
    let clean = dir(Path::new(&input.extensions_dir), "clean/sub", 0o700);
    assert!(trust::directory_validate(
        &clean,
        &input.extensions_dir,
        euid()
    ));
    let open = dir(Path::new(&input.extensions_dir), "open", 0o755);
    assert!(trust::directory_validate(
        &open,
        &input.extensions_dir,
        euid()
    ));
    chmod(&open, 0o777);
    assert!(!trust::directory_validate(
        &open,
        &input.extensions_dir,
        euid()
    ));
    std::os::unix::fs::symlink("clean", Path::new(&input.extensions_dir).join("dir-link")).unwrap();
    assert!(!trust::directory_validate(
        &Path::new(&input.extensions_dir).join("dir-link"),
        &input.extensions_dir,
        euid()
    ));
}

#[test]
fn deactivation_requires_fixed_regular_script_and_saved_git_identity() {
    let fixture = TempDir::new("trust-deactivate").unwrap();
    let home = fixture.path();
    let checkout = home.join(".dotfiles-web");
    git_repo(&checkout, "file:///repo/web.git");
    let script = file(&checkout, "dot/profile-deactivate", b"#!/bin/sh\n", 0o600);
    let h = home.to_string_lossy();
    let record =
        format!("web|{h}/.dotfiles-web|file:///repo/web.git|{h}/conf/10-web.conf|false|git");
    let script_s = script.to_string_lossy();
    assert!(trust::deactivation_validate(&record, &script_s, &h, euid()).is_ok());
    for bad in [
        record.replace("|false|git", "|false|none"),
        record.replace("web.git", "other.git"),
        record.replace(".dotfiles-web|", ".dotfiles-ghost|"),
    ] {
        assert!(trust::deactivation_validate(&bad, &script_s, &h, euid()).is_err());
    }
    assert!(trust::deactivation_validate(&record, &format!("{h}/elsewhere"), &h, euid()).is_err());

    let real = checkout.join("dot/profile-deactivate.real");
    std::fs::rename(&script, &real).unwrap();
    std::os::unix::fs::symlink("profile-deactivate.real", &script).unwrap();
    assert!(trust::deactivation_validate(&record, &script_s, &h, euid()).is_err());
    std::fs::remove_file(&script).unwrap();
    std::fs::rename(&real, &script).unwrap();

    let hardlink = checkout.join("dot/profile-deactivate.hardlink");
    if std::fs::hard_link(&script, &hardlink).is_ok() {
        assert!(trust::deactivation_validate(&record, &script_s, &h, euid()).is_err());
        std::fs::remove_file(hardlink).unwrap();
    }
    chmod(&script, 0o620);
    assert!(trust::deactivation_validate(&record, &script_s, &h, euid()).is_err());
    chmod(&script, 0o600);
    chmod(&checkout.join("dot"), 0o777);
    assert!(trust::deactivation_validate(&record, &script_s, &h, euid()).is_err());
}

/// Run `dot_retiring_overlay_file` once per relative path with `root` as
/// the retiring checkout, printing `<status> <REPLY>` per call.
fn retiring_files(root: &Path, relatives: &[&str]) -> Vec<String> {
    let output = Command::new(dot_test_support::bash())
        .args([
            "--noprofile",
            "--norc",
            "-c",
            ". \"$DOT_SOURCE_ROOT/lib/dot/public/hook-runtime-v1/extension-trust.sh\"\n\
             for relative in \"$@\"; do\n\
               REPLY=\n\
               if dot_retiring_overlay_file \"$relative\"; then code=0; else code=$?; fi\n\
               printf '%s %s\\n' \"$code\" \"$REPLY\"\n\
             done\n",
            "retiring",
        ])
        .args(relatives)
        .env_clear()
        .env("DOT_RETIRING_OVERLAY_ROOT", root)
        .env("DOT_SOURCE_ROOT", env!("CARGO_MANIFEST_DIR"))
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("LC_ALL", "C")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn retiring_file_distinguishes_usage_from_refusal() {
    let fixture = TempDir::new("trust-retiring").unwrap();
    let root = dir(fixture.path(), "retiring", 0o700);
    let good = file(&root, "support/deep.conf", b"ok", 0o644);
    let malformed = [
        "", "/abs", ".", "..", "./x", "../x", "a/./b", "a/../b", "a/", "a//b",
    ];
    let mut relatives = vec!["support/deep.conf", "missing", "support"];
    relatives.extend(malformed);
    let mut expected = vec![
        format!("0 {}", good.display()),
        "1 ".to_string(),
        "1 ".to_string(),
    ];
    expected.extend(malformed.iter().map(|_| "2 ".to_string()));
    assert_eq!(retiring_files(&root, &relatives), expected);

    let refused = |label: &str| {
        assert_eq!(
            retiring_files(&root, &["support/deep.conf"]),
            ["1 "],
            "{label}"
        );
    };
    let real = root.join("support/deep.real");
    std::fs::rename(&good, &real).unwrap();
    std::os::unix::fs::symlink("deep.real", &good).unwrap();
    refused("symlinked file");
    std::fs::remove_file(&good).unwrap();
    std::fs::rename(&real, &good).unwrap();
    let hardlink = root.join("support/deep.hardlink");
    if std::fs::hard_link(&good, &hardlink).is_ok() {
        refused("hard-linked file");
        std::fs::remove_file(hardlink).unwrap();
    }
    chmod(&root.join("support"), 0o777);
    refused("writable parent");
    chmod(&root.join("support"), 0o700);
    assert_eq!(
        retiring_files(fixture.path(), &["retiring/support/deep.conf"]),
        [format!("0 {}", good.display())]
    );
    let missing_root = fixture.path().join("gone");
    assert_eq!(
        retiring_files(&missing_root, &["support/deep.conf"]),
        ["1 "]
    );
}

/// K10: a worker validates every overlay-owned support file an extension
/// sources, and each validation used to re-run the overlay's two-process Git
/// identity probe. The worker now verifies a checkout once and keeps
/// running every per-file stat check.
#[test]
fn shell_worker_verifies_each_overlay_checkout_once() {
    let fixture = TempDir::new_exec("trust-shell-memo").unwrap();
    let home = fixture.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let ext = dir(&home, "ext", 0o700);
    let checkout = home.join(".dotfiles-web");
    git_repo(&checkout, "file:///repo/web.git");
    for name in ["one", "two"] {
        file(&checkout, &format!("home/ext/{name}"), b"x\n", 0o644);
        std::os::unix::fs::symlink(format!("../.dotfiles-web/home/ext/{name}"), ext.join(name))
            .unwrap();
    }
    let manifest = file(&home, "manifest", b"ext/one\tweb\next/two\tweb\n", 0o644);
    let h = home.to_string_lossy();
    let record =
        format!("web|{h}/.dotfiles-web|file:///repo/web.git|{h}/conf/10-web.conf|false|git");
    // A logging `git` in front of the real one counts the identity probes.
    let bin = dir(fixture.path(), "bin", 0o700);
    let log = fixture.path().join("git.log");
    let real = dot_test_support::real_tool("git");
    file(
        &bin,
        "git",
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
            log.display(),
            real.display()
        )
        .as_bytes(),
        0o755,
    );
    let runtime = Path::new(env!("CARGO_MANIFEST_DIR")).join("lib/dot/public/hook-runtime-v1");
    let script = format!(
        "set -euo pipefail\n\
         OVERLAYS=('{record}')\n\
         . '{runtime}/repos/config.sh'\n\
         . '{runtime}/repos/overlays.sh'\n\
         . '{runtime}/extension-trust.sh'\n\
         _dot_extension_file_validate \"$DOT_EXTENSIONS_DIR/one\"\n\
         _dot_extension_file_validate \"$DOT_EXTENSIONS_DIR/two\"\n\
         chmod 666 \"$HOME/.dotfiles-web/home/ext/two\"\n\
         if _dot_extension_file_validate \"$DOT_EXTENSIONS_DIR/two\"; then exit 3; fi\n",
        runtime = runtime.display(),
    );
    let mut command = Command::new(dot_test_support::bash());
    dot_test_support::isolate_git(&mut command);
    let status = command
        .args(["--noprofile", "--norc", "-c", &script])
        .env("HOME", &home)
        .env("DOT_EXTENSIONS_DIR", &ext)
        .env("DOT_OVERLAY_MANIFEST", &manifest)
        .env(
            "PATH",
            format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .env("LC_ALL", "C")
        .status()
        .unwrap();
    assert!(
        status.success(),
        "validation (or the writable-file refusal) failed: {status:?}"
    );
    let calls = std::fs::read_to_string(&log).unwrap_or_default();
    let probes = |needle: &str| calls.lines().filter(|line| line.contains(needle)).count();
    assert_eq!(probes("rev-parse --show-toplevel"), 1, "{calls}");
    assert_eq!(probes("remote.origin.url"), 1, "{calls}");
}

/// Run `script` in a worker-like shell for the overlay `web` below `home`, with
/// `bin` first on PATH.
fn overlay_shell(home: &Path, bin: &Path, script: &str) -> std::process::Output {
    let h = home.to_string_lossy();
    let runtime = Path::new(env!("CARGO_MANIFEST_DIR")).join("lib/dot/public/hook-runtime-v1");
    let body = format!(
        "set -euo pipefail\n\
         OVERLAYS=('web|{h}/.dotfiles-web|file:///repo/web.git|{h}/conf/10-web.conf|false|git')\n\
         . '{runtime}/repos/config.sh'\n\
         . '{runtime}/repos/overlays.sh'\n\
         . '{runtime}/extension-trust.sh'\n\
         {script}",
        runtime = runtime.display(),
    );
    let mut command = Command::new(dot_test_support::bash());
    dot_test_support::isolate_git(&mut command);
    command
        .args(["--noprofile", "--norc", "-c", &body])
        .env("HOME", home)
        .env("DOT_EXTENSIONS_DIR", home.join("ext"))
        .env("DOT_OVERLAY_MANIFEST", home.join("manifest"))
        .env(
            "PATH",
            format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .env("LC_ALL", "C")
        .output()
        .unwrap()
}

/// A HOME with `ext/lib/plain`, and `ext/lib/linked` from the overlay `web`.
fn overlay_home(fixture: &TempDir) -> std::path::PathBuf {
    let home = dir(fixture.path(), "home", 0o755);
    git_repo(&home.join(".dotfiles-web"), "file:///repo/web.git");
    for below in ["ext", ".dotfiles-web/home/ext"] {
        dir(&home, below, 0o755);
        dir(&home, &format!("{below}/lib"), 0o755);
    }
    chmod(&home.join(".dotfiles-web/home"), 0o755);
    file(&home, "ext/lib/plain", b"x\n", 0o644);
    file(&home, ".dotfiles-web/home/ext/lib/linked", b"x\n", 0o644);
    std::os::unix::fs::symlink(
        "../../.dotfiles-web/home/ext/lib/linked",
        home.join("ext/lib/linked"),
    )
    .unwrap();
    file(&home, "manifest", b"ext/lib/linked\tweb\n", 0o644);
    home
}

/// The shell checks one file and every directory above it with one `stat`, so
/// each of them must still be able to refuse the file by itself.
#[test]
fn shell_refuses_a_file_below_any_directory_others_can_write() {
    let fixture = TempDir::new_exec("trust-shell-levels").unwrap();
    let home = overlay_home(&fixture);
    let bin = dir(fixture.path(), "bin", 0o700);
    let accepted = || {
        let output = overlay_shell(
            &home,
            &bin,
            "for name in plain linked; do\n\
             if _dot_extension_file_validate \"$DOT_EXTENSIONS_DIR/lib/$name\"; then\n\
             printf '%s ' \"$name\"; fi; done\n",
        );
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    assert_eq!(accepted(), "plain linked ");
    for (path, still) in [
        ("ext", ""),
        ("ext/lib", ""),
        ("ext/lib/plain", "linked "),
        (".dotfiles-web", "plain "),
        (".dotfiles-web/home", "plain "),
        (".dotfiles-web/home/ext", "plain "),
        (".dotfiles-web/home/ext/lib", "plain "),
        (".dotfiles-web/home/ext/lib/linked", "plain "),
    ] {
        let path = home.join(path);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        for open in [0o020, 0o002] {
            chmod(&path, mode | open);
            assert_eq!(accepted(), still, "{} {open:o}", path.display());
        }
        chmod(&path, mode);
    }
    for (path, still) in [
        ("ext/lib/plain", "linked "),
        (".dotfiles-web/home/ext/lib/linked", "plain "),
    ] {
        let second = fixture.path().join("second-name");
        if std::fs::hard_link(home.join(path), &second).is_ok() {
            assert_eq!(accepted(), still, "hard link to {path}");
            std::fs::remove_file(second).unwrap();
        }
    }
    assert_eq!(accepted(), "plain linked ");
}

/// Every hook loads several support files on every update, so the number of
/// programs per file is what an unchanged update costs. macOS reads metadata
/// with its own `stat`, which the logging copy on PATH cannot see.
#[test]
#[cfg(not(target_os = "macos"))]
fn shell_checks_a_file_and_its_directories_with_one_stat() {
    let fixture = TempDir::new_exec("trust-shell-starts").unwrap();
    let home = overlay_home(&fixture);
    let bin = dir(fixture.path(), "bin", 0o700);
    let log = fixture.path().join("stat.log");
    file(
        &bin,
        "stat",
        format!(
            "#!/bin/sh\nprintf 'stat\\n' >> '{}'\nexec '{}' \"$@\"\n",
            log.display(),
            dot_test_support::real_tool("stat").display()
        )
        .as_bytes(),
        0o755,
    );
    let starts = |name: &str| {
        std::fs::write(&log, "").unwrap();
        let output = overlay_shell(
            &home,
            &bin,
            &format!("_dot_extension_file_validate \"$DOT_EXTENSIONS_DIR/lib/{name}\"\n"),
        );
        assert!(output.status.success(), "{output:?}");
        std::fs::read_to_string(&log).unwrap().lines().count()
    };
    assert_eq!(starts("plain"), 1);
    // The second one reads the overlay manifest, which names the owner.
    assert_eq!(starts("linked"), 2);
}

/// Whether the shell accepts `name` below `ext/lib` after `setup` ran in it.
fn shell_accepts(home: &Path, bin: &Path, setup: &str, name: &str) -> bool {
    let output = overlay_shell(
        home,
        bin,
        &format!(
            "{setup}\n\
             if _dot_extension_file_validate \"$DOT_EXTENSIONS_DIR/lib/{name}\"; then\n\
             printf accepted; else printf refused; fi\n"
        ),
    );
    match output.stdout.as_slice() {
        b"accepted" => true,
        b"refused" => false,
        _ => panic!("{output:?}"),
    }
}

/// The checks run inside a hook. A readonly variable of the hook must neither
/// point them at another file nor refuse a good one.
#[test]
fn shell_checks_do_not_use_a_readonly_variable_of_the_hook() {
    let fixture = TempDir::new_exec("trust-shell-readonly").unwrap();
    let home = overlay_home(&fixture);
    let bin = dir(fixture.path(), "bin", 0o700);
    file(&home, "ext/lib/open", b"x\n", 0o644);
    chmod(&home.join("ext/lib/open"), 0o666);
    for name in [
        "file",
        "directories",
        "uid",
        "mode",
        "links",
        "count",
        "output",
        "text",
        "cell",
        "unusual",
        "records",
        "link",
    ] {
        let setup = format!("readonly {name}=\"$DOT_EXTENSIONS_DIR/lib/plain\"");
        assert!(!shell_accepts(&home, &bin, &setup, "open"), "{name}");
        assert!(shell_accepts(&home, &bin, &setup, "plain"), "{name}");
    }
    for name in ["_dot_trust_file", "_dot_trust_directories"] {
        let setup = format!("readonly {name}=\"$DOT_EXTENSIONS_DIR/lib/plain\"");
        assert!(!shell_accepts(&home, &bin, &setup, "open"), "{name}");
    }
    // This one lists the directories to check, so it must not stay empty.
    chmod(&home.join("ext/lib"), 0o775);
    assert!(!shell_accepts(&home, &bin, "readonly components=", "plain"));
}

/// The types of all directories are read before one `stat` answers for their
/// owners and modes. A directory that becomes a link in between must not pass,
/// also where a link has a mode that looks private.
#[test]
fn shell_refuses_a_directory_swapped_for_a_link_during_the_check() {
    let fixture = TempDir::new_exec("trust-shell-swap").unwrap();
    let home = overlay_home(&fixture);
    let bin = dir(fixture.path(), "bin", 0o700);
    let swap = "_dot_stat() {\n\
                [[ -L $DOT_EXTENSIONS_DIR/lib ]] || {\n\
                mv \"$DOT_EXTENSIONS_DIR/lib\" \"$HOME/moved\"\n\
                ln -s \"$HOME/moved\" \"$DOT_EXTENSIONS_DIR/lib\"; }\n\
                shift 2\n\
                for path; do printf '%s 755 1\\n' \"$EUID\"; done; }";
    assert!(!shell_accepts(&home, &bin, swap, "plain"));
    let steady = "_dot_stat() { shift 2; for path; do printf '%s 755 1\\n' \"$EUID\"; done; }";
    std::fs::remove_file(home.join("ext/lib")).unwrap();
    std::fs::rename(home.join("moved"), home.join("ext/lib")).unwrap();
    assert!(shell_accepts(&home, &bin, steady, "plain"));
}

/// Bash keeps an EUID it inherits, so ownership also asks the kernel.
#[test]
fn shell_ownership_does_not_come_from_the_environment() {
    let fixture = TempDir::new_exec("trust-shell-euid").unwrap();
    let home = overlay_home(&fixture);
    let bin = dir(fixture.path(), "bin", 0o700);
    // The root directory stands for one that somebody else owns.
    if std::fs::metadata("/").unwrap().uid() == euid() {
        return;
    }
    let runtime = Path::new(env!("CARGO_MANIFEST_DIR")).join("lib/dot/public/hook-runtime-v1");
    let output = overlay_shell(
        &home,
        &bin,
        &format!(
            ". '{}/temp.sh'\n\
             _dot_stat() {{ printf '700\\n'; }}\n\
             if _dot_private_dir_validate /; then printf accepted; else printf refused; fi\n",
            runtime.display()
        ),
    );
    assert_eq!(output.stdout, b"refused", "{output:?}");
}

/// The lookup of a link's record must see every record that the parser sees. In
/// a UTF-8 locale a pattern passes over a line with an invalid byte.
#[test]
fn shell_does_not_pass_over_a_record_with_an_invalid_byte() {
    let fixture = TempDir::new_exec("trust-shell-bytes").unwrap();
    let home = overlay_home(&fixture);
    let bin = dir(fixture.path(), "bin", 0o700);
    let target = "../../.dotfiles-web/home/ext/lib/linked";
    let mut manifest = b"ext/lib/linked\t\xc3\t".to_vec();
    manifest.extend_from_slice(format!("{target}\next/lib/linked\tweb\t{target}\n").as_bytes());
    file(&home, "manifest", &manifest, 0o600);
    for locale in ["C", "C.UTF-8", "en_US.UTF-8"] {
        let setup = format!("LC_ALL={locale} 2>/dev/null");
        assert!(!shell_accepts(&home, &bin, &setup, "linked"), "{locale}");
    }
    file(
        &home,
        "manifest",
        format!("ext/lib/linked\tweb\t{target}\n").as_bytes(),
        0o600,
    );
    assert!(shell_accepts(&home, &bin, "", "linked"));
}

/// An inherited OSTYPE must not choose the other `stat`.
#[test]
#[cfg(target_os = "linux")]
fn shell_ignores_an_ostype_that_does_not_fit_the_machine() {
    let fixture = TempDir::new_exec("trust-shell-ostype").unwrap();
    let home = overlay_home(&fixture);
    let bin = dir(fixture.path(), "bin", 0o700);
    assert!(shell_accepts(&home, &bin, "OSTYPE=darwin23", "plain"));
    assert!(shell_accepts(&home, &bin, "set -u; unset OSTYPE", "plain"));
}

/// Loading the checks without their helper fails instead of leaving checks that
/// cannot run.
#[test]
fn shell_checks_do_not_load_without_the_metadata_helper() {
    let fixture = TempDir::new_exec("trust-shell-alone").unwrap();
    let runtime = Path::new(env!("CARGO_MANIFEST_DIR")).join("lib/dot/public/hook-runtime-v1");
    let copy = fixture.path().join("extension-trust.sh");
    std::fs::copy(runtime.join("extension-trust.sh"), &copy).unwrap();
    let output = Command::new(dot_test_support::bash())
        .args(["--noprofile", "--norc", "-c"])
        .arg(format!(
            "if . '{}' 2>/dev/null; then echo loaded; else echo failed; fi",
            copy.display()
        ))
        .output()
        .unwrap();
    assert_eq!(output.stdout, b"failed\n");
}
