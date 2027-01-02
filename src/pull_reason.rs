//! Why a pull failed, in one line.
//!
//! Git explains a failure in several lines meant for a person at a terminal.
//! `update.log`, `update.last-failure`, and `dot doctor` have room for one, and
//! often nobody saw the others: a scheduled update runs without a terminal. So
//! this picks the line that names the cause.

use std::io::Write;

/// How much of the end of Git's text is kept to find the cause in.
const KEPT_BYTES: usize = 64 * 1024;

/// Why one repository could not be pulled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reason {
    /// The cause as one line without credentials, not yet cleaned for a record.
    pub text: String,
    /// The cause in plain words that fit into a stage row, for a problem that
    /// everybody knows.
    pub short: Option<&'static str>,
}

impl Reason {
    /// A cause in Dot's own words.
    pub fn new(text: impl Into<String>) -> Self {
        Reason {
            text: crate::redact::credentials(&text.into()),
            short: None,
        }
    }

    /// The cause that `said`, the output of a failed Git command, names, or
    /// `otherwise` when it says nothing.
    pub fn from_git(said: &str, otherwise: &str) -> Self {
        let reason = Reason::new(cause(said).unwrap_or(otherwise));
        let line = reason.text.as_str();
        if !is_unreachable(line) {
            return reason;
        }
        // Git: `fatal: unable to access 'URL': Could not resolve host: NAME`.
        let (url, detail) = line
            .strip_prefix("fatal: unable to access '")
            .and_then(|rest| rest.split_once("': "))
            .unwrap_or(("", line));
        // Curl names no host when its own time limit ends the attempt.
        let hostless = !detail.contains('.') && !detail.contains("proxy");
        let short = if names_github(detail) || hostless && names_github(authority(url)) {
            "GitHub can't be reached"
        } else {
            "the remote can't be reached"
        };
        Reason {
            text: format!("{short}: {detail}"),
            short: Some(short),
        }
    }
}

/// The line of Git's output that names the cause.
fn cause(said: &str) -> Option<&str> {
    // Progress on a terminal is separated by carriage returns.
    let lines: Vec<&str> = said
        .split(['\n', '\r'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    // Dot stopped this one itself; whatever Git said before is no cause.
    if let Some(stopped) = lines
        .iter()
        .find(|line| line.starts_with("fetch stopped: ") || line.starts_with("clone stopped: "))
    {
        return Some(stopped);
    }
    let named = lines.iter().position(|line| {
        ["fatal: ", "error: ", "CONFLICT "]
            .iter()
            .any(|start| line.starts_with(start))
    });
    match named {
        // With SSH, Git only knows that the connection ended.
        Some(at) if lines[at].starts_with("fatal: Could not read from remote") => {
            transport_cause(&lines[..at])
                .or_else(|| lines[..at].iter().rfind(|line| says_something(line)))
                .or(Some(&lines[at]))
        }
        Some(at) => Some(&lines[at]),
        // Git's own words can be translated.
        None => transport_cause(&lines)
            .or_else(|| lines.iter().find(|line| says_something(line)))
            .or(lines.first()),
    }
    .copied()
}

/// The line in which SSH or the server names the cause. It is not always the
/// last one: SSH through another host ends with what that host's connection
/// said, and some servers frame their error with empty lines.
fn transport_cause<'a, 'b>(lines: &'a [&'b str]) -> Option<&'a &'b str> {
    lines
        .iter()
        // SSH goes on without a shared connection that it cannot use.
        .find(|line| is_unreachable(line) && !line.starts_with("Control socket connect("))
        .or_else(|| lines.iter().find(|line| line.contains("ERROR:")))
}

/// Whether `line` is more than a frame or a warning.
fn says_something(line: &str) -> bool {
    let words = line.strip_prefix("remote:").unwrap_or(line);
    words.contains(char::is_alphanumeric) && !words.to_ascii_lowercase().starts_with("warning:")
}

/// The part of `url` that names the host.
fn authority(url: &str) -> &str {
    let rest = url.split_once("://").map_or("", |(_, rest)| rest);
    rest.split('/').next().unwrap_or_default()
}

/// Whether a word of `detail` is a host of GitHub.
fn names_github(detail: &str) -> bool {
    detail
        .split(|part: char| !(part.is_alphanumeric() || "-_./".contains(part)))
        .any(|host| host == "github.com" || host.ends_with(".github.com"))
}

/// Whether `line` says that there is no way to the remote. These are the words
/// of the C library, curl, and SSH, which Git passes on untranslated.
fn is_unreachable(line: &str) -> bool {
    let line = line.to_ascii_lowercase();
    [
        "could not resolve host",
        "couldn't resolve host",
        "could not resolve proxy",
        "failed to connect to",
        "couldn't connect to server",
        "could not connect to server",
        "connection timed out",
        "connection timeout after",
        "operation timed out",
        "resolving timed out",
        "connection refused",
        "network is unreachable",
        "network unreachable",
        "network is down",
        "no route to host",
        "host is unreachable",
        "host is down",
    ]
    .iter()
    .any(|words| line.contains(words))
}

/// A writer that passes everything on and keeps the end for
/// [`Reason::from_git`].
pub(crate) struct Kept<'a> {
    inner: &'a mut dyn Write,
    text: Vec<u8>,
    cut: bool,
}

