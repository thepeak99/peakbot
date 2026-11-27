//! Content-addressed spill cache for images (plan task T2).
//!
//! Large base64 image payloads must stop living in the conversation
//! transcript; instead the bytes are written once to a temp directory and
//! the transcript carries a small [`ImageRef`] (content id + display name).
//!
//! `spill`/`path_for` are thin wrappers around the private `spill_in`/
//! `path_for_in` seam, which takes the directory explicitly so tests can
//! inject an isolated `tempfile::TempDir` instead of sharing the
//! process-wide [`dir`].
//!
//! Cache writes are atomic: payload bytes go to a private same-directory
//! temp file that is atomically renamed into place. On a concurrent write
//! by another process, a `persist` race is accepted when the final path
//! becomes a valid entry (a winner from the race); otherwise the error
//! is reported. This guarantees a reader never sees a half-written or
//! zero-byte file at a valid content address.

use rig_core::completion::message::ImageMediaType;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};

/// A displayable image, by reference. Bytes live in the spill cache.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageRef {
    /// Content address: `<sha256-hex>.<ext>`. Also the spill file name.
    pub id: String,
    /// Source basename, e.g. "shot.png" — alt text / display.
    pub display_name: String,
}

/// Canonical extension for a media type, or `None` if unsupported for spilling
/// (its id could never satisfy `path_for`'s grammar, so minting one would be
/// an unresolvable reference).
fn extension_for(media_type: &ImageMediaType) -> Option<&'static str> {
    match media_type {
        ImageMediaType::PNG => Some("png"),
        ImageMediaType::JPEG => Some("jpg"),
        ImageMediaType::GIF => Some("gif"),
        ImageMediaType::WEBP => Some("webp"),
        ImageMediaType::HEIC | ImageMediaType::HEIF | ImageMediaType::SVG => None,
    }
}

/// `<std::env::temp_dir()>/peakbot/images`. Created on demand.
pub fn dir() -> PathBuf {
    let dir = std::env::temp_dir().join("peakbot").join("images");
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!("failed to create image cache dir {}: {e}", dir.display());
    }
    dir
}

/// Write `bytes` to `<dir>/<sha256-hex>.<ext>` atomically. Returns an
/// [`ImageRef`] on success. Returns `None` and logs at `warn` on ANY I/O
/// failure or invalid input (empty payload, bad media type) — never panics,
/// never propagates an error. An existing cache entry is a hit only if it
/// is a regular file whose length matches the payload; otherwise it is
/// replaced via a private temp file and atomic rename.
pub fn spill(bytes: &[u8], media_type: ImageMediaType, display_name: &str) -> Option<ImageRef> {
    spill_in(&dir(), bytes, media_type, display_name)
}

fn spill_in(
    dir: &Path,
    bytes: &[u8],
    media_type: ImageMediaType,
    display_name: &str,
) -> Option<ImageRef> {
    // Empty payload has no bytes to hash and would poison the cache with a
    // 0-byte file under the sha256 of nothing — reject it outright.
    if bytes.is_empty() {
        return None;
    }

    let ext = extension_for(&media_type)?;
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let hash: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let id = format!("{hash}.{ext}");
    let path = dir.join(&id);

    // A hit is a regular file whose length matches the payload. A truncated
    // or zero-byte file from a prior failed write must be replaced, not
    // trusted. Wrong-length means the file has different bytes, so it's not
    // a hit (content-addressing invariant).
    let is_hit = match std::fs::metadata(&path) {
        Ok(md) if md.is_file() && md.len() == bytes.len() as u64 => true,
        Ok(_) => false,  // exists but wrong type or length
        Err(_) => false, // missing
    };

    if !is_hit {
        // Atomic write via same-directory temp file + rename. This prevents
        // a reader from seeing a half-written file or a zero-byte leftover
        // after a failed write attempt.
        if let Err(e) = atomic_write(dir, &id, bytes) {
            tracing::warn!("failed to spill image to {}: {e}", path.display());
            return None;
        }
    }

    Some(ImageRef {
        id,
        display_name: display_name.to_string(),
    })
}

