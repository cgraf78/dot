//! Content digests: SHA-256 for pinned installers, and Git blob IDs.
//!
//! Both are computed in this process. A blob ID is a pure function of the
//! bytes, but `git hash-object` costs a supervised process per call. Creating a
//! client needs about twelve per tracked file, which on macOS was most of the
//! time `dot init` took.
//!
//! These digests answer "is this still the content we recorded?" and name
//! journal entries. They are not a defence against crafted SHA-1 collisions:
//! Git's collision check runs when objects enter a repository.

use std::io::Read;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

const BLOCK: usize = 64;

/// Streaming state shared by SHA-1 and SHA-256, which differ only in their
/// state width and block function.
struct Hasher<const WORDS: usize> {
    state: [u32; WORDS],
    compress: fn(&mut [u32; WORDS], &[u8; BLOCK]),
    block: [u8; BLOCK],
    used: usize,
    bytes: u64,
}

fn sha1() -> Hasher<5> {
    Hasher::new(
        [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0],
        compress_sha1,
    )
}

fn sha256() -> Hasher<8> {
    Hasher::new(
        [
            0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
            0x5be0cd19,
        ],
        compress_sha256,
    )
}

impl<const WORDS: usize> Hasher<WORDS> {
    fn new(state: [u32; WORDS], compress: fn(&mut [u32; WORDS], &[u8; BLOCK])) -> Self {
        Self {
            state,
            compress,
            block: [0; BLOCK],
            used: 0,
            bytes: 0,
        }
    }

    fn update(&mut self, mut input: &[u8]) {
        self.bytes = self.bytes.wrapping_add(input.len() as u64);
        if self.used != 0 {
            let count = (BLOCK - self.used).min(input.len());
            self.block[self.used..self.used + count].copy_from_slice(&input[..count]);
            self.used += count;
            input = &input[count..];
            if self.used == BLOCK {
                (self.compress)(&mut self.state, &self.block);
                self.used = 0;
            }
        }
        while let Some((block, rest)) = input.split_first_chunk::<BLOCK>() {
            (self.compress)(&mut self.state, block);
            input = rest;
        }
        // Invariant: the partial-fill branch above compressed whenever `used`
        // reached a full block, and the loop consumed every other full block,
        // so `used + len` is strictly below one block here. The tail appends at
        // the buffered offset, preserving bytes from earlier `update` calls.
        let used = self.used;
        self.block[used..used + input.len()].copy_from_slice(input);
        self.used = used + input.len();
    }

    /// Finish and return the digest in lowercase hex.
    fn finish(mut self) -> String {
        let bits = self.bytes.wrapping_mul(8);
        self.block[self.used] = 0x80;
        self.used += 1;
        if self.used > BLOCK - 8 {
            self.block[self.used..].fill(0);
            (self.compress)(&mut self.state, &self.block);
            self.used = 0;
        }
        self.block[self.used..BLOCK - 8].fill(0);
        self.block[BLOCK - 8..].copy_from_slice(&bits.to_be_bytes());
        (self.compress)(&mut self.state, &self.block);
        self.state
            .iter()
            .map(|word| format!("{word:08x}"))
            .collect()
    }
}

/// Load a block's sixteen big-endian words into the front of a schedule.
fn load_words<const ROUNDS: usize>(block: &[u8; BLOCK]) -> [u32; ROUNDS] {
    let mut words = [0; ROUNDS];
    for (word, chunk) in words.iter_mut().zip(block.chunks_exact(4)) {
        *word = u32::from_be_bytes(chunk.try_into().expect("four-byte word"));
    }
    words
}

