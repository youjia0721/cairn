//! Whether a dynamic component's code is the code the user meant to run.
//!
//! The loaders answer "what can this code reach". This module answers a
//! different question that no sandbox can: "is this the file the publisher
//! shipped". They are independent — a `.wasm` module can be perfectly contained
//! and still be somebody else's code — so both have to be answered, and neither
//! may be inferred from the other.
//!
//! Two mechanisms, because the two module formats support different ones:
//!
//! * **Authenticode** for `.dll`. Windows can tell us whether the PE image is
//!   signed and whether the chain reaches a trusted root, and it will hand back
//!   the signer's display name. This is the same machinery the OS uses for
//!   drivers and installers, so a publisher that signs software already has a
//!   certificate that works here.
//! * **SHA-256 pinning** for `.wasm`. There is no Authenticode for WebAssembly
//!   and no OS-level publisher identity for it, so the only honest option is to
//!   name the exact bytes. A pinned hash is not a publisher identity: it says
//!   "this file, not another one", and it has to be updated when the component
//!   is.
//!
//! ## Policy
//!
//! `extensions/trust.json` next to the manifests:
//!
//! ```json
//! {
//!   "allow_unsigned": false,
//!   "publishers": ["Acme Software Ltd"],
//!   "sha256": ["3f0c…"]
//! }
//! ```
//!
//! With no file the policy is **strict**: a dynamic component must be signed by
//! a trusted chain (any publisher) or carry a pinned hash. That default is
//! deliberate. A `.dll` in a data directory is arbitrary code with the user's
//! full rights; requiring the user to write down one line to allow it is the
//! smallest possible acknowledgement that they meant to.
//!
//! `publishers` narrows "any trusted signer" to a specific set of display
//! names. It is a convenience for the common case, not a security boundary
//! against a determined attacker — display names are not unique. When that
//! matters, pin hashes.

use std::fmt;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::host::ExtError;

/// How a component's code was authenticated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustKind {
    /// The file's SHA-256 is listed in `trust.json`.
    Sha256Pinned,
    /// Authenticode signature, chain trusted by the OS.
    Signed,
    /// No signature and no pin, but the policy allows unsigned modules.
    UnsignedAllowed,
}

#[derive(Clone, Debug)]
pub struct TrustVerdict {
    pub kind: TrustKind,
    /// Signer display name, when Authenticode supplied one.
    pub signer: Option<String>,
}

impl TrustVerdict {
    /// Short, precise text for the Extensions panel.
    pub fn label(&self) -> String {
        match self.kind {
            TrustKind::Sha256Pinned => "sha256 pinned".into(),
            TrustKind::Signed => match &self.signer {
                Some(name) => format!("signed · {name}"),
                None => "signed".into(),
            },
            TrustKind::UnsignedAllowed => "unsigned (allowed by trust.json)".into(),
        }
    }
}

impl fmt::Display for TrustVerdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label())
    }
}

/// What the OS says about a PE image's signature.
#[derive(Debug)]
pub enum Signature {
    /// Signed and the chain verifies.
    Valid { signer: Option<String> },
    /// No signature at all.
    Absent,
    /// A signature is present but the OS will not vouch for it.
    Invalid(String),
}

/// The policy in force for one extensions directory.
#[derive(Clone, Debug)]
pub struct TrustPolicy {
    allow_unsigned: bool,
    publishers: Vec<String>,
    sha256: Vec<String>,
    source: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyFile {
    #[serde(default)]
    allow_unsigned: bool,
    #[serde(default)]
    publishers: Vec<String>,
    #[serde(default)]
    sha256: Vec<String>,
}

impl TrustPolicy {
    /// Strict: signed by a trusted chain, or hash-pinned. No file, no exception.
    pub fn strict() -> TrustPolicy {
        TrustPolicy {
            allow_unsigned: false,
            publishers: Vec::new(),
            sha256: Vec::new(),
            source: None,
        }
    }

    /// Accept anything. Only for tests and for the in-process builtins, which
    /// never reach this module in the first place.
    pub fn allow_all() -> TrustPolicy {
        TrustPolicy {
            allow_unsigned: true,
            publishers: Vec::new(),
            sha256: Vec::new(),
            source: Some(PathBuf::from("<allow_all>")),
        }
    }

