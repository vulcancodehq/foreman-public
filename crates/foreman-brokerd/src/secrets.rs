//! Memory-hardened secret storage for `foreman-brokerd`.
//!
//! App PEM keys, reviewer OAuth/API credentials, and the ephemeral per-boot 256-bit
//! [`CapabilitySecret`] are stored in [`MlockedBuffer`] allocations locked in RAM via
//! `libc::mlock` (with a logged fallback only if `RLIMIT_MEMLOCK` rejects locking in
//! unprivileged environments) and zeroized + `munlock`ed on drop.
//!
//! None of these types ever include raw secret bytes in `Debug`, `Display`, error messages,
//! or structured logs.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};

use foreman_ipc::{TrustedFileError, TrustedFilePolicy, current_euid, read_trusted_bytes_into};
use foreman_protocol::{
    ALLOWED_AI_CREDENTIAL_ENV, CapabilitySecret, capability::CAPABILITY_SECRET_LEN,
};
use rand::RngCore;
use thiserror::Error;
use zeroize::{Zeroize, Zeroizing};

/// Maximum allowed secret file size (1 MiB) to bound memory allocation on load.
const MAX_SECRET_FILE_BYTES: usize = 1024 * 1024;

fn os_page_size() -> usize {
    // SAFETY: `sysconf(_SC_PAGESIZE)` is thread-safe and has no pointer arguments.
    let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    usize::try_from(ps).ok().filter(|&n| n > 0).unwrap_or(4096)
}

/// Page-aligned anonymous `mmap` buffer locked in RAM via `libc::mlock` when permitted,
/// and zeroized + `munlock`ed + `munmap`ped on drop.
///
/// Each buffer owns dedicated OS page(s) so dropping one secret never unlocks sibling secrets
/// that could otherwise share a heap allocator page.
pub struct MlockedBuffer {
    ptr: NonNull<u8>,
    len: usize,
    alloc_len: usize,
    locked: bool,
}

// SAFETY: `MlockedBuffer` owns an exclusive private anonymous `mmap` region with no aliasing.
unsafe impl Send for MlockedBuffer {}
// SAFETY: `MlockedBuffer` exposes only immutable `&[u8]` access after construction.
unsafe impl Sync for MlockedBuffer {}

impl MlockedBuffer {
    /// Moves `bytes` into a dedicated page-aligned, `mlock`-protected mapping.
    ///
    /// Returns an `io::Error` (zeroizing `bytes` first) if the allocation length overflows or
    /// `libc::mmap` fails. If `libc::mlock` fails (e.g. `ENOMEM`/`EPERM` under a restricted
    /// `RLIMIT_MEMLOCK` in unprivileged test environments), logs a structured warning and falls
    /// back to unlocked zeroize-on-drop `mmap` protection without panicking.
    pub fn new(bytes: Vec<u8>) -> io::Result<Self> {
        Self::new_with_page_size(bytes, os_page_size())
    }

