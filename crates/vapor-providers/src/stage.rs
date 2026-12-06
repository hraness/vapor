//! Safe transcript staging, watermark verification, and handoff bundle I/O.

use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use vapor_proto::{AccountId, HandoffBundle, SessionId, TranscriptWatermark};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Captures an inode + byte-length watermark for a regular file.
///
/// Refuses symlinks so callers never track or stage a symlinked transcript.
pub fn capture_watermark(path: &Path) -> io::Result<TranscriptWatermark> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing to capture watermark for symlink: {}",
                path.display()
            ),
        ));
    }
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("watermark target is not a regular file: {}", path.display()),
        ));
    }

    #[cfg(unix)]
    let inode = meta.ino();
    #[cfg(not(unix))]
    let inode = 0;

    Ok(TranscriptWatermark {
        path: path.to_string_lossy().into_owned(),
        inode,
        byte_len: meta.len(),
    })
}

/// Returns `Ok(true)` iff the file still exists as a regular file with the same
/// inode and byte length recorded in `wm`. Returns `Ok(false)` if the file was
/// removed, replaced, or grew/shrank.
pub fn watermark_unchanged(wm: &TranscriptWatermark) -> io::Result<bool> {
    let path = Path::new(&wm.path);
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };

    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Ok(false);
    }

    #[cfg(unix)]
    let inode = meta.ino();
    #[cfg(not(unix))]
    let inode = 0;

    Ok(inode == wm.inode && meta.len() == wm.byte_len)
}

/// Safely copies `src` to `dst` using a private sibling temp file and atomic rename.
///
/// Refuses symlinks for both `src` and an existing `dst`.
pub fn stage_file_atomic(src: &Path, dst: &Path) -> io::Result<()> {
    let src_meta = fs::symlink_metadata(src)?;
    if src_meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to stage symlink source: {}", src.display()),
        ));
    }
    if !src_meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("stage source is not a regular file: {}", src.display()),
        ));
    }

    if let Ok(dst_meta) = fs::symlink_metadata(dst)
        && dst_meta.file_type().is_symlink()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing to overwrite symlink destination: {}",
                dst.display()
            ),
        ));
    }

    let parent = dst.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("destination has no parent directory: {}", dst.display()),
        )
    })?;
    fs::create_dir_all(parent)?;

    let (tmp_path, mut tmp_file) = create_private_temp_file(parent, ".vapor-stage")?;
    let copy_result = (|| -> io::Result<()> {
        let mut reader = File::open(src)?;
        io::copy(&mut reader, &mut tmp_file)?;
        tmp_file.sync_all()?;
        Ok(())
    })();

    drop(tmp_file);
    if let Err(err) = copy_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, dst) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    Ok(())
}

/// Computes the canonical JSON file path for a handoff bundle inside `dir`.
pub fn handoff_json_path(dir: &Path, handoff_id: &str) -> PathBuf {
    let sanitized = sanitize_filename(handoff_id);
    dir.join(format!("{sanitized}.json"))
}

/// Writes a [`HandoffBundle`] atomically as a private `0600` JSON file inside `dir`.
pub fn write_handoff_json(dir: &Path, bundle: &HandoffBundle) -> io::Result<PathBuf> {
    fs::create_dir_all(dir)?;

    let final_path = handoff_json_path(dir, &bundle.handoff_id);
    if let Ok(meta) = fs::symlink_metadata(&final_path)
        && meta.file_type().is_symlink()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing to overwrite symlink handoff file: {}",
                final_path.display()
            ),
        ));
    }

    let payload = serde_json::to_vec_pretty(bundle)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;

    let (tmp_path, mut tmp_file) = create_private_temp_file(dir, ".vapor-handoff")?;
    let write_result = (|| -> io::Result<()> {
        tmp_file.write_all(&payload)?;
        tmp_file.write_all(b"\n")?;
        tmp_file.sync_all()?;
        Ok(())
    })();

    drop(tmp_file);
    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    #[cfg(unix)]
    {
        if let Err(err) = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
    }

    if let Err(err) = fs::rename(&tmp_path, &final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    Ok(final_path)
}

/// Builds the continuation prompt injected into a replacement provider session.
pub fn build_continuation_prompt(
    cwd: &str,
    handoff_path: &Path,
    extra_note: Option<&str>,
) -> String {
    let mut prompt = format!(
        "You are continuing an active coding session in `{cwd}` after an automatic account rotation.\n\
         Read the handoff bundle at `{}` for recent conversation turns, terminal context, and any staged transcript, then resume the user's in-progress task seamlessly without asking redundant questions.",
        handoff_path.display()
    );

    if let Some(note) = extra_note.map(str::trim).filter(|s| !s.is_empty()) {
        prompt.push_str("\n\nNote: ");
        prompt.push_str(note);
    }

    prompt
}

/// Generates a unique, filesystem-safe handoff identifier.
pub fn generate_handoff_id(
    session_id: &SessionId,
    source_account: &AccountId,
    target_account: &AccountId,
) -> String {
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    let mut hasher = Sha256::new();
    hasher.update(session_id.0.as_bytes());
    hasher.update(b"|");
    hasher.update(source_account.0.as_bytes());
    hasher.update(b"|");
    hasher.update(target_account.0.as_bytes());
    hasher.update(b"|");
    hasher.update(nanos.to_le_bytes());
    hasher.update(seq.to_le_bytes());

    let digest = hasher.finalize();
    let hex = encode_hex_prefix(&digest, 8);
    format!("handoff-{hex}")
}