impl<'a> Kept<'a> {
    /// Keep what goes to `inner` from now on.
    pub(crate) fn new(inner: &'a mut dyn Write) -> Self {
        Kept {
            inner,
            text: Vec::new(),
            cut: false,
        }
    }

    /// The end of what was written, in whole lines: the rest of an address
    /// that was cut would not show that it holds credentials.
    pub(crate) fn text(&self) -> String {
        let mut text = &self.text[..];
        if self.cut {
            let start = text.iter().position(|byte| *byte == b'\n');
            text = start.map_or(&[], |at| &text[at + 1..]);
        }
        String::from_utf8_lossy(text).into_owned()
    }

    /// Drop all but the last [`KEPT_BYTES`].
    fn trim(&mut self) {
        let excess = self.text.len().saturating_sub(KEPT_BYTES);
        if excess > 0 {
            self.text.drain(..excess);
            self.cut = true;
        }
    }
}

impl Write for Kept<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        // Keep them even if nobody can read the output any more.
        self.text.extend_from_slice(bytes);
        self.trim();
        self.inner.write_all(bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(said: &str) -> String {
        Reason::from_git(said, "git said nothing").text
    }

    #[test]
    fn an_unreachable_remote_is_named_in_plain_words() {
        for (said, expected, short) in [
            (
                "    fatal: unable to access 'https://github.com/o/r/': Could not resolve host: github.com\n",
                "GitHub can't be reached: Could not resolve host: github.com",
                "GitHub can't be reached",
            ),
            (
                "ssh: Could not resolve hostname github.com: nodename nor servname provided, or not known\n\
                 fatal: Could not read from remote repository.\n\n\
                 Please make sure you have the correct access rights\nand the repository exists.\n",
                "GitHub can't be reached: ssh: Could not resolve hostname github.com: nodename nor servname provided, or not known",
                "GitHub can't be reached",
            ),
            (
                "ssh: connect to host git.example.com port 22: Connection refused\r\nfatal: Could not read from remote repository.\r\n",
                "the remote can't be reached: ssh: connect to host git.example.com port 22: Connection refused",
                "the remote can't be reached",
            ),
            (
                "ssh: connect to host ssh.github.com port 443: Connection timed out\nfatal: Could not read from remote repository.\n",
                "GitHub can't be reached: ssh: connect to host ssh.github.com port 443: Connection timed out",
                "GitHub can't be reached",
            ),
            (
                "fatal: unable to access 'https://github.com/o/r/': Resolving timed out after 5000 milliseconds\n",
                "GitHub can't be reached: Resolving timed out after 5000 milliseconds",
                "GitHub can't be reached",
            ),
            (
                "fatal: unable to access 'https://h/github.com/r/': Connection timed out after 5000 milliseconds\n",
                "the remote can't be reached: Connection timed out after 5000 milliseconds",
                "the remote can't be reached",
            ),
            // Only the host counts.
            (
                "fatal: unable to access 'https://git.example.com/mirrors/github.com/r/': Could not resolve host: git.example.com\n",
                "the remote can't be reached: Could not resolve host: git.example.com",
                "the remote can't be reached",
            ),
            (
                "fatal: unable to access 'https://github.com/o/r/': Could not resolve proxy: proxy.example.com\n",
                "the remote can't be reached: Could not resolve proxy: proxy.example.com",
                "the remote can't be reached",
            ),
            // SSH through another host says more after it.
            (
                "ssh: connect to host jump.example.com port 22: Connection refused\n\
                 kex_exchange_identification: Connection closed by remote host\n\
                 Connection closed by UNKNOWN port 65535\n\
                 fatal: Could not read from remote repository.\n",
                "the remote can't be reached: ssh: connect to host jump.example.com port 22: Connection refused",
                "the remote can't be reached",
            ),
        ] {
            let reason = Reason::from_git(said, "");
            assert_eq!(reason.text, expected);
            assert_eq!(reason.short, Some(short));
        }
    }

    #[test]
    fn the_line_with_the_cause_is_picked() {
        for (said, expected) in [
            ("", "git said nothing"),
            ("\n  \n", "git said nothing"),
            // A host answered, so it is not unreachable.
            (
                "git@github.com: Permission denied (publickey).\nfatal: Could not read from remote repository.\n",
                "git@github.com: Permission denied (publickey).",
            ),
            (
                "fatal: Could not read from remote repository.\n",
                "fatal: Could not read from remote repository.",
            ),
            (
                "remote:\nfatal: Could not read from remote repository.\n",
                "fatal: Could not read from remote repository.",
            ),
            // The server frames its error.
            (
                "remote: \nremote: ========================\nremote: \n\
                 remote: ERROR: The project was not found.\nremote: \n\
                 remote: ========================\nremote: \n\
                 fatal: Could not read from remote repository.\n",
                "remote: ERROR: The project was not found.",
            ),
            // SSH went on after the first line, and the host answered.
            (
                "Control socket connect(/run/git@h:22): Connection refused\n\
                 git@h: Permission denied (publickey).\n\
                 fatal: Could not read from remote repository.\n",
                "git@h: Permission denied (publickey).",
            ),
            // A greeting comes before the cause.
            (
                "*** Authorized use only ***\ngit@h: Permission denied (publickey).\n\
                 fatal: Could not read from remote repository.\n",
                "git@h: Permission denied (publickey).",
            ),
            (
                "Warning: Permanently added 'h' to the list of known hosts.\n\
                 Host key verification failed.\n\
                 Schwerwiegend: Konnte nicht vom Remote-Repository lesen.\n",
                "Host key verification failed.",
            ),
            (
                "Receiving objects:  50% (1/2)\rReceiving objects: 100% (2/2)\rfatal: early EOF\r\n",
                "fatal: early EOF",
            ),
            (
                "Auto-merging a\nCONFLICT (content): Merge conflict in a\nerror: could not apply 1234567... change\n",
                "CONFLICT (content): Merge conflict in a",
            ),
            (
                "warning: something else\nerror: cannot lock ref 'refs/remotes/origin/main'\n",
                "error: cannot lock ref 'refs/remotes/origin/main'",
            ),
            (
                "Schwerwiegend: Repository nicht gefunden\nzweite Zeile\n",
                "Schwerwiegend: Repository nicht gefunden",
            ),
            (
                "error: early words\nfetch stopped: nothing arrived for 10 minutes\n",
                "fetch stopped: nothing arrived for 10 minutes",
            ),
            (
                "error: early words\nclone stopped: nothing arrived for 10 minutes\n",
                "clone stopped: nothing arrived for 10 minutes",
            ),
        ] {
            assert_eq!(text(said), expected);
            assert_eq!(Reason::from_git(said, "").short, None, "{said}");
        }
    }

    #[test]
    fn kept_text_is_bounded_and_survives_a_closed_output() {
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut closed = Closed;
        let mut kept = Kept::new(&mut closed);
        assert!(kept.write_all(b"fatal: the cause\n").is_err());
        assert_eq!(text(&kept.text()), "fatal: the cause");

        let mut out = Vec::new();
        let mut kept = Kept::new(&mut out);
        let long = b"a line of a greeting\n".repeat(KEPT_BYTES / 10);
        kept.write_all(&long).unwrap();
        kept.write_all(b"fatal: the cause\n").unwrap();
        assert!(kept.text().len() <= KEPT_BYTES);
        assert_eq!(text(&kept.text()), "fatal: the cause");
        assert_eq!(out.len(), long.len() + 17);
    }

    #[test]
    fn a_cut_line_is_dropped_because_its_credentials_would_not_be_seen() {
        let line = "fatal: unable to access 'https://user:made-up@host/r/': 403";
        // Cut inside the address, once with nothing after it.
        for after in ["", "\nlast line"] {
            let mut out = Vec::new();
            let mut kept = Kept::new(&mut out);
            let fill = KEPT_BYTES - "user:made-up@host/r/': 403".len() - after.len();
            write!(kept, "{line}{after}{}", " ".repeat(fill)).unwrap();
            let kept = kept.text();
            assert!(!kept.contains("made-up"), "{}", kept.trim());
        }
    }

    #[test]
    fn a_reason_holds_no_credentials() {
        let said = "fatal: could not read Password for 'https://made-up@host.example': terminal prompts disabled";
        assert_eq!(
            text(said),
            "fatal: could not read Password for 'https://***@host.example': terminal prompts disabled"
        );
        assert_eq!(
            text("fatal: unable to access 'https://made-up@h/r/': Failed to connect to h port 443"),
            "the remote can't be reached: Failed to connect to h port 443"
        );
        assert_eq!(Reason::new("https://a:b@h/r").text, "https://***@h/r");
    }

    #[test]
    fn every_system_s_words_for_no_way_are_known() {
        for words in [
            "Connection timed out",
            "Operation timed out",
            "Connection refused",
            "Network is unreachable",
            "Network unreachable",
            "Network is down",
            "No route to host",
            "Host is unreachable",
            "Host is down",
        ] {
            let said = format!(
                "ssh: connect to host h port 22: {words}\nfatal: Could not read from remote repository.\n"
            );
            let short = Reason::from_git(&said, "").short;
            assert_eq!(short, Some("the remote can't be reached"), "{words}");
        }
        for words in [
            "Could not resolve host: h",
            "Failed to connect to h port 443 after 5 ms: Couldn't connect to server",
            "Resolving timed out after 5000 milliseconds",
            "Connection timeout after 5000 ms",
        ] {
            let said = format!("fatal: unable to access 'https://h/r/': {words}\n");
            let short = Reason::from_git(&said, "").short;
            assert_eq!(short, Some("the remote can't be reached"), "{words}");
        }
    }
}