    fn new_with_page_size(mut bytes: Vec<u8>, page_size: usize) -> io::Result<Self> {
        let len = bytes.len();
        if len == 0 {
            return Ok(Self {
                ptr: NonNull::dangling(),
                len: 0,
                alloc_len: 0,
                locked: false,
            });
        }

        if page_size == 0 {
            bytes.zeroize();
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "MlockedBuffer page size must be non-zero",
            ));
        }

        let Some(alloc_len) = len
            .checked_add(page_size - 1)
            .map(|n| (n / page_size) * page_size)
            .filter(|&n| n <= isize::MAX as usize)
        else {
            bytes.zeroize();
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "MlockedBuffer allocation length overflow",
            ));
        };

        // SAFETY: anonymous private RW mapping of `alloc_len` bytes (> 0).
        let raw_ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                alloc_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if raw_ptr == libc::MAP_FAILED {
            let err = io::Error::last_os_error();
            bytes.zeroize();
            return Err(err);
        }
        let Some(ptr) = NonNull::new(raw_ptr.cast::<u8>()) else {
            bytes.zeroize();
            // SAFETY: `raw_ptr` was returned by `libc::mmap` with size `alloc_len`.
            let _ = unsafe { libc::munmap(raw_ptr, alloc_len) };
            return Err(io::Error::other("MlockedBuffer mmap returned null"));
        };

        #[cfg(target_os = "linux")]
        // SAFETY: `raw_ptr..raw_ptr+alloc_len` is a valid page-aligned anonymous mapping.
        let _ = unsafe { libc::madvise(raw_ptr, alloc_len, libc::MADV_DONTDUMP) };

        // SAFETY: `raw_ptr..raw_ptr+alloc_len` is a dedicated page-aligned mapping owned here.
        let locked = if unsafe { libc::mlock(raw_ptr, alloc_len) } == 0 {
            true
        } else {
            let err = io::Error::last_os_error();
            tracing::warn!(
                error = %err,
                "libc::mlock failed (likely RLIMIT_MEMLOCK); continuing with zeroize-on-drop protection"
            );
            false
        };

        // SAFETY: `bytes.as_ptr()` and `ptr.as_ptr()` are non-overlapping valid ranges of `len`.
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.as_ptr(), len);
        }
        bytes.zeroize();

        Ok(Self {
            ptr,
            len,
            alloc_len,
            locked,
        })
    }

    /// Fallibly moves a UTF-8 `String` into a dedicated page-aligned, `mlock`-protected mapping.
    pub fn try_from_string(s: String) -> io::Result<Self> {
        Self::new(s.into_bytes())
    }

    /// Returns the raw secret bytes for cryptographic or credential-injection operations only.
    pub fn as_bytes(&self) -> &[u8] {
        if self.len == 0 {
            return &[];
        }
        // SAFETY: `self.ptr` points to a live mapping of at least `self.len` initialized bytes.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    /// Interprets the locked secret bytes as UTF-8.
    pub fn as_str(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(self.as_bytes())
    }

    /// Returns `true` if `libc::mlock` succeeded for this allocation.
    pub const fn is_mlocked(&self) -> bool {
        self.locked
    }
}

impl Drop for MlockedBuffer {
    fn drop(&mut self) {
        if self.alloc_len > 0 {
            // SAFETY: The non-null pointer owns a single writable anonymous mapping of
            // initialized bytes, with length at most `isize::MAX`. The mutable borrow excludes
            // other references for the lifetime of the slice, which ends before unmapping.
            unsafe {
                std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.alloc_len).zeroize();
            }
            if self.locked {
                // SAFETY: `locked` records a successful `mlock` of this address and length.
                // The mapping is still live.
                let _ = unsafe { libc::munlock(self.ptr.as_ptr().cast(), self.alloc_len) };
            }
            // SAFETY: This is the base and full length of the live mapping. Its only owner
            // releases it here, after the temporary slice has expired.
            let _ = unsafe { libc::munmap(self.ptr.as_ptr().cast(), self.alloc_len) };
        }
    }
}

impl fmt::Debug for MlockedBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MlockedBuffer([REDACTED])")
    }
}

/// Redacted, `mlock`-hardened byte secret (App PEMs, OAuth/API tokens, etc.).
pub type SecretBytes = MlockedBuffer;

/// Ephemeral per-boot 256-bit capability HMAC secret held in `mlock`-protected memory.
pub struct LockedCapabilitySecret {
    buf: MlockedBuffer,
}

impl LockedCapabilitySecret {
    /// Fallibly generates a fresh 256-bit key from the OS CSPRNG into `mlock`-protected memory.
    pub fn try_generate() -> io::Result<Self> {
        let mut raw = [0u8; CAPABILITY_SECRET_LEN];
        rand::rng().fill_bytes(&mut raw);
        Self::try_from_array(raw)
    }

    /// Fallibly wraps a 32-byte key into `mlock`-protected memory and zeroizes the stack copy.
    pub fn try_from_array(mut raw: [u8; CAPABILITY_SECRET_LEN]) -> io::Result<Self> {
        let vec = raw.to_vec();
        raw.zeroize();
        Ok(Self {
            buf: MlockedBuffer::new(vec)?,
        })
    }