fn compress_sha1(state: &mut [u32; 5], block: &[u8; BLOCK]) {
    let mut words = load_words::<80>(block);
    for index in 16..80 {
        words[index] =
            (words[index - 3] ^ words[index - 8] ^ words[index - 14] ^ words[index - 16])
                .rotate_left(1);
    }
    let [mut a, mut b, mut c, mut d, mut e] = *state;
    for (index, word) in words.into_iter().enumerate() {
        let (mix, constant) = match index {
            0..20 => ((b & c) | (!b & d), 0x5a827999),
            20..40 => (b ^ c ^ d, 0x6ed9eba1),
            40..60 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
            _ => (b ^ c ^ d, 0xca62c1d6u32),
        };
        let next = a
            .rotate_left(5)
            .wrapping_add(mix)
            .wrapping_add(e)
            .wrapping_add(constant)
            .wrapping_add(word);
        e = d;
        d = c;
        c = b.rotate_left(30);
        b = a;
        a = next;
    }
    for (slot, value) in state.iter_mut().zip([a, b, c, d, e]) {
        *slot = slot.wrapping_add(value);
    }
}

fn compress_sha256(state: &mut [u32; 8], block: &[u8; BLOCK]) {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut words = load_words::<64>(block);
    for index in 16..64 {
        let s0 = words[index - 15].rotate_right(7)
            ^ words[index - 15].rotate_right(18)
            ^ (words[index - 15] >> 3);
        let s1 = words[index - 2].rotate_right(17)
            ^ words[index - 2].rotate_right(19)
            ^ (words[index - 2] >> 10);
        words[index] = words[index - 16]
            .wrapping_add(s0)
            .wrapping_add(words[index - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for index in 0..64 {
        let sum1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let choice = (e & f) ^ (!e & g);
        let first = h
            .wrapping_add(sum1)
            .wrapping_add(choice)
            .wrapping_add(K[index])
            .wrapping_add(words[index]);
        let sum0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let majority = (a & b) ^ (a & c) ^ (b & c);
        let second = sum0.wrapping_add(majority);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(first);
        d = c;
        c = b;
        b = a;
        a = first.wrapping_add(second);
    }
    for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
        *slot = slot.wrapping_add(value);
    }
}

/// Hash everything `reader` yields after `prefix`, and count it.
fn digest<const WORDS: usize>(
    mut hasher: Hasher<WORDS>,
    prefix: &[u8],
    reader: &mut dyn Read,
) -> std::io::Result<(String, u64)> {
    hasher.update(prefix);
    let mut buffer = [0u8; 64 * 1024];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => hasher.update(&buffer[..count]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    let read = hasher.bytes - prefix.len() as u64;
    Ok((hasher.finish(), read))
}

/// A file reader that fails once the process has accepted a signal, so that
/// Ctrl-C does not wait for the end of a very large file.
struct Cancellable<R> {
    inner: R,
    check: fn() -> Result<(), crate::cancellation::Interrupted>,
}

impl<R> Cancellable<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            check: crate::cancellation::check,
        }
    }
}

impl<R: Read> Read for Cancellable<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        // Not `ErrorKind::Interrupted`: readers retry that one.
        (self.check)().map_err(|_| std::io::Error::other("operation interrupted"))?;
        self.inner.read(buffer)
    }
}

/// The lowercase SHA-256 digest of the file at `path`.
pub(crate) fn sha256_file(path: &Path) -> std::io::Result<String> {
    // No signal check: an installer is small, and the caller reports every
    // failure here as a wrong digest.
    let mut file = std::fs::File::open(path)?;
    digest(sha256(), b"", &mut file).map(|(hex, _)| hex)
}

/// The hash function that names a repository's objects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectFormat {
    /// Git's default, also used for every name Dot derives itself.
    Sha1,
    /// `git init --object-format=sha256`.
    Sha256,
}