    /// Read `trust.json` from `dir`. A missing file is strict, not an error; a
    /// malformed one is an error, because silently falling back to a different
    /// policy is exactly the failure this module exists to prevent.
    pub fn load(dir: &Path) -> Result<TrustPolicy, String> {
        let path = dir.join("trust.json");
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(TrustPolicy {
                    source: Some(path),
                    ..TrustPolicy::strict()
                });
            }
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        let file: PolicyFile = serde_json::from_str(crate::manifest::strip_bom(&text))
            .map_err(|error| format!("{}: invalid trust policy: {error}", path.display()))?;
        for (index, hash) in file.sha256.iter().enumerate() {
            if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!(
                    "{}: sha256[{index}] is not a 64-character hex digest",
                    path.display()
                ));
            }
        }
        Ok(TrustPolicy {
            allow_unsigned: file.allow_unsigned,
            publishers: file.publishers,
            sha256: file.sha256.into_iter().map(|h| h.to_ascii_lowercase()).collect(),
            source: Some(path),
        })
    }

    /// Where the policy came from, for diagnostics and the error text.
    pub fn source(&self) -> Option<&Path> {
        self.source.as_deref()
    }

    pub fn allows_unsigned(&self) -> bool {
        self.allow_unsigned
    }

    /// Check a native module: pin, then Authenticode, then the unsigned escape.
    pub fn check_native(&self, path: &Path) -> Result<TrustVerdict, ExtError> {
        let digest = sha256_file(path)?;
        if self.is_pinned(&digest) {
            return Ok(TrustVerdict {
                kind: TrustKind::Sha256Pinned,
                signer: None,
            });
        }
        match verify_authenticode(path) {
            Signature::Valid { signer } => {
                if self.publishers.is_empty()
                    || signer
                        .as_deref()
                        .is_some_and(|name| self.publishers.iter().any(|p| p.eq_ignore_ascii_case(name)))
                {
                    Ok(TrustVerdict {
                        kind: TrustKind::Signed,
                        signer,
                    })
                } else {
                    Err(ExtError::Failed(format!(
                        "{}: signed by {}, which is not in the `publishers` list of {}",
                        path.display(),
                        signer.unwrap_or_else(|| "an unnamed certificate".into()),
                        self.describe_source()
                    )))
                }
            }
            Signature::Invalid(reason) if !self.allow_unsigned => Err(ExtError::Failed(format!(
                "{}: signature rejected ({reason}). {}",
                path.display(),
                self.remediation()
            ))),
            Signature::Invalid(_) | Signature::Absent => {
                if self.allow_unsigned {
                    Ok(TrustVerdict {
                        kind: TrustKind::UnsignedAllowed,
                        signer: None,
                    })
                } else {
                    Err(ExtError::Failed(format!(
                        "{}: unsigned. {}",
                        path.display(),
                        self.remediation()
                    )))
                }
            }
        }
    }

    /// Check a WASM module. There is no Authenticode for WebAssembly, so a
    /// module is pinned or it is allowed by policy; "signed" is not on offer and
    /// pretending otherwise would be worse than saying so.
    pub fn check_wasm(&self, path: &Path) -> Result<TrustVerdict, ExtError> {
        let digest = sha256_file(path)?;
        if self.is_pinned(&digest) {
            return Ok(TrustVerdict {
                kind: TrustKind::Sha256Pinned,
                signer: None,
            });
        }
        if self.allow_unsigned {
            return Ok(TrustVerdict {
                kind: TrustKind::UnsignedAllowed,
                signer: None,
            });
        }
        Err(ExtError::Failed(format!(
            "{}: not pinned. WebAssembly has no Authenticode signature, so a module is \
             accepted by pinning its SHA-256 (got {digest}) in {}.",
            path.display(),
            self.describe_source()
        )))
    }

    fn is_pinned(&self, digest: &str) -> bool {
        self.sha256
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(digest))
    }

    fn describe_source(&self) -> String {
        match &self.source {
            Some(path) => path.display().to_string(),
            None => "trust.json".to_string(),
        }
    }

    fn remediation(&self) -> String {
        format!(
            "Add its SHA-256 to `sha256` in {}, or set \"allow_unsigned\": true to accept \
             unsigned components from this directory.",
            self.describe_source()
        )
    }
}

