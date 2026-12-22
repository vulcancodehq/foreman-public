use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;

use ring::digest;

const MAX_SHA256_FILE_BYTES: u64 = 4096;

fn parse_sha256_file(contents: &str, expected_filename: &str) -> Result<String, String> {
    let trimmed = contents
        .strip_suffix('\n')
        .unwrap_or(contents)
        .strip_suffix('\r')
        .unwrap_or_else(|| contents.strip_suffix('\n').unwrap_or(contents));
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
        return Err(format!(
            "checksum file for {expected_filename} must contain exactly one line"
        ));
    }
    let Some((hex, filename)) = trimmed.split_once("  ") else {
        return Err(format!(
            "malformed checksum line for {expected_filename}: expected '<64 lowercase hex>  <filename>'"
        ));
    };
    if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(format!(
            "invalid SHA-256 digest in checksum file for {expected_filename}"
        ));
    }
    if filename != expected_filename {
        return Err(format!(
            "checksum filename mismatch: expected {expected_filename:?}, got {filename:?}"
        ));
    }
    Ok(hex.to_owned())
}

pub(in crate::upgrade) fn verify_file_sha256(
    archive_path: &Path,
    checksum_path: &Path,
    expected_filename: &str,
) -> Result<String, String> {
    let checksum_meta = fs::symlink_metadata(checksum_path)
        .map_err(|e| format!("unable to stat {}: {e}", checksum_path.display()))?;
    if !checksum_meta.file_type().is_file() {
        return Err(format!(
            "checksum {} is not a regular file",
            checksum_path.display()
        ));
    }
    if checksum_meta.len() > MAX_SHA256_FILE_BYTES {
        return Err(format!(
            "checksum {} exceeds maximum allowed size",
            checksum_path.display()
        ));
    }
    let checksum_text = fs::read_to_string(checksum_path)
        .map_err(|e| format!("unable to read {}: {e}", checksum_path.display()))?;
    let expected = parse_sha256_file(&checksum_text, expected_filename)?;

    let archive_meta = fs::symlink_metadata(archive_path)
        .map_err(|e| format!("unable to stat {}: {e}", archive_path.display()))?;
    if !archive_meta.file_type().is_file() {
        return Err(format!(
            "archive {} is not a regular file",
            archive_path.display()
        ));
    }
    let mut file = File::open(archive_path)
        .map_err(|e| format!("unable to open {}: {e}", archive_path.display()))?;
    let actual = digest_reader(&mut file)
        .map_err(|e| format!("failed hashing {}: {e}", archive_path.display()))?;
    if actual != expected {
        return Err(format!(
            "SHA-256 mismatch for {expected_filename}: expected {expected}, got {actual}"
        ));
    }
    Ok(actual)
}

fn digest_reader(file: &mut File) -> io::Result<String> {
    let mut context = digest::Context::new(&digest::SHA256);
    let mut buf = vec![0; 64 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => context.update(&buf[..n]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(hex_digest(context.finish()))
}

fn hex_digest(digest: digest::Digest) -> String {
    use std::fmt::Write as _;
    let mut output = String::with_capacity(64);
    for byte in digest.as_ref() {
        let _ = write!(output, "{byte:02x}");
    }
    output
}

#[cfg(test)]
pub(in crate::upgrade) fn sha256_hex(bytes: &[u8]) -> String {
    hex_digest(digest::digest(&digest::SHA256, bytes))
}
