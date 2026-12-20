// SPDX-License-Identifier: MIT OR Apache-2.0
//
// A guest's compiled code, kept in a directory the program names so that
// the next program to run the guest loads it instead of compiling it again.
// Adapted from crates/almide-rt-core/src/wasmhost_code_core.rs of
// almide/almide at 678184cf97 (#5198). `include!`d into wasmhost_engine.rs,
// whose imports and types it shares.
//
// A file's name is the guest's kind (module or component), the SHA-256 of
// its bytes, and the first eight bytes of the SHA-256 of wasmtime's
// compatibility hash for the engine (its version, every setting that
// changes the code, and the machine), so another engine finds another file:
// `component-<sha256>-<engine>.cwasm`, the name Nautra's compiled.rs gives.
//
// What is loaded is native code and runs as it is, so whoever can write the
// file runs code as this user. A file is loaded only when it and its
// directory are this user's, neither is a symbolic link, neither can be
// written by the group or by others, it ends with the sum of what is before
// it (written with it, checked before it is loaded), and wasmtime takes it as
// made by this version of itself for this engine. Anything else is passed
// over: the guest is compiled, and the file replaced by one of this user's
// own. A file is written whole under a name of its own (this process, this
// moment, a count) and renamed into place, so a program that starts at the
// same time never loads half of one; two that compile together each write
// their own and the last rename stands. Not being able to keep one is no
// error: the run goes on, and the next compiles again.
//
// On a system without Unix owners and modes the first two cannot be told,
// and nothing is kept.

#[cfg(not(unix))]
mod kept {
    use super::{Code, Engine, Keep};

    pub struct Place(std::convert::Infallible);

    pub fn user() -> u32 {
        0
    }

    pub fn place(_: &Keep, _: &Engine, _: bool, _: &str, _: u32) -> Option<Place> {
        None
    }

    impl Place {
        pub fn load(&self, _: &Engine) -> Option<Code> {
            match self.0 {}
        }

        pub fn store(&self, _: &Code) {
            match self.0 {}
        }
    }
}

#[cfg(unix)]
mod kept {
    use std::fs::{self, File, Metadata, OpenOptions, Permissions};
    use std::hash::{Hash, Hasher};
    use std::io::{self, Read, Write};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{Code, Engine, Keep};

    /// Where one guest's code for one engine is kept: a name in a directory
    /// that is this user's alone to write.
    pub struct Place {
        file: PathBuf,
        component: bool,
        readonly: bool,
        user: u32,
    }