impl ObjectFormat {
    /// The format that `id` was written in, or `None` when it is not a whole
    /// lowercase object ID.
    pub fn of(id: &str) -> Option<Self> {
        if !id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return None;
        }
        match id.len() {
            40 => Some(Self::Sha1),
            64 => Some(Self::Sha256),
            _ => None,
        }
    }

    /// The blob ID of `content`: `git hash-object --no-filters --stdin`.
    pub fn blob_id(self, content: &[u8]) -> String {
        let mut reader = content;
        self.stream(content.len() as u64, &mut reader)
            .expect("reading memory cannot fail")
            .0
    }

    /// The blob ID of the regular file at `path`, following a final symlink:
    /// `git hash-object --no-filters -- PATH`.
    pub fn file_blob_id(self, path: &Path) -> std::io::Result<String> {
        // Without O_NONBLOCK a FIFO that replaced the file after the caller's
        // own check would block this open for ever.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(std::io::Error::other("not a regular file"));
        }
        let (id, read) = self.stream(metadata.len(), &mut Cancellable::new(file))?;
        // The length is part of the ID, so a file that changed size while it
        // was read has no meaningful one.
        if read != metadata.len() {
            return Err(std::io::Error::other("file changed while it was read"));
        }
        Ok(id)
    }

    fn stream(self, length: u64, reader: &mut dyn Read) -> std::io::Result<(String, u64)> {
        let header = format!("blob {length}\0");
        match self {
            Self::Sha1 => digest(sha1(), header.as_bytes(), reader),
            Self::Sha256 => digest(sha256(), header.as_bytes(), reader),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dot_test_support::TempDir;

    fn hex<const WORDS: usize>(mut hasher: Hasher<WORDS>, feeds: &[&[u8]]) -> String {
        for feed in feeds {
            hasher.update(feed);
        }
        hasher.finish()
    }

    fn pattern(length: usize) -> Vec<u8> {
        (0..length).map(|index| (index % 251) as u8).collect()
    }

    #[test]
    fn update_accumulates_across_split_feeds() {
        // The streaming contract must hold for multi-call feeds, not just
        // single-shot ones: a buggy tail once overwrote the buffered prefix.
        assert_eq!(
            hex(sha256(), &[b"hello sh", b"deps\n"]),
            "f990fdf034b96b1ce03e80928a7a7bd50889fe3a22c3c8da6011b61396e7ea80"
        );
        assert_eq!(
            hex(sha1(), &[b"hello sh", b"deps\n"]),
            hex(sha1(), &[b"hello shdeps\n"])
        );
    }

    #[test]
    fn digests_match_published_vectors() {
        // FIPS 180-2 examples.
        let long: &[u8] = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        assert_eq!(
            hex(sha1(), &[b"abc"]),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hex(sha1(), &[long]),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        assert_eq!(
            hex(sha256(), &[long]),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn sha256_matches_a_byte_at_a_time_mib_vector() {
        // 1 MiB of `i % 251` fed one byte per `update` call, digest from
        // `hashlib.sha256` (independent oracle, not this implementation).
        let content = pattern(1024 * 1024);
        let feeds: Vec<&[u8]> = content.chunks(1).collect();
        assert_eq!(
            hex(sha256(), &feeds),
            "631b84027d6b9e52b539c4e8373622d23032dfadc64d60af87339c9037e4f769"
        );
    }

    #[test]
    fn blob_ids_have_literal_git_values() {
        for (format, content, id) in [
            (
                ObjectFormat::Sha1,
                "",
                "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391",
            ),
            (
                ObjectFormat::Sha1,
                "alpha",
                "7e74e68b2a782a3aead46d987a63ca1c91091c13",
            ),
            (
                ObjectFormat::Sha256,
                "",
                "473a0f4c3be8a93681a267e3b1e9a7dcda1185436fe141f7749120a303721813",
            ),
            (
                ObjectFormat::Sha256,
                "alpha",
                "a127e6ce46f35284822de1324a3ed0d3430cb75e4417061c719749a26d59a364",
            ),
        ] {
            assert_eq!(
                format.blob_id(content.as_bytes()),
                id,
                "{format:?} {content:?}"
            );
        }
    }

    #[test]
    fn blob_ids_match_git_at_every_padding_boundary() {
        let dir = TempDir::new("digest-git").expect("scratch");
        // The header is 7 to 10 bytes here, so these lengths put the end of the
        // message on both sides of the padding limit and of a whole block. The
        // last one needs more than one read buffer.
        let mut paths = Vec::new();
        for length in (0..=130).chain([64 * 1024 + 7]) {
            let path = dir.path().join(length.to_string());
            std::fs::write(&path, pattern(length)).expect("content");
            paths.push(path);
        }
        for (format, name) in [
            (ObjectFormat::Sha1, "sha1"),
            (ObjectFormat::Sha256, "sha256"),
        ] {
            let repository = dir.path().join(format!("{name}.git"));
            let status = dot_test_support::git()
                .args(["init", "-q", "--bare", "--object-format", name])
                .arg(&repository)
                .status()
                .expect("git init fixture");
            assert!(status.success());
            let output = dot_test_support::git()
                .arg("--git-dir")
                .arg(&repository)
                .args(["hash-object", "--no-filters", "--"])
                .args(&paths)
                .output()
                .expect("git hash-object");
            assert!(output.status.success());
            let expected = String::from_utf8(output.stdout).expect("ids");
            assert_eq!(expected.lines().count(), paths.len());
            for (path, id) in paths.iter().zip(expected.lines()) {
                assert_eq!(format.file_blob_id(path).expect("file"), id, "{path:?}");
                let content = std::fs::read(path).expect("content");
                assert_eq!(format.blob_id(&content), id, "{path:?}");
                assert_eq!(ObjectFormat::of(id), Some(format));
            }
        }
    }

    #[test]
    fn file_blob_id_follows_a_link_to_a_file() {
        let dir = TempDir::new("digest-link").expect("scratch");
        let (file, link) = (dir.path().join("file"), dir.path().join("link"));
        std::fs::write(&file, b"content").expect("file");
        std::os::unix::fs::symlink(&file, &link).expect("link");
        assert_eq!(
            ObjectFormat::Sha1.file_blob_id(&link).expect("link"),
            ObjectFormat::Sha1.blob_id(b"content")
        );
    }

    #[test]
    fn file_blob_id_refuses_what_is_not_a_regular_file() {
        let dir = TempDir::new("digest-special").expect("scratch");
        let fifo = dir.path().join("fifo");
        let name = std::ffi::CString::new(fifo.to_str().expect("path")).expect("path");
        // SAFETY: `name` is a live NUL-terminated string.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        // A FIFO with no writer must be refused, not waited for.
        assert!(ObjectFormat::Sha1.file_blob_id(&fifo).is_err());
        assert!(ObjectFormat::Sha1.file_blob_id(dir.path()).is_err());
        assert!(
            ObjectFormat::Sha1
                .file_blob_id(&dir.path().join("missing"))
                .is_err()
        );
    }

    #[test]
    fn a_signal_stops_reading_before_the_next_buffer() {
        thread_local! {
            static READS_LEFT: std::cell::Cell<u32> = const { std::cell::Cell::new(2) };
        }
        let mut reader = Cancellable {
            // Endless, so only the refusal can end the digest.
            inner: std::io::repeat(b'x'),
            check: || {
                READS_LEFT.with(|left| match left.get() {
                    0 => Err(crate::cancellation::Interrupted::for_test(libc::SIGTERM)),
                    count => {
                        left.set(count - 1);
                        Ok(())
                    }
                })
            },
        };
        let error = digest(sha1(), b"", &mut reader).expect_err("interrupted");
        assert_eq!(error.to_string(), "operation interrupted");
    }

    /// `/proc` files report no length but yield bytes, which is what a file
    /// that grows while it is read looks like.
    #[cfg(target_os = "linux")]
    #[test]
    fn file_blob_id_refuses_a_file_whose_size_changed() {
        let error = ObjectFormat::Sha1
            .file_blob_id(Path::new("/proc/self/status"))
            .expect_err("size mismatch");
        assert_eq!(error.to_string(), "file changed while it was read");
    }

    #[test]
    fn only_whole_lowercase_ids_name_a_format() {
        for id in [
            "",
            "e69de29",
            "E69DE29BB2D1D6434B8B29AE775AD8C2E48C5391",
            "g69de29bb2d1d6434b8b29ae775ad8c2e48c5391",
            "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391\n",
        ] {
            assert_eq!(ObjectFormat::of(id), None, "{id:?}");
        }
    }
}