fn sha256_file(path: &Path) -> Result<String, ExtError> {
    let bytes = std::fs::read(path).map_err(|error| {
        ExtError::Failed(format!("{}: cannot read module for hashing: {error}", path.display()))
    })?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

/// SHA-256 of an arbitrary byte slice, lowercase hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

// ---------------------------------------------------------------------------
// Platform: Windows Authenticode
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod authenticode {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use super::Signature;

    const WTD_UI_NONE: u32 = 2;
    const WTD_REVOKE_NONE: u32 = 0;
    const WTD_CHOICE_FILE: u32 = 1;
    const WTD_STATEACTION_VERIFY: u32 = 1;
    const WTD_STATEACTION_CLOSE: u32 = 2;
    /// Do not go to the network for revocation data. A component that is
    /// offline, or on a captive portal, must not turn into a startup hang: the
    /// chain is checked against the local cache and that is the end of it.
    const WTD_CACHE_ONLY_URL_RETRIEVAL: u32 = 0x0000_1000;
    const WTD_REVOCATION_CHECK_NONE: u32 = 0x0000_0010;

    const TRUST_E_NOSIGNATURE: i32 = -2146762496; // 0x800B0100
    const TRUST_E_SUBJECT_FORM_UNKNOWN: i32 = -2146762749; // 0x800B0003
    const TRUST_E_PROVIDER_UNKNOWN: i32 = -2146762751; // 0x800B0001

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    /// `WINTRUST_ACTION_GENERIC_VERIFY_V2`.
    const ACTION_GENERIC_VERIFY_V2: Guid = Guid {
        data1: 0x00AA_C56B,
        data2: 0xCD44,
        data3: 0x11D0,
        data4: [0x8C, 0xC2, 0x00, 0xC0, 0x4F, 0xC2, 0x95, 0xEE],
    };

    #[repr(C)]
    struct WinTrustFileInfo {
        cb_struct: u32,
        file_path: *const u16,
        file: *mut c_void,
        known_subject: *mut Guid,
    }

    #[repr(C)]
    struct WinTrustData {
        cb_struct: u32,
        policy_callback: *mut c_void,
        sip_client: *mut c_void,
        ui_choice: u32,
        revocation_checks: u32,
        union_choice: u32,
        file: *mut WinTrustFileInfo,
        state_action: u32,
        state_data: *mut c_void,
        url_reference: *const u16,
        prov_flags: u32,
        ui_context: u32,
        signature_settings: *mut c_void,
    }

    /// First two fields of `CRYPT_PROVIDER_CERT`; `pCert` is all we need, and
    /// the structure is only ever read, never written.
    #[repr(C)]
    struct CryptProviderCert {
        cb_struct: u32,
        cert: *mut c_void,
    }

    const CERT_NAME_SIMPLE_DISPLAY_TYPE: u32 = 4;

    #[link(name = "wintrust")]
    unsafe extern "system" {
        fn WinVerifyTrust(window: *mut c_void, action: *mut Guid, data: *mut c_void) -> i32;
        fn WTHelperProvDataFromStateData(state: *mut c_void) -> *mut c_void;
        fn WTHelperGetProvSignerFromChain(
            data: *mut c_void,
            index: u32,
            counter_signer: i32,
            counter_signer_index: u32,
        ) -> *mut c_void;
        fn WTHelperGetProvCertFromChain(signer: *mut c_void, index: u32) -> *mut c_void;
    }

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CertGetNameStringW(
            cert: *const c_void,
            name_type: u32,
            flags: u32,
            type_parameter: *const c_void,
            out: *mut u16,
            out_chars: u32,
        ) -> u32;
    }

    pub fn verify(path: &Path) -> Signature {
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        let mut file_info = WinTrustFileInfo {
            cb_struct: std::mem::size_of::<WinTrustFileInfo>() as u32,
            file_path: wide.as_ptr(),
            file: std::ptr::null_mut(),
            known_subject: std::ptr::null_mut(),
        };
        let mut data = WinTrustData {
            cb_struct: std::mem::size_of::<WinTrustData>() as u32,
            policy_callback: std::ptr::null_mut(),
            sip_client: std::ptr::null_mut(),
            ui_choice: WTD_UI_NONE,
            revocation_checks: WTD_REVOKE_NONE,
            union_choice: WTD_CHOICE_FILE,
            file: &mut file_info,
            state_action: WTD_STATEACTION_VERIFY,
            state_data: std::ptr::null_mut(),
            url_reference: std::ptr::null(),
            prov_flags: WTD_CACHE_ONLY_URL_RETRIEVAL | WTD_REVOCATION_CHECK_NONE,
            ui_context: 0,
            signature_settings: std::ptr::null_mut(),
        };

        let mut action = ACTION_GENERIC_VERIFY_V2;
        let status = unsafe {
            WinVerifyTrust(
                std::ptr::null_mut(),
                &mut action,
                &mut data as *mut WinTrustData as *mut c_void,
            )
        };

        let outcome = if status == 0 {
            Signature::Valid {
                signer: read_signer(data.state_data),
            }
        } else if status == TRUST_E_NOSIGNATURE
            || status == TRUST_E_SUBJECT_FORM_UNKNOWN
            || status == TRUST_E_PROVIDER_UNKNOWN
        {
            Signature::Absent
        } else {
            Signature::Invalid(format!("WinVerifyTrust returned 0x{:08X}", status as u32))
        };

        // The state handle owns a chain context; closing it is mandatory, and
        // must happen after the signer name has been copied out.
        data.state_action = WTD_STATEACTION_CLOSE;
        unsafe {
            WinVerifyTrust(
                std::ptr::null_mut(),
                &mut action,
                &mut data as *mut WinTrustData as *mut c_void,
            );
        }
        outcome
    }

    fn read_signer(state: *mut c_void) -> Option<String> {
        if state.is_null() {
            return None;
        }
        unsafe {
            let data = WTHelperProvDataFromStateData(state);
            if data.is_null() {
                return None;
            }
            let signer = WTHelperGetProvSignerFromChain(data, 0, 0, 0);
            if signer.is_null() {
                return None;
            }
            let provider_cert = WTHelperGetProvCertFromChain(signer, 0);
            if provider_cert.is_null() {
                return None;
            }
            let cert = (*(provider_cert as *const CryptProviderCert)).cert;
            if cert.is_null() {
                return None;
            }
            let needed = CertGetNameStringW(
                cert,
                CERT_NAME_SIMPLE_DISPLAY_TYPE,
                0,
                std::ptr::null(),
                std::ptr::null_mut(),
                0,
            );
            if needed <= 1 {
                return None;
            }
            let mut buffer = vec![0u16; needed as usize];
            let written = CertGetNameStringW(
                cert,
                CERT_NAME_SIMPLE_DISPLAY_TYPE,
                0,
                std::ptr::null(),
                buffer.as_mut_ptr(),
                needed,
            );
            if written <= 1 {
                return None;
            }
            buffer.truncate(written as usize - 1);
            Some(String::from_utf16_lossy(&buffer))
        }
    }
}