    /// A file that passed every check but wasmtime's own. Only
    /// [`Place::checked`] makes one.
    pub struct Checked<'a> {
        file: &'a Path,
        component: bool,
    }

    impl Checked<'_> {
        pub fn file(&self) -> &Path {
            self.file
        }

        pub fn component(&self) -> bool {
            self.component
        }
    }

    /// The user this process acts as.
    pub fn user() -> u32 {
        rustix::process::geteuid().as_raw()
    }

    /// Whether an entry is `user`'s, is not a link, and can be written by
    /// nobody else. `entry` is the entry's own metadata, no link followed.
    pub fn is_own(entry: &Metadata, user: u32) -> bool {
        !entry.file_type().is_symlink() && entry.uid() == user && entry.mode() & 0o022 == 0
    }

    /// `dir` when it is `user`'s alone to write. A directory just made under
    /// a umask that leaves the group in (002, a Linux default) is still
    /// empty: it is made 0700 first, and used if it was empty after that too,
    /// when nobody else could have put anything there.
    fn own_dir(keep: &Keep, user: u32) -> Option<PathBuf> {
        let dir = PathBuf::from(&keep.dir);
        let entry = fs::symlink_metadata(&dir).ok()?;
        if entry.is_dir() && !is_own(&entry, user) && entry.uid() == user && !keep.readonly {
            let empty = || fs::read_dir(&dir).is_ok_and(|mut entries| entries.next().is_none());
            if !empty() {
                return None;
            }
            fs::set_permissions(&dir, Permissions::from_mode(0o700)).ok()?;
            if !empty() {
                let _ = fs::set_permissions(&dir, entry.permissions());
                return None;
            }
        }
        let entry = fs::symlink_metadata(&dir).ok()?;
        (entry.is_dir() && is_own(&entry, user)).then_some(dir)
    }

    /// Whether `digest` is a SHA-256 as src/mod.almd writes one: 64
    /// lowercase hex digits, and so a name that holds nothing else.
    fn is_digest(digest: &str) -> bool {
        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }

    /// The place of the guest whose bytes have `digest`, compiled for
    /// `engine`, in `keep`; none when the directory is not this user's alone.
    pub fn place(keep: &Keep, engine: &Engine, component: bool, digest: &str, user: u32) -> Option<Place> {
        if !is_digest(digest) {
            return None;
        }
        let dir = own_dir(keep, user)?;
        let mut made_for = Feed(ring::digest::Context::new(&ring::digest::SHA256));
        engine.precompile_compatibility_hash().hash(&mut made_for);
        let kind = if component { "component" } else { "module" };
        let name = format!("{kind}-{digest}-{}.cwasm", hex(&made_for.0.finish().as_ref()[..8]));
        Some(Place { file: dir.join(name), component, readonly: keep.readonly, user })
    }

    impl Place {
        fn checked(&self) -> Option<Checked<'_>> {
            let entry = fs::symlink_metadata(&self.file).ok()?;
            if !entry.is_file() || !is_own(&entry, self.user) {
                return None;
            }
            undamaged(&self.file).ok()?.then_some(Checked { file: &self.file, component: self.component })
        }

        pub fn load(&self, engine: &Engine) -> Option<Code> {
            super::kept_load::load(engine, &self.checked()?).ok()
        }

        pub fn store(&self, code: &Code) {
            if !self.readonly {
                let _ = self.write(code);
            }
        }

        fn write(&self, code: &Code) -> io::Result<()> {
            let made = match code {
                Code::Module(module) => module.serialize(),
                Code::Component(component) => component.serialize(),
            }
            .map_err(io::Error::other)?;
            let mut sum = Sum::default();
            sum.add(&made);
            let (scratch, mut file) = tempfile_beside(&self.file)?;
            let written = file
                .write_all(&made)
                .and_then(|()| file.write_all(&sum.end().to_le_bytes()))
                .and_then(|()| file.sync_all())
                .and_then(|()| fs::rename(&scratch, &self.file));
            if written.is_err() {
                let _ = fs::remove_file(&scratch);
            }
            written
        }
    }

    /// A new 0600 file in the same directory, no link followed, under a name
    /// of this process, this moment and a count, so no two writers share one.
    fn tempfile_beside(file: &Path) -> io::Result<(PathBuf, File)> {
        static COUNT: AtomicU64 = AtomicU64::new(0);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_nanos());
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let path = file.with_extension(format!("{}-{now}-{count}.part", std::process::id()));
        // create_new: O_EXCL, which no link passes, dangling or not.
        let file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
        Ok((path, file))
    }

    /// Whether a file ends with the sum of what is before it. wasmtime reads
    /// the headers of what it loads, not the code; this finds the code a
    /// failing disk or a full one changed, or a write cut short. Not a
    /// defence against someone who writes the file: that is what the owner
    /// is for.
    fn undamaged(file: &Path) -> io::Result<bool> {
        // Small enough to come from the heap the process has: a large one
        // is mapped afresh, and each of its pages faulted in as it is read.
        const PIECE: usize = 64 << 10;
        let mut file = File::open(file)?;
        let Some(length) = file.metadata()?.len().checked_sub(8) else { return Ok(false) };
        let mut made = (&mut file).take(length);
        let (mut sum, mut piece) = (Sum::default(), vec![0; PIECE]);
        loop {
            // Whole pieces but for the last: `add` pads what is short.
            let mut filled = 0;
            while filled < PIECE {
                match made.read(&mut piece[filled..])? {
                    0 => break,
                    n => filled += n,
                }
            }
            sum.add(&piece[..filled]);
            if filled < PIECE {
                break;
            }
        }
        let mut end = [0; 8];
        file.read_exact(&mut end)?;
        Ok(u64::from_le_bytes(end) == sum.end())
    }

    /// A 64-bit sum of some bytes, read as fast as memory is: four words at a
    /// time, each step of which is undone by no other value of its word, so a
    /// change within one word always changes the sum.
    #[derive(Default)]
    pub struct Sum {
        lanes: [u64; 4],
        length: u64,
    }

    impl Sum {
        /// Adds `bytes`. Only the last piece may be no multiple of 32: its
        /// last block is padded with zeros.
        pub fn add(&mut self, bytes: &[u8]) {
            self.length += bytes.len() as u64;
            let (blocks, rest) = bytes.as_chunks::<32>();
            for block in blocks {
                self.block(block);
            }
            if !rest.is_empty() {
                let mut padded = [0; 32];
                padded[..rest.len()].copy_from_slice(rest);
                self.block(&padded);
            }
        }

        /// One block: each lane takes its word, read little-endian.
        fn block(&mut self, block: &[u8; 32]) {
            let (words, _) = block.as_chunks::<8>();
            for (lane, word) in self.lanes.iter_mut().zip(words) {
                *lane = mix(*lane, u64::from_le_bytes(*word));
            }
        }

        pub fn end(&self) -> u64 {
            self.lanes.iter().fold(mix(0, self.length), |sum, lane| mix(sum, *lane))
        }
    }

    fn mix(state: u64, word: u64) -> u64 {
        (state ^ word).wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(29).wrapping_add(1)
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// Feeds what a `Hash` writes to a SHA-256.
    struct Feed(ring::digest::Context);

    impl Hasher for Feed {
        fn finish(&self) -> u64 {
            0
        }

        fn write(&mut self, bytes: &[u8]) {
            self.0.update(bytes);
        }
    }
}
