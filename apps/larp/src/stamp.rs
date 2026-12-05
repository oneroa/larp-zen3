//! What this program was built from.
//!
//! `build.rs` records the commit that was checked out, with `-dirty` after
//! it when the source differed from that commit, or `unknown` when it was
//! not built in a git checkout. `run` prints it first, so that a log says
//! which build made it, and `--version` shows it.
//!
//! The stamp is also in the file as one string, `larp-build-stamp:` then
//! the stamp then `;`. `launch-linux.sh` reads it from there, without
//! starting the program, to say when `larp.exe` is not the build of the
//! checkout beside it. Nothing in the program reads that string, so
//! `build.rs` tells the linker to keep it.

const MARKED: &str = concat!("larp-build-stamp:", env!("LARP_BUILD_STAMP"), ";");

const fn bytes<const N: usize>(text: &str) -> [u8; N] {
    let mut out = [0; N];
    let mut i = 0;
    while i < N {
        out[i] = text.as_bytes()[i];
        i += 1;
    }
    out
}

/// [`MARKED`], the bytes themselves and not a pointer to them.
#[unsafe(no_mangle)]
#[used]
pub static LARP_BUILD_STAMP: [u8; MARKED.len()] = bytes(MARKED);

/// The stamp, its commit cut to the seven digits git shows: `14f14a4`,
/// `14f14a4-dirty` or `unknown`.
pub const SHORT: &str = env!("LARP_BUILD");

/// `--version`: the package's version and the stamp.
pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("LARP_BUILD"), ")");

#[cfg(test)]
mod tests {
    use super::*;

    /// The form `launch-linux.sh` looks for, or `unknown`.
    #[test]
    fn the_stamp_is_a_commit_or_unknown() {
        let marked = std::str::from_utf8(&LARP_BUILD_STAMP).unwrap();
        let stamp = marked.strip_prefix("larp-build-stamp:").and_then(|s| s.strip_suffix(';')).unwrap();
        let commit = stamp.strip_suffix("-dirty").unwrap_or(stamp);
        let state = &stamp[commit.len()..];
        if stamp == "unknown" {
            assert_eq!(SHORT, "unknown");
        } else {
            assert!(commit.len() == 40 && commit.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')), "{stamp}");
            assert_eq!(SHORT, format!("{}{state}", &commit[..7]));
        }
    }
}