    /// Returns a zeroize-on-drop [`CapabilitySecret`] copy for protocol signing/verification.
    pub fn to_capability_secret(
        &self,
    ) -> Result<CapabilitySecret, foreman_protocol::CapabilityError> {
        CapabilitySecret::from_slice(self.buf.as_bytes())
    }

    /// Returns the raw 32 key bytes for authorized `PeerRole::Relay` secret synchronization.
    pub fn as_bytes(&self) -> &[u8] {
        self.buf.as_bytes()
    }

    pub const fn is_mlocked(&self) -> bool {
        self.buf.is_mlocked()
    }
}

impl fmt::Debug for LockedCapabilitySecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LockedCapabilitySecret([REDACTED])")
    }
}

/// Errors produced when loading or validating secret files on disk.
#[derive(Debug, Error)]
pub enum SecretLoadError {
    #[error("failed to open secret file {path}: {source}")]
    OpenFailed {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("secret file {path} is not a regular file")]
    NotRegularFile { path: PathBuf },

    #[error("secret file {path} is owned by uid {actual_uid}, expected uid {expected_uid}")]
    WrongOwner {
        path: PathBuf,
        expected_uid: u32,
        actual_uid: u32,
    },

    #[error("secret file {path} has unsafe mode {actual_mode:04o}, required 0600")]
    UnsafeMode { path: PathBuf, actual_mode: u32 },

    #[error("secret file {path} resolves outside trusted broker home")]
    OutsideHome { path: PathBuf },

    #[error("secret file {path} has untrusted ancestor directory: {reason}")]
    UntrustedAncestor { path: PathBuf, reason: String },

    #[error("secret file {path} is empty or exceeds maximum size ({MAX_SECRET_FILE_BYTES} bytes)")]
    InvalidSize { path: PathBuf },

    #[error(
        "reviewer credential file {path} does not contain a valid JSON object of allowlisted non-empty credential strings"
    )]
    InvalidReviewerCredential { path: PathBuf },

    #[error("failed to allocate locked secret buffer for {path}: {source}")]
    AllocationFailed {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("failed to allocate locked capability secret buffer: {source}")]
    CapabilityAllocationFailed {
        #[source]
        source: io::Error,
    },
}

fn load_private_secret_file_inner(
    path: &Path,
    expected_uid: Option<u32>,
    broker_home: Option<&Path>,
    optional: bool,
) -> Result<Option<SecretBytes>, SecretLoadError> {
    let expected = expected_uid.unwrap_or_else(current_euid);
    let policy = TrustedFilePolicy::private_secret(expected)
        .optional(optional)
        .max_bytes(MAX_SECRET_FILE_BYTES)
        .confine_dir(broker_home);
    let mut raw = Zeroizing::new(Vec::new());
    let loaded = read_trusted_bytes_into(path, &policy, &mut raw).map_err(|err| match err {
        TrustedFileError::Io { path, source } => SecretLoadError::OpenFailed { path, source },
        TrustedFileError::NotRegularFile { path } => SecretLoadError::NotRegularFile { path },
        TrustedFileError::WrongOwner {
            path,
            expected_uid,
            actual_uid,
        } => SecretLoadError::WrongOwner {
            path,
            expected_uid,
            actual_uid,
        },
        TrustedFileError::UnsafeMode {
            path, actual_mode, ..
        } => SecretLoadError::UnsafeMode { path, actual_mode },
        TrustedFileError::OutsideConfineDir { path } => SecretLoadError::OutsideHome { path },
        TrustedFileError::InvalidSize { path, .. } => SecretLoadError::InvalidSize { path },
        TrustedFileError::UnsafePath { path, reason } => SecretLoadError::UntrustedAncestor {
            path,
            reason: reason.to_owned(),
        },
        TrustedFileError::Json { path, source } => SecretLoadError::OpenFailed {
            path,
            source: io::Error::new(io::ErrorKind::InvalidData, source),
        },
    })?;
    if !loaded {
        return Ok(None);
    }
    let secret = SecretBytes::new(std::mem::take(&mut *raw)).map_err(|source| {
        SecretLoadError::AllocationFailed {
            path: path.to_path_buf(),
            source,
        }
    })?;
    Ok(Some(secret))
}