/// Creates an exclusive owner-only sibling file for an atomic rename.
pub fn create_private_temp_file(dir: &Path, prefix: &str) -> io::Result<(PathBuf, File)> {
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!("{prefix}-{pid}-{seq}.tmp"));

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);

        match opts.open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to allocate unique temporary staging file",
    ))
}

fn sanitize_filename(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "handoff".to_string()
    } else {
        trimmed.to_string()
    }
}

fn encode_hex_prefix(bytes: &[u8], count: usize) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(count * 2);
    for &b in bytes.iter().take(count) {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use vapor_proto::{ProviderKind, PublicTurn};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "vapor-stage-test-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn sample_bundle(id: &str) -> HandoffBundle {
        HandoffBundle {
            handoff_id: id.to_string(),
            session_id: SessionId("sess-1".to_string()),
            cwd: "/Users/bg/src/vapor".to_string(),
            source_provider: ProviderKind::Claude,
            source_account: AccountId("claude:a".to_string()),
            target_provider: ProviderKind::Claude,
            target_account: AccountId("claude:b".to_string()),
            active_prompt: Some("continue fixing tests".to_string()),
            recent_turns: vec![PublicTurn {
                role: "user".to_string(),
                text: "fix the build".to_string(),
            }],
            redacted_screen_tail: "rate limit reached".to_string(),
            staged_transcript_path: None,
            watermark: None,
            continuation_prompt: "continue".to_string(),
        }
    }

    #[test]
    fn watermark_tracks_growth_replacement_and_deletion() {
        let dir = unique_temp_dir("watermark");
        let file = dir.join("transcript.jsonl");
        fs::write(&file, b"line1\n").unwrap();

        let wm = capture_watermark(&file).unwrap();
        assert_eq!(wm.byte_len, 6);
        assert!(watermark_unchanged(&wm).unwrap());

        // Appending changes byte_len.
        fs::write(&file, b"line1\nline2\n").unwrap();
        assert!(!watermark_unchanged(&wm).unwrap());

        // Replacing with a new file of the same length changes inode on Unix.
        let wm2 = capture_watermark(&file).unwrap();
        let replacement = dir.join("replacement.jsonl");
        fs::write(&replacement, b"aaaaa\nbbbbb\n").unwrap();
        fs::rename(&replacement, &file).unwrap();
        #[cfg(unix)]
        assert!(!watermark_unchanged(&wm2).unwrap());

        // Removing the file reports false rather than panicking.
        fs::remove_file(&file).unwrap();
        assert!(!watermark_unchanged(&wm2).unwrap());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stage_file_atomic_copies_and_overwrites() {
        let dir = unique_temp_dir("atomic-copy");
        let src = dir.join("src.jsonl");
        let dst = dir.join("nested").join("dst.jsonl");
        fs::write(&src, b"hello world\n").unwrap();

        stage_file_atomic(&src, &dst).unwrap();
        assert_eq!(fs::read_to_string(&dst).unwrap(), "hello world\n");

        fs::write(&src, b"updated content\n").unwrap();
        stage_file_atomic(&src, &dst).unwrap();
        assert_eq!(fs::read_to_string(&dst).unwrap(), "updated content\n");

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn stage_and_watermark_refuse_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = unique_temp_dir("symlink");
        let real = dir.join("real.jsonl");
        let link = dir.join("link.jsonl");
        let dst = dir.join("dst.jsonl");
        fs::write(&real, b"secret").unwrap();
        symlink(&real, &link).unwrap();

        let wm_err = capture_watermark(&link).unwrap_err();
        assert_eq!(wm_err.kind(), io::ErrorKind::InvalidInput);

        let src_err = stage_file_atomic(&link, &dst).unwrap_err();
        assert_eq!(src_err.kind(), io::ErrorKind::InvalidInput);

        let dst_link = dir.join("dst-link.jsonl");
        symlink(&real, &dst_link).unwrap();
        let dst_err = stage_file_atomic(&real, &dst_link).unwrap_err();
        assert_eq!(dst_err.kind(), io::ErrorKind::InvalidInput);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_handoff_json_sets_private_mode_and_round_trips() {
        let dir = unique_temp_dir("handoff-json");
        let bundle = sample_bundle("handoff-abc123");

        let path = write_handoff_json(&dir, &bundle).unwrap();
        assert_eq!(path, dir.join("handoff-abc123.json"));

        #[cfg(unix)]
        {
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let raw = fs::read_to_string(&path).unwrap();
        let decoded: HandoffBundle = serde_json::from_str(&raw).unwrap();
        assert_eq!(decoded, bundle);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_continuation_prompt_includes_cwd_path_and_optional_note() {
        let p = Path::new("/tmp/handoffs/h1.json");
        let without_note = build_continuation_prompt("/Users/bg/src/vapor", p, None);
        assert!(without_note.contains("/Users/bg/src/vapor"));
        assert!(without_note.contains("/tmp/handoffs/h1.json"));
        assert!(!without_note.contains("Note:"));

        let with_note = build_continuation_prompt(
            "/Users/bg/src/vapor",
            p,
            Some("Switched from Claude to Codex."),
        );
        assert!(with_note.contains("Note: Switched from Claude to Codex."));
    }
}