/// Write payload to a private temp file inside `dir`, then atomically rename
/// it to the final content-addressed path. If the rename fails because the
/// final path already exists (concurrent writer won the race), accept the
/// result only if the final path is now a valid entry with the expected
/// length. On any other error, the temp file is removed by its own Drop.
fn atomic_write(dir: &Path, id: &str, bytes: &[u8]) -> std::io::Result<()> {
    let final_path = dir.join(id);

    let mut tmp = tempfile::Builder::new()
        .prefix(&format!(".{id}."))
        .tempfile_in(dir)?;
    tmp.write_all(bytes)?;

    match tmp.persist(&final_path) {
        Ok(_) => Ok(()),
        Err(persist_err) => {
            // Race: another writer persisted first. Check if the winner left
            // a valid entry (same content, proven by length match).
            if let Ok(md) = std::fs::metadata(&final_path)
                && md.is_file()
                && md.len() == bytes.len() as u64
            {
                Ok(()) // concurrent winner is fine
            } else {
                // persist_err already removed the temp file.
                Err(std::io::Error::other(format!(
                    "persist failed: {persist_err}"
                )))
            }
        }
    }
}

/// Parse-at-the-boundary. Returns `Some(path)` IFF `id` matches
/// `^[0-9a-f]{64}\.(png|jpg|jpeg|gif|webp)$` AND the file exists as a
/// non-empty regular file. Zero-byte cache entries are never returned
/// (they would be served as 200 with an empty body). MUST NEVER join an
/// unvalidated id onto the directory (path-traversal defence).
pub fn path_for(id: &str) -> Option<PathBuf> {
    path_for_in(&dir(), id)
}

/// The id grammar, `^[0-9a-f]{64}\.(png|jpg|jpeg|gif|webp)$` — the single
/// source of truth: `spill_in` mints it, `path_for_in` and the `/r/` proxy
/// (design §5.5) check it. The proxy has no file to test, so the grammar
/// stands alone here.
pub fn valid_image_id(id: &str) -> bool {
    let (hash, ext) = id.split_once('.').unwrap_or_default();
    let is_hex64 = hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
    is_hex64 && matches!(ext, "png" | "jpg" | "jpeg" | "gif" | "webp")
}