/// Loads a private mode-0600 regular secret file using pinned ancestor directory validation
/// (`open_trusted_dir_chain`) and `openat(O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)`
/// into `mlock`-protected memory.
pub fn load_private_secret_file(
    path: &Path,
    expected_uid: Option<u32>,
    broker_home: Option<&Path>,
) -> Result<SecretBytes, SecretLoadError> {
    load_private_secret_file_inner(path, expected_uid, broker_home, false)?.ok_or_else(|| {
        SecretLoadError::InvalidSize {
            path: path.to_path_buf(),
        }
    })
}

/// Loads the optional mode-0600 JSON reviewer credential file into `mlock`-protected memory.
///
/// Accepts an absent file or empty `{}` object for subscription-logged-in reviewer accounts
/// (e.g., Codex or Antigravity OAuth). When entries are present, every key must belong to
/// [`ALLOWED_AI_CREDENTIAL_ENV`] and every value must be a non-empty string free of NUL/CR/LF.
pub fn load_reviewer_credential_file(
    path: &Path,
    expected_uid: Option<u32>,
    broker_home: Option<&Path>,
) -> Result<BTreeMap<String, SecretBytes>, SecretLoadError> {
    struct ZeroizingString(Zeroizing<String>);

    impl<'de> serde::Deserialize<'de> for ZeroizingString {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            String::deserialize(deserializer).map(|s| Self(Zeroizing::new(s)))
        }
    }

    struct CredMap(BTreeMap<String, Zeroizing<String>>);

    impl<'de> serde::Deserialize<'de> for CredMap {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            struct CredMapVisitor;

            impl<'de> serde::de::Visitor<'de> for CredMapVisitor {
                type Value = CredMap;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a JSON object of allowlisted credential strings")
                }

                fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
                where
                    A: serde::de::MapAccess<'de>,
                {
                    let mut out = BTreeMap::new();
                    while let Some((key, val)) = access.next_entry::<String, ZeroizingString>()? {
                        if out.contains_key(&key)
                            || !ALLOWED_AI_CREDENTIAL_ENV.contains(&key.as_str())
                            || val.0.trim().is_empty()
                            || val.0.contains(['\0', '\r', '\n'])
                        {
                            return Err(serde::de::Error::custom("invalid reviewer credential"));
                        }
                        out.insert(key, val.0);
                    }
                    Ok(CredMap(out))
                }
            }

            deserializer.deserialize_map(CredMapVisitor)
        }
    }

    let Some(raw) = load_private_secret_file_inner(path, expected_uid, broker_home, true)? else {
        return Ok(BTreeMap::new());
    };
    let CredMap(parsed) = serde_json::from_slice(raw.as_bytes()).map_err(|_| {
        SecretLoadError::InvalidReviewerCredential {
            path: path.to_path_buf(),
        }
    })?;
    let mut out = BTreeMap::new();
    for (key, mut val) in parsed {
        let secret = SecretBytes::try_from_string(std::mem::take(&mut *val)).map_err(|source| {
            SecretLoadError::AllocationFailed {
                path: path.to_path_buf(),
                source,
            }
        })?;
        out.insert(key, secret);
    }
    Ok(out)
}

/// Complete in-memory secret material held by `foreman-brokerd`.
pub struct BrokerSecrets {
    pub capability_secret: LockedCapabilitySecret,
    pub lanes_app_pem: Option<SecretBytes>,
    pub reviewer_app_pem: Option<SecretBytes>,
    pub qa_app_pem: Option<SecretBytes>,
    pub evidence_app_pem: Option<SecretBytes>,
    pub workflow_app_pem: Option<SecretBytes>,
    pub reviewer_credential_env: BTreeMap<String, SecretBytes>,
    control_plane_app_pem: Option<SecretBytes>,
}

