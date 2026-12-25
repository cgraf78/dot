//! `tests/cargo-part` splits `cargo test` into two parts for CI. Together they
//! must be the whole of it: a target that is in neither part never runs there,
//! and nothing else would notice.
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use dot_test_support::publish_fixture_script;

const PARTS: [&str; 2] = ["git-heavy", "rest"];

fn cargo_part(cargo: &Path, arguments: &[&str]) -> Output {
    Command::new("bash")
        .arg("tests/cargo-part")
        .args(arguments)
        .env("CARGO", cargo)
        .output()
        .expect("start tests/cargo-part")
}

/// A stand-in for Cargo that writes down how it is started and runs no test.
/// `metadata` is the shell command that answers `cargo metadata`. A test run
/// fails when one of its arguments is `failing`.
struct Stub {
    directory: PathBuf,
}

impl Stub {
    fn new(name: &str, metadata: &str, failing: &str) -> Self {
        let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("cargo-part-{}-{name}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let stub = Self { directory };
        let body = format!(
            "here=${{0%/*}}\nif [ \"$1\" = metadata ]; then\n  {metadata}\n  exit\nfi\n\
             printf '%s\\n' \"$*\" >>\"$here/log\"\n\
             for argument; do [ \"$argument\" != '{failing}' ] || exit 7; done\n"
        );
        publish_fixture_script(&stub.cargo(), &body).unwrap();
        stub
    }

    /// Reports these targets, each a kind and a name.
    fn reporting(name: &str, targets: &[(&str, &str)], failing: &str) -> Self {
        let stub = Self::new(name, "cat \"$here/metadata\"", failing);
        let targets: Vec<_> = targets
            .iter()
            .map(|(kind, name)| {
                let test = *kind != "example";
                let doctest = *kind == "lib";
                format!(
                    r#"{{"kind":["{kind}"],"name":"{name}","test":{test},"doctest":{doctest}}}"#
                )
            })
            .collect();
        let targets = targets.join(",");
        let metadata = format!(r#"{{"packages":[{{"name":"dot","targets":[{targets}]}}]}}"#);
        fs::write(stub.directory.join("metadata"), metadata).unwrap();
        stub
    }

    fn cargo(&self) -> PathBuf {
        self.directory.join("cargo")
    }

    /// The arguments of every test run so far, one run per line.
    fn runs(&self) -> String {
        fs::read_to_string(self.directory.join("log")).unwrap_or_default()
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

#[test]
fn the_parts_start_every_target_exactly_once() {
    // From the files, not from Cargo: what the script reads must not be its
    // own proof.
    let mut expected = vec!["--bin dot".to_owned(), "--doc".into(), "--lib".into()];
    for entry in fs::read_dir("tests").unwrap() {
        let path = entry.unwrap().path();
        let file = path.extension().is_some_and(|extension| extension == "rs");
        if file || path.join("main.rs").is_file() {
            let name = path.file_stem().unwrap().to_str().unwrap();
            expected.push(format!("--test {name}"));
        }
    }
    assert!(expected.contains(&"--test cargo_part".to_owned()));

    // The real package, but only written down: these are the arguments that a
    // real run gets.
    let real = std::env::var("CARGO").expect("cargo sets CARGO");
    let stub = Stub::new("real", &format!("'{real}' \"$@\""), "none");
    for part in PARTS {
        let output = cargo_part(&stub.cargo(), &[part]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{part}: {stderr}");
    }
    let mut started = Vec::new();
    for run in stub.runs().lines() {
        let targets = run.strip_prefix("test --locked ").expect("a test run");
        for target in targets.replace(" --", "\n--").lines() {
            started.push(target.to_owned());
        }
    }
    started.sort();
    expected.sort();
    assert_eq!(started, expected);
}

const NAMED: [(&str, &str); 5] = [
    ("lib", "dot"),
    ("bin", "dot"),
    ("test", "cli"),
    ("test", "repos_pull_overlay"),
    ("test", "update_run"),
];

fn with(extra: (&'static str, &'static str)) -> Vec<(&'static str, &'static str)> {
    let mut all = NAMED.to_vec();
    all.push(extra);
    all
}

#[test]
fn each_part_starts_its_own_targets_and_the_doc_tests_come_last() {
    let targets = with(("test", "a_new_file"));
    let stub = Stub::reporting("heavy", &targets, "none");
    assert!(cargo_part(&stub.cargo(), &["git-heavy"]).status.success());
    assert_eq!(
        stub.runs(),
        "test --locked --test cli --test repos_pull_overlay --test update_run\n"
    );

    // A file that nobody named anywhere runs.
    let stub = Stub::reporting("rest", &targets, "none");
    assert!(cargo_part(&stub.cargo(), &["rest"]).status.success());
    assert_eq!(
        stub.runs(),
        "test --locked --lib --bin dot --test a_new_file\ntest --locked --doc\n"
    );
}

#[test]
fn a_failed_test_run_fails_its_part() {
    for (name, part, failing) in [
        ("fails-heavy", "git-heavy", "cli"),
        ("fails-rest", "rest", "--lib"),
        ("fails-doc", "rest", "--doc"),
    ] {
        let stub = Stub::reporting(name, &NAMED, failing);
        let output = cargo_part(&stub.cargo(), &[part]);
        assert_eq!(output.status.code(), Some(7), "{name}");
    }
}

#[test]
fn what_no_part_can_run_is_an_error() {
    let no_cli: Vec<_> = NAMED
        .into_iter()
        .filter(|(_, name)| *name != "cli")
        .collect();
    let example = "no part runs targets of kind example";
    for (name, targets, message) in [
        ("kind", with(("example", "sample")), example),
        ("stale", no_cli, "is not a test of this package"),
        ("empty", Vec::new(), "cargo reports no targets"),
    ] {
        let stub = Stub::reporting(name, &targets, "none");
        for part in PARTS {
            let output = cargo_part(&stub.cargo(), &[part]);
            assert_eq!(output.status.code(), Some(2), "{name} {part}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains(message), "{name} {part}: {stderr}");
        }
        assert_eq!(stub.runs(), "", "{name}: tests started");
    }
}

#[test]
fn an_unknown_part_is_an_error() {
    let stub = Stub::reporting("unknown", &NAMED, "none");
    for arguments in [&["everything"][..], &[], &["rest", "git-heavy"]] {
        let output = cargo_part(&stub.cargo(), arguments);
        assert_eq!(output.status.code(), Some(2), "{arguments:?}");
    }
    assert_eq!(stub.runs(), "");
}
