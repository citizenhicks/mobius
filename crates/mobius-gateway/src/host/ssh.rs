use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine as _;

use crate::wire::SshIdentityRecord;

use super::Rejection;

const MAX_IDENTITIES: usize = 64;
const MAX_PUBLIC_KEY_BYTES: usize = 16 * 1024;
const MAX_ALGORITHM_BYTES: usize = 128;

pub(crate) fn identities() -> std::result::Result<Vec<SshIdentityRecord>, Rejection> {
    identities_in(&ssh_directory()?)
}

fn ssh_directory() -> std::result::Result<PathBuf, Rejection> {
    std::env::home_dir()
        .filter(|path| !path.as_os_str().is_empty())
        .map(|path| path.join(".ssh"))
        .ok_or_else(|| ssh_error("the host home directory is unavailable"))
}

fn identities_in(directory: &Path) -> std::result::Result<Vec<SshIdentityRecord>, Rejection> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(ssh_error("failed to inspect host SSH identities")),
    };
    let mut identities = Vec::new();
    for entry in entries.flatten() {
        if identities.len() == MAX_IDENTITIES {
            break;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let filename = entry.file_name();
        let Some(name) = filename.to_str() else {
            continue;
        };
        let Some(label) = name.strip_suffix(".pub") else {
            continue;
        };
        if label.is_empty() {
            continue;
        }
        let Ok(public_key) = read_public_key(&entry.path()) else {
            continue;
        };
        if let Some(identity) = parse_public_key(label, &public_key) {
            identities.push(identity);
        }
    }
    identities.sort_unstable_by(|left, right| left.label.cmp(&right.label));
    Ok(identities)
}

fn parse_public_key(label: &str, value: &[u8]) -> Option<SshIdentityRecord> {
    use sha2::{Digest as _, Sha256};
    if value.is_empty() || value.len() > MAX_PUBLIC_KEY_BYTES {
        return None;
    }
    let line = std::str::from_utf8(value)
        .ok()?
        .trim_end_matches(['\r', '\n']);
    if line.is_empty() || line.contains(['\r', '\n', '\0']) {
        return None;
    }
    let mut fields = line.split_ascii_whitespace();
    let algorithm = fields.next()?;
    let encoded = fields.next()?;
    if algorithm.is_empty() || algorithm.len() > MAX_ALGORITHM_BYTES {
        return None;
    }
    let blob = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    if blob_algorithm(&blob)? != algorithm {
        return None;
    }
    let fingerprint =
        base64::engine::general_purpose::STANDARD_NO_PAD.encode(Sha256::digest(&blob));
    Some(SshIdentityRecord {
        label: label.into(),
        algorithm: algorithm.into(),
        fingerprint: format!("SHA256:{fingerprint}"),
    })
}

fn blob_algorithm(blob: &[u8]) -> Option<&str> {
    let length = usize::try_from(u32::from_be_bytes(blob.get(..4)?.try_into().ok()?)).ok()?;
    if length == 0 || length > MAX_ALGORITHM_BYTES || blob.len() <= 4 + length {
        return None;
    }
    std::str::from_utf8(blob.get(4..4 + length)?).ok()
}

fn read_public_key(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular public key"));
    }
    mobius::read_within(file, MAX_PUBLIC_KEY_BYTES as u64)?
        .ok_or_else(|| std::io::Error::other("public key is too large"))
}

fn ssh_error(message: impl Into<Arc<str>>) -> Rejection {
    Rejection::new("ssh_error", message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn public_key(comment: &str) -> String {
        let algorithm = b"ssh-ed25519";
        let mut blob = u32::try_from(algorithm.len())
            .expect("algorithm length")
            .to_be_bytes()
            .to_vec();
        blob.extend_from_slice(algorithm);
        blob.extend_from_slice(&32_u32.to_be_bytes());
        blob.extend_from_slice(&[7; 32]);
        format!(
            "ssh-ed25519 {} {comment}",
            base64::engine::general_purpose::STANDARD.encode(blob)
        )
    }

    #[test]
    fn inventory_exposes_only_public_summaries() {
        let directory = tempfile::tempdir().expect("SSH directory");
        fs::write(directory.path().join("id_test"), "PRIVATE MATERIAL").expect("private key");
        let public = public_key("secret comment");
        fs::write(directory.path().join("id_test.pub"), &public).expect("public key");

        let identities = identities_in(directory.path()).expect("identities");
        let serialized = serde_json::to_string(&identities).expect("serialize identities");

        assert_eq!(identities.len(), 1);
        assert!(!serialized.contains("PRIVATE MATERIAL"));
        assert!(!serialized.contains("secret comment"));
        assert!(!serialized.contains(&public));
        assert!(!serialized.contains(&directory.path().display().to_string()));
    }
}