impl BrokerSecrets {
    /// Fallibly creates an empty secret store with a freshly generated 256-bit capability secret.
    pub fn try_generate() -> io::Result<Self> {
        Ok(Self {
            capability_secret: LockedCapabilitySecret::try_generate()?,
            lanes_app_pem: None,
            reviewer_app_pem: None,
            qa_app_pem: None,
            evidence_app_pem: None,
            workflow_app_pem: None,
            reviewer_credential_env: BTreeMap::new(),
            control_plane_app_pem: None,
        })
    }

    pub fn with_control_plane_pem(mut self, control_plane_app_pem: Option<SecretBytes>) -> Self {
        self.control_plane_app_pem = control_plane_app_pem;
        self
    }

    /// Returns the loaded PEM key for `kind`, if present.
    pub(crate) fn pem_for(&self, kind: crate::traits::TokenKind) -> Option<&MlockedBuffer> {
        match kind {
            crate::traits::TokenKind::ControlPlane => self.control_plane_app_pem.as_ref(),
            crate::traits::TokenKind::Lane => self.lanes_app_pem.as_ref(),
            crate::traits::TokenKind::Reviewer => self.reviewer_app_pem.as_ref(),
            crate::traits::TokenKind::Qa => self.qa_app_pem.as_ref(),
            crate::traits::TokenKind::QaEvidenceWrite
            | crate::traits::TokenKind::QaEvidenceRead => self.evidence_app_pem.as_ref(),
            crate::traits::TokenKind::WorkflowPush | crate::traits::TokenKind::WorkflowMerge => {
                self.workflow_app_pem.as_ref()
            }
        }
    }

    /// Exports borrowed views of reviewer credential environment variables directly from
    /// `mlock`-protected buffers for an authorized `PeerRole::Reviewer` caller only.
    /// Never expose this to any other role.
    ///
    /// Returns an empty map when no env-based credential overrides are configured (valid for
    /// subscription-logged-in Codex or Antigravity reviewer accounts), or `None` if any stored
    /// credential contains invalid UTF-8.
    pub fn reviewer_credential_map(&self) -> Option<BTreeMap<&str, &str>> {
        let mut out = BTreeMap::new();
        for (k, v) in &self.reviewer_credential_env {
            let s = v.as_str().ok()?;
            out.insert(k.as_str(), s);
        }
        Some(out)
    }
}