fn path_for_in(dir: &Path, id: &str) -> Option<PathBuf> {
    // Validate the id's grammar before ever touching the filesystem — an
    // unvalidated id must never be joined onto `dir` (path-traversal defence).
    if !valid_image_id(id) {
        return None;
    }

    let path = dir.join(id);
    // Reject 0-byte cache entries (historical bug: a failed write left a
    // 0-byte file that was served as a 200 with an empty body).
    match std::fs::metadata(&path) {
        Ok(md) if md.is_file() && md.len() > 0 => Some(path),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig_core::completion::message::ImageMediaType;
    use sha2::{Digest, Sha256};
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    // -- helpers -------------------------------------------------------

    /// Independent sha256-hex computation, so tests don't just mirror
    /// whatever hash the implementation happens to pick.
    fn sha256_hex(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// 64 lowercase hex characters — a well-formed content-address prefix.
    fn hex64() -> String {
        "ab".repeat(32)
    }

    fn count_entries(dir: &Path) -> usize {
        std::fs::read_dir(dir).expect("read_dir").count()
    }

    #[cfg(unix)]
    fn running_as_root() -> bool {
        std::process::Command::new("id")
            .arg("-u")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
            .unwrap_or(false)
    }

    // -- 1. dedupe: identical bytes -> one file, same id ----------------

    #[test]
    fn spill_in_dedupes_identical_bytes_into_one_file() {
        let tmp = TempDir::new().expect("tempdir");
        let bytes = b"identical payload for dedupe test";

        let first = spill_in(tmp.path(), bytes, ImageMediaType::PNG, "a.png").expect("first spill");
        let second =
            spill_in(tmp.path(), bytes, ImageMediaType::PNG, "a-again.png").expect("second spill");

        assert_eq!(
            first.id, second.id,
            "identical bytes + same media type must yield the same content address"
        );
        assert_eq!(
            count_entries(tmp.path()),
            1,
            "spilling identical bytes twice must not create a second file"
        );
        // display_name is per-call, not merged/deduped.
        assert_eq!(first.display_name, "a.png");
        assert_eq!(second.display_name, "a-again.png");
    }

    // -- 2. different bytes -> different ids -----------------------------

    #[test]
    fn spill_in_yields_different_ids_for_different_bytes() {
        let tmp = TempDir::new().expect("tempdir");
        let a = spill_in(tmp.path(), b"payload A", ImageMediaType::PNG, "a.png").expect("spill a");
        let b = spill_in(tmp.path(), b"payload B", ImageMediaType::PNG, "b.png").expect("spill b");

        assert_ne!(a.id, b.id);
        assert_eq!(count_entries(tmp.path()), 2);
    }

    // -- 3. id format: sha256-hex + supported extension ------------------

    #[test]
    fn spill_in_id_is_sha256_hex_dot_extension_for_every_supported_media_type() {
        let tmp = TempDir::new().expect("tempdir");
        let re = regex::Regex::new(r"^[0-9a-f]{64}\.(png|jpg|jpeg|gif|webp)$").unwrap();
        let cases: [(ImageMediaType, &[u8]); 4] = [
            (ImageMediaType::PNG, b"png-bytes-1"),
            (ImageMediaType::JPEG, b"jpeg-bytes-2"),
            (ImageMediaType::GIF, b"gif-bytes-3"),
            (ImageMediaType::WEBP, b"webp-bytes-4"),
        ];
        for (media_type, bytes) in cases {
            let r = spill_in(tmp.path(), bytes, media_type, "irrelevant.bin").expect("spill");
            assert!(
                re.is_match(&r.id),
                "id `{}` does not match ^[0-9a-f]{{64}}\\.(png|jpg|jpeg|gif|webp)$",
                r.id
            );
            let (hash_part, _ext) = r.id.split_once('.').expect("id must have an extension");
            assert_eq!(
                hash_part,
                sha256_hex(bytes),
                "hash component must be sha256(bytes) in lowercase hex"
            );
        }
    }

    // -- 4. spilled file bytes are byte-identical to input ---------------

    #[test]
    fn spill_in_file_contents_are_byte_identical_to_input() {
        let tmp = TempDir::new().expect("tempdir");
        // All 256 byte values, not just ASCII — catches accidental text-mode
        // writes or encoding round-trips.
        let bytes: Vec<u8> = (0u8..=255).cycle().take(5000).collect();

        let r = spill_in(tmp.path(), &bytes, ImageMediaType::PNG, "big.png").expect("spill");
        let on_disk = std::fs::read(tmp.path().join(&r.id)).expect("read spilled file");

        assert_eq!(on_disk, bytes);
    }

    #[test]
    fn spill_in_rejects_an_empty_payload_and_writes_nothing() {
        // A zero-length payload is meaningless as a content-addressed image:
        // it can never be displayed and it poisons the cache id with a hash
        // of nothing. spill_in must reject it and write NO file.
        let tmp = TempDir::new().expect("tempdir");
        let result = spill_in(tmp.path(), b"", ImageMediaType::PNG, "empty.png");
        assert!(
            result.is_none(),
            "spill_in must return None for an empty payload, not create a 0-byte file"
        );
        assert_eq!(
            count_entries(tmp.path()),
            0,
            "spill_in must not write any file for an empty payload"
        );
    }

    #[test]
    fn spill_in_repairs_an_existing_zero_byte_entry() {
        // Historical bug: a failed write left a 0-byte file at the final path;
        // `if !path.exists()` treated that as a successful prior spill and never
        // repaired it. Now spill_in must detect the wrong length and rewrite.
        let tmp = TempDir::new().expect("tempdir");
        let payload = b"this is the correct full payload";
        let expected_id = format!("{}.png", sha256_hex(payload));

        // Plant the poisoned 0-byte file at the expected path.
        let poisoned = tmp.path().join(&expected_id);
        std::fs::write(&poisoned, b"").expect("write 0-byte file");
        assert!(poisoned.exists());

        // spill_in must repair it, not trust the empty file.
        let r = spill_in(tmp.path(), payload, ImageMediaType::PNG, "repaired.png")
            .expect("spill_in must repair a 0-byte entry");
        assert_eq!(r.id, expected_id);

        let on_disk = std::fs::read(&poisoned).expect("read repaired file");
        assert_eq!(
            on_disk, payload,
            "repaired file must contain the full payload"
        );
    }

    #[test]
    fn spill_in_repairs_an_existing_truncated_entry() {
        // A write that partially completed left a truncated file. spill_in must
        // detect the length mismatch and rewrite the full payload.
        let tmp = TempDir::new().expect("tempdir");
        let payload = b"this is the correct full payload of adequate length";
        let expected_id = format!("{}.png", sha256_hex(payload));

        // Plant a truncated file (only part of the payload).
        let truncated = tmp.path().join(&expected_id);
        std::fs::write(&truncated, &payload[..10]).expect("write truncated file");
        assert!(truncated.exists());

        let r = spill_in(tmp.path(), payload, ImageMediaType::PNG, "repaired.png")
            .expect("spill_in must repair a truncated entry");
        assert_eq!(r.id, expected_id);

        let on_disk = std::fs::read(&truncated).expect("read repaired file");
        assert_eq!(
            on_disk, payload,
            "repaired file must contain the full payload, not the truncated bytes"
        );
    }

    #[test]
    fn spill_in_returns_none_when_the_destination_is_a_directory() {
        // If something created a DIRECTORY at the expected spill path (weird
        // but possible), writing there must fail gracefully, not panic or
        // silently corrupt the cache.
        let tmp = TempDir::new().expect("tempdir");
        let payload = b"payload";
        let expected_id = format!("{}.png", sha256_hex(payload));

        // Plant a directory where the file should go.
        let dir_at_path = tmp.path().join(&expected_id);
        std::fs::create_dir(&dir_at_path).expect("create dir at spill path");

        let result = spill_in(tmp.path(), payload, ImageMediaType::PNG, "x.png");
        assert!(
            result.is_none(),
            "spill_in must return None when the destination is a directory"
        );
    }

    #[test]
    fn path_for_in_rejects_a_zero_byte_file() {
        // A 0-byte cache entry is invalid and must never be served. path_for_in
        // must reject it so the handler returns 404 instead of a 200 with empty
        // body and a one-year immutable cache header.
        let tmp = TempDir::new().expect("tempdir");
        let id = format!("{}.png", hex64());
        std::fs::write(tmp.path().join(&id), b"").expect("write 0-byte file");

        assert!(
            path_for_in(tmp.path(), &id).is_none(),
            "path_for_in must return None for a 0-byte cache entry"
        );
    }

    #[test]
    fn path_for_in_still_accepts_a_non_empty_entry() {
        // Regression guard: rejecting 0-byte files must not break the happy
        // path for valid, non-empty entries.
        let tmp = TempDir::new().expect("tempdir");
        let id = format!("{}.png", hex64());
        std::fs::write(tmp.path().join(&id), b"valid content").expect("write file");

        let path = path_for_in(tmp.path(), &id)
            .expect("path_for_in must return Some for a valid non-empty entry");
        assert!(path.is_file());
        assert_eq!(std::fs::read(&path).expect("read"), b"valid content");
    }

    #[test]
    fn spill_in_does_not_rewrite_a_valid_entry() {
        // The whole point of content-addressing is deduplication: if the file
        // already exists with the correct length, spill_in must NOT rewrite it.
        // We prove this deterministically by stamping the file with a fixed
        // past mtime after the first spill. Any rewrite (in-place or via
        // atomic temp+rename) would reset mtime to "now"; a genuine no-op
        // leaves the pinned timestamp untouched. No sleep, no wall-clock
        // dependence.
        let tmp = TempDir::new().expect("tempdir");
        let payload = b"already correct content";
        let id = format!("{}.png", sha256_hex(payload));
        let path = tmp.path().join(&id);

        let first =
            spill_in(tmp.path(), payload, ImageMediaType::PNG, "first.png").expect("first spill");
        assert_eq!(first.id, id);

        // Pin mtime to a fixed instant far in the past.
        let pinned = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        std::fs::File::open(&path)
            .expect("open for set_times")
            .set_times(std::fs::FileTimes::new().set_modified(pinned))
            .expect("set_times");
        let before = std::fs::metadata(&path)
            .expect("metadata")
            .modified()
            .expect("mtime");

        // Second spill with the same bytes must be a no-op.
        let second =
            spill_in(tmp.path(), payload, ImageMediaType::PNG, "second.png").expect("second spill");
        assert_eq!(second.id, id);

        let after = std::fs::metadata(&path)
            .expect("metadata")
            .modified()
            .expect("mtime");
        assert_eq!(
            before, after,
            "a valid entry must not be rewritten (mtime changed from {before:?} to {after:?})"
        );
        assert_eq!(std::fs::read(&path).expect("read"), payload);
    }

    #[tokio::test]
    async fn concurrent_identical_spills_all_succeed_with_one_complete_file() {
        // Two tasks attempt to spill the same bytes concurrently. Both must
        // succeed (return Some) and exactly one complete file must exist on
        // disk. This validates the atomic write or lock-free design.
        let tmp = TempDir::new().expect("tempdir");
        let payload = b"concurrent spill payload";
        let expected_id = format!("{}.png", sha256_hex(payload));

        let dir: PathBuf = tmp.path().to_path_buf();
        let payload1 = payload.to_vec();
        let payload2 = payload.to_vec();
        let dir2 = dir.clone();

        let task1 = tokio::task::spawn_blocking(move || {
            spill_in(&dir, &payload1, ImageMediaType::PNG, "t1.png")
        });
        let task2 = tokio::task::spawn_blocking(move || {
            spill_in(&dir2, &payload2, ImageMediaType::PNG, "t2.png")
        });

        let r1 = task1.await.expect("task1");
        let r2 = task2.await.expect("task2");

        // Both must succeed.
        let ref1 = r1.expect("task1 spill must succeed");
        let ref2 = r2.expect("task2 spill must succeed");
        assert_eq!(ref1.id, expected_id);
        assert_eq!(ref2.id, expected_id);

        // Exactly one file, with correct content.
        assert_eq!(count_entries(tmp.path()), 1);
        let on_disk = std::fs::read(tmp.path().join(&expected_id)).expect("read file");
        assert_eq!(on_disk, payload);
    }

    #[test]
    fn spill_in_leaves_no_temp_files_behind() {
        // Repairing a poisoned entry is the path that will use a same-directory
        // temp file + atomic rename. After the repair completes, no temporary
        // files (e.g. .tmp, .partial) may remain: only the final content-
        // addressed file. This exercises the temp-write path, not just the
        // first-write path.
        let tmp = TempDir::new().expect("tempdir");
        let payload = b"payload for temp file check";
        let expected_id = format!("{}.png", sha256_hex(payload));

        // Poison with a truncated entry so the spill must repair (temp write).
        std::fs::write(tmp.path().join(&expected_id), &payload[..4]).expect("write truncated");

        spill_in(tmp.path(), payload, ImageMediaType::PNG, "tempcheck.png").expect("spill");

        let entries: Vec<_> = std::fs::read_dir(tmp.path())
            .expect("read_dir")
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            entries,
            vec![expected_id.clone()],
            "after a repair the directory must contain only the final content-addressed file, \
             no leftover temp files; got {entries:?}"
        );
        assert_eq!(
            std::fs::read(tmp.path().join(&expected_id)).expect("read"),
            payload
        );
    }

    // -- 5. display_name carried through unchanged ------------------------

    #[test]
    fn spill_in_carries_display_name_through_unchanged() {
        let tmp = TempDir::new().expect("tempdir");
        let cases: [(&str, &[u8]); 4] = [
            ("shot.png", b"payload-1"),
            (
                "\u{30b9}\u{30af}\u{30ea}\u{30fc}\u{30f3}\u{30b7}\u{30e7}\u{30c3}\u{30c8} 001.png",
                b"payload-2",
            ),
            ("weird name with spaces & (parens).png", b"payload-3"),
            (
                "../not/a/real/path/but/should/pass/through.png",
                b"payload-4",
            ),
        ];
        for (name, bytes) in cases {
            let r = spill_in(tmp.path(), bytes, ImageMediaType::PNG, name).expect("spill");
            assert_eq!(
                r.display_name, name,
                "display_name must pass through unmodified for `{name}`"
            );
        }
    }

    // -- 6. path_for_in rejection matrix ----------------------------------

    #[test]
    fn path_for_in_rejects_path_traversal_dotdot_slash() {
        let tmp = TempDir::new().expect("tempdir");
        assert!(path_for_in(tmp.path(), "../etc/passwd").is_none());
    }

    #[test]
    fn path_for_in_rejects_nested_path_traversal_with_valid_extension() {
        let tmp = TempDir::new().expect("tempdir");
        assert!(path_for_in(tmp.path(), "../../etc/passwd.png").is_none());
    }

    #[test]
    fn path_for_in_never_escapes_directory_even_when_the_naive_join_target_exists() {
        // Prove the defence is structural (format validation before any
        // join), not merely "the file happens not to exist": plant a real
        // file exactly where a naive `dir.join(id)` would land, and confirm
        // path_for_in still refuses because the id itself is malformed.
        let root = TempDir::new().expect("tempdir");
        let cache_dir = root.path().join("cache");
        std::fs::create_dir_all(&cache_dir).expect("mkdir cache");
        let secret = root.path().join("secret.png");
        std::fs::write(&secret, b"top secret").expect("write secret");

        assert!(path_for_in(&cache_dir, "../secret.png").is_none());
    }

    #[test]
    fn path_for_in_rejects_non_hex_id() {
        let tmp = TempDir::new().expect("tempdir");
        assert!(path_for_in(tmp.path(), "foo.png").is_none());
    }

    #[test]
    fn path_for_in_rejects_63_char_hex_id_with_valid_extension() {
        let tmp = TempDir::new().expect("tempdir");
        let short = format!("{}c.png", "ab".repeat(31)); // 63 hex chars total
        assert_eq!(short.split('.').next().unwrap().len(), 63);
        assert!(path_for_in(tmp.path(), &short).is_none());
    }

    #[test]
    fn path_for_in_rejects_well_formed_hash_with_unknown_extension() {
        let tmp = TempDir::new().expect("tempdir");
        let id = format!("{}.exe", hex64());
        assert!(path_for_in(tmp.path(), &id).is_none());
    }

    #[test]
    fn path_for_in_rejects_well_formed_hash_with_no_extension() {
        let tmp = TempDir::new().expect("tempdir");
        let id = hex64();
        assert!(path_for_in(tmp.path(), &id).is_none());
    }

    #[test]
    fn path_for_in_rejects_uppercase_hex_id() {
        let tmp = TempDir::new().expect("tempdir");
        let id = format!("{}.png", "AB".repeat(32));
        assert!(path_for_in(tmp.path(), &id).is_none());
    }

    #[test]
    fn path_for_in_rejects_well_formed_id_whose_file_does_not_exist() {
        let tmp = TempDir::new().expect("tempdir");
        let id = format!("{}.png", hex64());
        assert!(path_for_in(tmp.path(), &id).is_none());
    }

    #[test]
    fn path_for_in_rejects_empty_id() {
        let tmp = TempDir::new().expect("tempdir");
        assert!(path_for_in(tmp.path(), "").is_none());
    }

    #[test]
    fn path_for_in_rejects_further_malformed_ids() {
        // Extra hardening beyond the spec's enumerated cases — not each
        // individually named because they all share the same "must fail
        // the format regex" reasoning as the cases above.
        let tmp = TempDir::new().expect("tempdir");
        let bad_ids = [
            "/etc/passwd".to_string(),
            "/etc/passwd.png".to_string(),
            format!("{}.png\0", hex64()),
            format!("{}..png", hex64()),
            format!("{}.png/", hex64()),
            format!(" {}.png", hex64()),
            format!("{}.png ", hex64()),
            format!("{}.PNG", hex64()),
            format!("{}.png.png", hex64()),
        ];
        for id in bad_ids {
            assert!(
                path_for_in(tmp.path(), &id).is_none(),
                "expected None for malformed id `{id:?}`"
            );
        }
    }

    // -- 7. path_for_in resolves a real, just-spilled id -------------------

    #[test]
    fn path_for_in_returns_some_for_a_well_formed_id_that_was_just_spilled() {
        let tmp = TempDir::new().expect("tempdir");
        let r = spill_in(
            tmp.path(),
            b"round trip bytes",
            ImageMediaType::PNG,
            "rt.png",
        )
        .expect("spill");

        let path = path_for_in(tmp.path(), &r.id)
            .expect("path_for_in should resolve an id it just spilled");

        assert_eq!(path, tmp.path().join(&r.id));
        assert!(path.is_file());
        assert_eq!(std::fs::read(&path).expect("read"), b"round trip bytes");
    }

    // -- 8. spill_in never panics / never propagates an error on I/O failure

    #[cfg(unix)]
    #[test]
    fn spill_in_returns_none_on_unwritable_directory_without_panicking() {
        use std::os::unix::fs::PermissionsExt;

        if running_as_root() {
            eprintln!(
                "skipping spill_in_returns_none_on_unwritable_directory_without_panicking: \
                 running as root, permission bits are ignored"
            );
            return;
        }

        let tmp = TempDir::new().expect("tempdir");
        let ro_dir = tmp.path().join("readonly-spill-target");
        std::fs::create_dir_all(&ro_dir).expect("mkdir");

        let mut perms = std::fs::metadata(&ro_dir).expect("metadata").permissions();
        perms.set_mode(0o555); // read + execute, no write
        std::fs::set_permissions(&ro_dir, perms).expect("chmod ro");

        let result = std::panic::catch_unwind(|| {
            spill_in(
                &ro_dir,
                b"unwritable-target-bytes",
                ImageMediaType::PNG,
                "x.png",
            )
        });

        // Restore write perms unconditionally so TempDir's Drop can clean up.
        let mut restore = std::fs::metadata(&ro_dir).expect("metadata").permissions();
        restore.set_mode(0o755);
        let _ = std::fs::set_permissions(&ro_dir, restore);

        match result {
            Ok(opt) => assert!(
                opt.is_none(),
                "expected None when the target directory is unwritable, got Some"
            ),
            Err(_) => panic!(
                "spill_in must never panic on an I/O failure (unwritable directory); it panicked instead"
            ),
        }
    }

    // -- 9. ImageRef serde round-trip -------------------------------------

    #[test]
    fn image_ref_serde_round_trips() {
        let original = ImageRef {
            id: format!("{}.png", sha256_hex(b"roundtrip")),
            display_name: "roundtrip.png".to_string(),
        };
        let json = serde_json::to_string(&original).expect("serialize");
        let restored: ImageRef = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(original, restored);
    }

    #[test]
    fn image_ref_serializes_with_id_and_display_name_keys() {
        let original = ImageRef {
            id: "x".into(),
            display_name: "y".into(),
        };
        let value: serde_json::Value = serde_json::to_value(&original).expect("to_value");
        assert_eq!(value.get("id").and_then(|v| v.as_str()), Some("x"));
        assert_eq!(
            value.get("display_name").and_then(|v| v.as_str()),
            Some("y")
        );
    }

    #[test]
    fn image_ref_deserialize_rejects_missing_required_field() {
        let bad = r#"{"id":"only-id-present"}"#;
        let result: Result<ImageRef, _> = serde_json::from_str(bad);
        assert!(
            result.is_err(),
            "an ImageRef JSON object missing display_name must fail to deserialize"
        );
    }

    #[test]
    fn image_ref_clone_and_partial_eq_work_as_declared() {
        let a = ImageRef {
            id: "same".into(),
            display_name: "same-name".into(),
        };
        let b = a.clone();
        assert_eq!(a, b);

        let c = ImageRef {
            id: "different".into(),
            display_name: "same-name".into(),
        };
        assert_ne!(a, c);
    }

    // -- public wrapper smoke tests -----------------------------------
    //
    // These exercise the real, process-wide `dir()`/`spill()`/`path_for()`
    // (no injected seam). Kept deliberately few, and made collision-safe
    // under parallel test execution by using unique-per-call content so a
    // dedupe hit from another test can never change what this test observes.

    #[test]
    fn dir_points_at_peakbot_images_under_the_system_temp_dir() {
        let expected = std::env::temp_dir().join("peakbot").join("images");
        assert_eq!(dir(), expected);
    }

    #[test]
    fn dir_creates_the_directory_if_it_does_not_already_exist() {
        let d = dir();
        assert!(
            d.exists() && d.is_dir(),
            "dir() must create `{}` on demand",
            d.display()
        );
    }

    #[test]
    fn path_for_public_wrapper_returns_none_for_a_malformed_id() {
        assert!(path_for("not-a-valid-id").is_none());
    }

    #[test]
    fn spill_and_path_for_public_wrappers_round_trip_smoke() {
        let unique = format!(
            "peakbot-image-cache-smoke-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        );
        let bytes = unique.as_bytes();

        let r = spill(bytes, ImageMediaType::PNG, "smoke.png").expect("spill via public wrapper");
        assert_eq!(r.display_name, "smoke.png");

        let resolved = path_for(&r.id)
            .expect("path_for via public wrapper should resolve what spill just wrote");
        assert_eq!(std::fs::read(&resolved).expect("read"), bytes);

        // Best-effort cleanup only — the real temp dir is shared process-wide
        // state, so we don't assert on it beyond this point.
        let _ = std::fs::remove_file(&resolved);
    }
}
