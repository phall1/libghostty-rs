// phux fork: prebuilt archives downloaded from this fork's GitHub Releases.
//
// A vendored build with nothing else configured links a published archive of
// the pinned Ghostty commit instead of running Zig, when one exists for the
// requested flavor: the Cargo target, and the optimize mode and CPU the
// archives were built with. Anything else builds from source.
//
// Each archive is verified against the SHA-256 recorded here before it is
// unpacked. A mismatch is a hard error rather than a fallback: it means the
// download is not the archive this crate was released against. An
// unreachable server is not: the build falls back to source.
//
// Bumping the pin: land the new GHOSTTY_COMMIT with an empty table, run the
// `prebuilt` workflow, then paste the table from its release notes here.

use std::env;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::GHOSTTY_COMMIT;

/// Base URL of the release downloads. `LIBGHOSTTY_VT_SYS_PREBUILT_URL`
/// replaces it, for mirrors; the archive is fetched from
/// `<base>/<tag>/<asset>` either way.
const PREBUILT_BASE_URL: &str = "https://github.com/phall1/libghostty-rs/releases/download";

/// The build flavor the published archives were built with.
const PREBUILT_OPTIMIZE: &str = "ReleaseFast";
const PREBUILT_CPU: &str = "baseline";

/// `(Rust target, SHA-256 of its archive)` for the exact `GHOSTTY_COMMIT`.
const PREBUILT_ARCHIVES: &[(&str, &str)] = &[
    (
        "aarch64-apple-darwin",
        "1582a9e6b213386efa72eb6e7e1a7c2411fb979d23adba5a6f617907b917a0eb",
    ),
    (
        "aarch64-unknown-linux-gnu",
        "c9425dfc42cb31f5300f1bae4a936da3f8e0af0617a2b92accb4daa854b4884d",
    ),
    (
        "x86_64-apple-darwin",
        "743b8c482e222fcad9b3dd08f94436a225a8f7303d78fe1d374e61b3355c426d",
    ),
    (
        "x86_64-unknown-linux-gnu",
        "7920b004f5e2c0037bcff6772b41f5a01a0bed278b64aa3b8d659c983eb6d67a",
    ),
];

/// Download, verify and unpack the archive for this build into a prefix with
/// `lib/` and `include/`, or `None` when the build should run Zig instead.
pub(crate) fn fetch(target: &str, out_dir: &Path, optimize: &str, cpu: &str) -> Option<PathBuf> {
    println!("cargo:rerun-if-env-changed=LIBGHOSTTY_VT_SYS_FROM_SOURCE");
    println!("cargo:rerun-if-env-changed=LIBGHOSTTY_VT_SYS_PREBUILT_URL");
    println!("cargo:rerun-if-env-changed=CARGO_NET_OFFLINE");

    let from_source = env::var("LIBGHOSTTY_VT_SYS_FROM_SOURCE").is_ok_and(|value| value == "1");
    if from_source || optimize != PREBUILT_OPTIMIZE || cpu != PREBUILT_CPU {
        return None;
    }
    let &(_, sha256) = PREBUILT_ARCHIVES.iter().find(|(name, _)| *name == target)?;
    // Cargo does not pass `--offline` to build scripts; CARGO_NET_OFFLINE is
    // the setting they can see.
    if env::var("CARGO_NET_OFFLINE").is_ok_and(|value| value == "true" || value == "1") {
        return None;
    }

    let base = env::var("LIBGHOSTTY_VT_SYS_PREBUILT_URL")
        .ok()
        .filter(|base| !base.is_empty())
        .unwrap_or_else(|| PREBUILT_BASE_URL.to_owned());
    let tag = format!(
        "ghostty-vt-{}-{}-{}",
        &GHOSTTY_COMMIT[..12],
        PREBUILT_OPTIMIZE.to_ascii_lowercase(),
        PREBUILT_CPU
    );
    let url = format!(
        "{}/{tag}/libghostty-vt-{target}.tar.gz",
        base.trim_end_matches('/')
    );

    let bytes = match download(&url) {
        Ok(bytes) => bytes,
        Err(reason) => {
            println!(
                "cargo:warning=libghostty-vt-sys: could not download {url} ({reason}); building from source"
            );
            return None;
        }
    };
    let actual = format!("{:x}", Sha256::digest(&bytes));
    assert!(
        actual == sha256,
        "libghostty-vt-sys: {url} has SHA-256 {actual}, expected {sha256}. \
         Set LIBGHOSTTY_VT_SYS_FROM_SOURCE=1 to build from source instead."
    );

    let prefix = out_dir.join("ghostty-prebuilt");
    if prefix.exists() {
        std::fs::remove_dir_all(&prefix).expect("remove previous prebuilt extraction");
    }
    tar::Archive::new(flate2::read::GzDecoder::new(bytes.as_slice()))
        .unpack(&prefix)
        .expect("extract verified prebuilt archive");
    eprintln!("libghostty-vt-sys: linking prebuilt {url} (sha256 {sha256})");
    Some(prefix)
}

fn download(url: &str) -> Result<Vec<u8>, ureq::Error> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(120)))
        .build()
        .into();
    agent
        .get(url)
        .call()?
        .body_mut()
        .with_config()
        .limit(256 * 1024 * 1024)
        .read_to_vec()
}