impl fmt::Debug for BrokerSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrokerSecrets")
            .field("capability_secret", &self.capability_secret)
            .field("has_lanes_app_pem", &self.lanes_app_pem.is_some())
            .field("has_reviewer_app_pem", &self.reviewer_app_pem.is_some())
            .field(
                "has_control_plane_app_pem",
                &self.control_plane_app_pem.is_some(),
            )
            .field("has_qa_app_pem", &self.qa_app_pem.is_some())
            .field("has_evidence_app_pem", &self.evidence_app_pem.is_some())
            .field("has_workflow_app_pem", &self.workflow_app_pem.is_some())
            .field(
                "has_reviewer_credential",
                &!self.reviewer_credential_env.is_empty(),
            )
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_representations_never_leak_secret_bytes() {
        let pem = SecretBytes::try_from_string("SUPER_SECRET_PEM_MATERIAL_XYZ".to_owned()).unwrap();
        let cap = LockedCapabilitySecret::try_from_array([0xFE; CAPABILITY_SECRET_LEN]).unwrap();
        let mut creds = BTreeMap::new();
        creds.insert(
            "CLAUDE_CODE_OAUTH_TOKEN".to_owned(),
            SecretBytes::try_from_string("sk-ant-oat01-very-secret-token".to_owned()).unwrap(),
        );
        let store = BrokerSecrets {
            capability_secret: cap,
            lanes_app_pem: Some(pem),
            reviewer_app_pem: None,
            qa_app_pem: None,
            evidence_app_pem: None,
            workflow_app_pem: Some(
                SecretBytes::try_from_string("WORKFLOW_PEM_MATERIAL".to_owned()).unwrap(),
            ),
            reviewer_credential_env: creds,
            control_plane_app_pem: Some(
                SecretBytes::try_from_string("CONTROL_PEM_MATERIAL".to_owned()).unwrap(),
            ),
        };

        let rendered = format!("{store:?}");
        assert!(!rendered.contains("SUPER_SECRET_PEM_MATERIAL_XYZ"));
        assert!(!rendered.contains("CONTROL_PEM_MATERIAL"));
        assert!(!rendered.contains("WORKFLOW_PEM_MATERIAL"));
        assert!(!rendered.contains("sk-ant-oat01"));
        assert!(!rendered.contains("254")); // 0xFE
        assert!(!rendered.to_ascii_lowercase().contains("fe"));
        assert!(rendered.contains("REDACTED"));
    }

    #[test]
    fn mlocked_buffer_uses_dedicated_pages_so_dropping_one_secret_never_affects_sibling() {
        let page_size = os_page_size();
        let secret_a = MlockedBuffer::new(b"SECRET_ALPHA_MATERIAL_0123456789".to_vec()).unwrap();
        let secret_b = MlockedBuffer::new(b"SECRET_BRAVO_MATERIAL_9876543210".to_vec()).unwrap();

        assert_eq!(secret_a.ptr.addr().get() % page_size, 0);
        assert_eq!(secret_b.ptr.addr().get() % page_size, 0);
        assert_ne!(secret_a.ptr, secret_b.ptr);

        let b_was_locked = secret_b.is_mlocked();
        drop(secret_a);

        assert_eq!(secret_b.as_bytes(), b"SECRET_BRAVO_MATERIAL_9876543210");
        assert_eq!(secret_b.is_mlocked(), b_was_locked);
    }

    #[test]
    fn load_reviewer_credential_file_supports_allowlist_optional_absent_empty_and_fail_closed() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::TempDir::new().unwrap();
        let cred_path = dir.path().join("reviewer-cred.json");

        let absent = load_reviewer_credential_file(&cred_path, None, Some(dir.path()))
            .expect("absent reviewer credential file should succeed");
        assert!(absent.is_empty());
        let absent_nested = load_reviewer_credential_file(
            &dir.path().join("missing-sub/reviewer-cred.json"),
            None,
            Some(dir.path()),
        )
        .expect("absent nested file inside trusted home should succeed");
        assert!(absent_nested.is_empty());

        let outside = tempfile::TempDir::new().unwrap();
        assert!(matches!(
            load_reviewer_credential_file(
                &outside.path().join("reviewer-cred.json"),
                None,
                Some(dir.path())
            ),
            Err(SecretLoadError::OutsideHome { .. })
        ));
        assert!(matches!(
            load_reviewer_credential_file(
                &outside.path().join("missing-outside/reviewer-cred.json"),
                None,
                Some(dir.path())
            ),
            Err(SecretLoadError::OutsideHome { .. })
        ));

        std::fs::write(&cred_path, b"{}\n").unwrap();
        std::fs::set_permissions(&cred_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let empty = load_reviewer_credential_file(&cred_path, None, Some(dir.path()))
            .expect("empty JSON object should succeed");
        assert!(empty.is_empty());

        let payload = serde_json::json!({
            "CLAUDE_CODE_OAUTH_TOKEN": "sk-ant-secret",
            "GEMINI_API_KEY": "AIzaSy-secret-gemini",
            "AGY_ADC_AUTH": "true",
            "GOOGLE_CLOUD_PROJECT": "proj-123"
        });
        std::fs::write(&cred_path, serde_json::to_vec(&payload).unwrap()).unwrap();
        std::fs::set_permissions(&cred_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let loaded = load_reviewer_credential_file(&cred_path, None, Some(dir.path()))
            .expect("allowlisted credentials should load");
        assert_eq!(loaded.len(), 4);
        assert_eq!(
            loaded["GEMINI_API_KEY"].as_str().unwrap(),
            "AIzaSy-secret-gemini"
        );
        assert_eq!(loaded["AGY_ADC_AUTH"].as_str().unwrap(), "true");
        assert!(!format!("{loaded:?}").contains("AIzaSy-secret-gemini"));

        for bad_json in [
            r#"{"GITHUB_TOKEN":"ghs_secret_123"}"#,
            r#"{"PATH":"/tmp/evil"}"#,
            r#"{"LD_PRELOAD":"/tmp/evil.so"}"#,
            r#"{"gemini_api_key":"lowercase-not-allowed"}"#,
            r#"{"GEMINI_API_KEY":"first","GEMINI_API_KEY":"second"}"#,
            r#"{"GEMINI_API_KEY":"","GEMINI_API_KEY":"valid"}"#,
            r#"{"GEMINI_API_KEY":""}"#,
            r#"{"GEMINI_API_KEY":"   "}"#,
            r#"{"GEMINI_API_KEY":"line1\nline2"}"#,
            r#"{"GEMINI_API_KEY":"has\u0000nul"}"#,
            r#"{"GEMINI_API_KEY":123}"#,
            r#"{"GEMINI_API_KEY":null}"#,
            r#"["GEMINI_API_KEY"]"#,
            r#"{not-json"#,
        ] {
            std::fs::write(&cred_path, bad_json.as_bytes()).unwrap();
            std::fs::set_permissions(&cred_path, std::fs::Permissions::from_mode(0o600)).unwrap();
            let err = load_reviewer_credential_file(&cred_path, None, Some(dir.path()))
                .expect_err(&format!("expected failure for {bad_json}"));
            assert!(!err.to_string().contains("ghs_secret_123"));
            assert!(!err.to_string().contains("lowercase-not-allowed"));
        }

        std::fs::write(&cred_path, b"").unwrap();
        std::fs::set_permissions(&cred_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(
            load_reviewer_credential_file(&cred_path, None, Some(dir.path())),
            Err(SecretLoadError::InvalidSize { .. })
        ));

        std::fs::write(&cred_path, b"{}").unwrap();
        std::fs::set_permissions(&cred_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_reviewer_credential_file(&cred_path, None, Some(dir.path())).is_err());

        std::fs::set_permissions(&cred_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let sym = dir.path().join("sym-cred.json");
        std::os::unix::fs::symlink(&cred_path, &sym).unwrap();
        assert!(load_reviewer_credential_file(&sym, None, Some(dir.path())).is_err());

        let dangling = dir.path().join("dangling-cred.json");
        std::os::unix::fs::symlink(dir.path().join("does-not-exist.json"), &dangling).unwrap();
        assert!(load_reviewer_credential_file(&dangling, None, Some(dir.path())).is_err());
    }

    #[test]
    fn mlocked_buffer_new_returns_error_on_overflow_and_mmap_failure_without_panicking() {
        let empty = MlockedBuffer::new(Vec::new()).expect("empty buffer succeeds");
        assert!(empty.as_bytes().is_empty());

        let zero_page = MlockedBuffer::new_with_page_size(b"secret".to_vec(), 0)
            .expect_err("zero page size must return Err");
        assert_eq!(zero_page.kind(), io::ErrorKind::InvalidInput);

        let overflow = MlockedBuffer::new_with_page_size(b"secret_overflow".to_vec(), usize::MAX)
            .expect_err("length rounding overflow must return Err");
        assert_eq!(overflow.kind(), io::ErrorKind::InvalidInput);

        let isize_overflow =
            MlockedBuffer::new_with_page_size(b"x".to_vec(), (isize::MAX as usize) + 1)
                .expect_err("alloc_len > isize::MAX must return Err");
        assert_eq!(isize_overflow.kind(), io::ErrorKind::InvalidInput);

        #[cfg(target_pointer_width = "64")]
        {
            let mmap_err =
                MlockedBuffer::new_with_page_size(b"secret_mmap_fail".to_vec(), 1usize << 60)
                    .expect_err("impossible mmap size must return Err rather than panic");
            assert!(mmap_err.raw_os_error().is_some());
        }
    }
}