/// Whether `path` carries an embedded Authenticode signature the OS trusts.
///
/// Note the word *embedded*: a PE signed only through a catalog (several inbox
/// Windows binaries are) reports [`Signature::Absent`] here, because the
/// question asked is about the file, not about a system catalogue. Components
/// signed the normal way — `signtool sign /a` — are embedded, so this is the
/// right question for this use.
#[cfg(windows)]
pub fn verify_authenticode(path: &Path) -> Signature {
    authenticode::verify(path)
}

#[cfg(not(windows))]
pub fn verify_authenticode(_path: &Path) -> Signature {
    Signature::Invalid("Authenticode is only implemented on Windows".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_policy_file_is_strict_not_permissive() {
        let dir = std::env::temp_dir().join("cairn-trust-missing");
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::remove_file(dir.join("trust.json"));
        let policy = TrustPolicy::load(&dir).expect("missing file is not an error");
        assert!(!policy.allows_unsigned());
    }

    #[test]
    fn a_malformed_policy_file_is_an_error() {
        let dir = std::env::temp_dir().join("cairn-trust-bad");
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(dir.join("trust.json"), "{ allow_unsigned: true }").expect("write");
        assert!(TrustPolicy::load(&dir).is_err());
        let _ = std::fs::remove_file(dir.join("trust.json"));
    }

    #[test]
    fn a_byte_order_mark_does_not_disable_the_policy() {
        // The release script and PowerShell both like writing BOMs. Treating one
        // as a syntax error would silently drop the pin and fall back to strict,
        // which looks like "the component is untrusted" rather than "the policy
        // is unreadable".
        let dir = std::env::temp_dir().join("cairn-trust-bom");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let pin = "3a77cd7f13b022915257649190db2c3826e8c5a92a5b4b924f7af5b91faca702";
        std::fs::write(
            dir.join("trust.json"),
            format!("\u{feff}{{ \"sha256\": [\"{pin}\"] }}"),
        )
        .expect("write");
        let policy = TrustPolicy::load(&dir).expect("BOM is a prefix, not syntax");
        assert!(policy.is_pinned(pin), "the pin must survive the BOM");
        let _ = std::fs::remove_file(dir.join("trust.json"));
    }

    #[test]
    fn a_short_hash_in_the_policy_is_rejected_at_load() {
        let dir = std::env::temp_dir().join("cairn-trust-short-hash");
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(dir.join("trust.json"), r#"{"sha256": ["abc"]}"#).expect("write");
        let error = TrustPolicy::load(&dir).expect_err("a truncated digest is a typo");
        assert!(error.contains("64-character"), "{error}");
        let _ = std::fs::remove_file(dir.join("trust.json"));
    }

    #[test]
    fn a_pinned_hash_is_accepted_and_a_different_one_is_not() {
        let dir = std::env::temp_dir().join("cairn-trust-pin");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let module = dir.join("module.wasm");
        std::fs::write(&module, b"\0asm\x01\0\0\0").expect("write module");
        let digest = sha256_hex(b"\0asm\x01\0\0\0");

        std::fs::write(
            dir.join("trust.json"),
            format!(r#"{{"sha256": ["{}"]}}"#, digest.to_uppercase()),
        )
        .expect("write policy");
        let policy = TrustPolicy::load(&dir).expect("valid policy");
        let verdict = policy.check_wasm(&module).expect("pinned module is accepted");
        assert_eq!(verdict.kind, TrustKind::Sha256Pinned);

        std::fs::write(
            dir.join("trust.json"),
            r#"{"sha256": ["0000000000000000000000000000000000000000000000000000000000000000"]}"#,
        )
        .expect("write policy");
        let policy = TrustPolicy::load(&dir).expect("valid policy");
        let error = policy.check_wasm(&module).expect_err("a different file is not the same file");
        assert!(error.to_string().contains(&digest), "the error shows the actual digest: {error}");
        let _ = std::fs::remove_file(dir.join("trust.json"));
    }

    /// Real Authenticode against a file Windows itself ships. This is the only
    /// way to know the FFI layout is right; a mock would test the mock.
    #[cfg(windows)]
    #[test]
    fn a_system_binary_verifies_and_an_unsigned_one_does_not() {
        let system = Path::new(r"C:\Windows\System32\kernel32.dll");
        if !system.is_file() {
            eprintln!("skipped: no {}", system.display());
            return;
        }
        match verify_authenticode(system) {
            Signature::Valid { signer } => {
                let signer = signer.expect("a valid signature carries a display name");
                assert!(!signer.is_empty(), "the display name is not empty");
                println!("verified {system:?} signed by {signer}");
            }
            other => panic!("a Windows system binary should verify, got {other:?}"),
        }

        let dir = std::env::temp_dir().join("cairn-trust-unsigned");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let fake = dir.join("unsigned.exe");
        std::fs::write(&fake, b"not a PE file, and certainly not signed").expect("write");
        match verify_authenticode(&fake) {
            Signature::Absent | Signature::Invalid(_) => {}
            Signature::Valid { .. } => panic!("an unsigned file must not verify"),
        }
    }
}

