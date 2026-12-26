//! API-key storage.
//!
//! The key lives in the operating system's own vault: Windows Credential
//! Manager, protected by DPAPI for the signed-in user, or the macOS Keychain.
//! On Windows a second copy is kept encrypted with the same user-scoped DPAPI
//! next to the AI configuration (`api-key.dpapi`); when the Credential Manager
//! entry is missing (reinstall, profile cleanup, a vault reset that keeps the
//! profile) it is restored from that backup. The key is never mixed into
//! `AiConfig`, project files or logs. It is read only when the supervised DSH
//! child is (re)started and handed to that process over its stdin; the child
//! necessarily holds it while the model client is alive.

pub const CREDENTIAL_TARGET: &str = "Cairn/AI/deepseek-api-key";

fn environment_key() -> Option<String> {
    std::env::var("DEEPSEEK_API_KEY")
        .or_else(|_| std::env::var("CAIRN_AI_API_KEY"))
        .ok()
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
}

pub fn load() -> Option<String> {
    load_key().or_else(environment_key)
}

pub fn has_key() -> bool {
    has_stored_key() || environment_key().is_some()
}

/// Whether a key exists in the OS vault (as opposed to an environment variable).
pub fn has_stored() -> bool {
    has_stored_key()
}

pub fn has_environment() -> bool {
    environment_key().is_some()
}

pub fn save(key: &str) -> Result<(), String> {
    let key = key.trim();
    if key.is_empty() {
        delete()
    } else {
        save_to(CREDENTIAL_TARGET, key)?;
        // The vault stays the source of truth; the DPAPI backup only lets a
        // later start restore an entry that went missing.
        let _ = backup_write(key);
        Ok(())
    }
}

pub fn delete() -> Result<(), String> {
    let result = delete_target(CREDENTIAL_TARGET);
    let _ = backup_remove();
    result
}

/// Read the vault, falling back to the DPAPI backup and repairing the vault
/// when the backup still decrypts.
fn load_key() -> Option<String> {
    if let Some(key) = vault_load() {
        if !key.is_empty() {
            return Some(key);
        }
    }
    let key = backup_read()?;
    if key.is_empty() {
        return None;
    }
    let _ = save_to(CREDENTIAL_TARGET, &key);
    Some(key)
}

fn has_stored_key() -> bool {
    vault_has_key() || backup_read().is_some_and(|key| !key.is_empty())
}

#[cfg(windows)]
mod win {
    use super::CREDENTIAL_TARGET;
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::{null, null_mut};

    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    struct CredentialW {
        flags: u32,
        kind: u32,
        target_name: *const u16,
        comment: *const u16,
        last_written: FileTime,
        blob_size: u32,
        blob: *mut u8,
        persist: u32,
        attribute_count: u32,
        attributes: *mut c_void,
        target_alias: *const u16,
        user_name: *const u16,
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn CredWriteW(credential: *const CredentialW, flags: u32) -> i32;
        fn CredReadW(
            target: *const u16,
            kind: u32,
            flags: u32,
            credential: *mut *mut CredentialW,
        ) -> i32;
        fn CredDeleteW(target: *const u16, kind: u32, flags: u32) -> i32;
        fn CredFree(buffer: *mut c_void);
    }

    const CRED_TYPE_GENERIC: u32 = 1;
    const CRED_PERSIST_LOCAL_MACHINE: u32 = 2;
    const ERROR_NOT_FOUND: i32 = 1168;

    fn wide(value: &str) -> Vec<u16> {
        std::ffi::OsStr::new(value)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    pub(super) fn save_to(target: &str, key: &str) -> Result<(), String> {
        let target = wide(target);
        let username = wide("Cairn");
        let mut blob = key.as_bytes().to_vec();
        let credential = CredentialW {
            flags: 0,
            kind: CRED_TYPE_GENERIC,
            target_name: target.as_ptr(),
            comment: null(),
            last_written: FileTime { low: 0, high: 0 },
            blob_size: blob.len() as u32,
            blob: blob.as_mut_ptr(),
            persist: CRED_PERSIST_LOCAL_MACHINE,
            attribute_count: 0,
            attributes: null_mut(),
            target_alias: null(),
            user_name: username.as_ptr(),
        };
        // SAFETY: all pointers in `credential` refer to live buffers for the
        // duration of the call; the OS copies the blob before returning.
        let ok = unsafe { CredWriteW(&credential, 0) };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(())
    }

    pub(super) fn vault_load() -> Option<String> {
        read_blob(CREDENTIAL_TARGET).map(|bytes| String::from_utf8_lossy(&bytes).to_string())
    }

    pub(super) fn vault_has_key() -> bool {
        read_blob(CREDENTIAL_TARGET)
            .map(|bytes| !bytes.is_empty())
            .unwrap_or(false)
    }

    const BACKUP_FILE: &str = "api-key.dpapi";
    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            p_data_in: *const DataBlob,
            sz_data_descr: *const u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            p_data_in: *const DataBlob,
            ppsz_data_descr: *mut *mut u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    fn backup_path() -> std::path::PathBuf {
        crate::runtime::ai_root().join(BACKUP_FILE)
    }

    fn protect(key: &str) -> Result<Vec<u8>, String> {
        let mut bytes = key.as_bytes().to_vec();
        let input = DataBlob {
            cb_data: bytes.len() as u32,
            pb_data: bytes.as_mut_ptr(),
        };
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: null_mut(),
        };
        // SAFETY: `input` points to a live buffer for the call; on success the
        // OS allocates `output.pb_data`, which LocalFree releases below.
        let ok = unsafe {
            CryptProtectData(
                &input,
                null(),
                null(),
                null_mut(),
                null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        // SAFETY: CryptProtectData filled `output` with an OS allocation.
        let data = unsafe {
            let data = if output.pb_data.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(output.pb_data, output.cb_data as usize).to_vec()
            };
            LocalFree(output.pb_data as *mut c_void);
            data
        };
        Ok(data)
    }

    fn unprotect(blob: &[u8]) -> Result<Vec<u8>, String> {
        let mut bytes = blob.to_vec();
        let input = DataBlob {
            cb_data: bytes.len() as u32,
            pb_data: bytes.as_mut_ptr(),
        };
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: null_mut(),
        };
        // SAFETY: `input` points to a live buffer; the OS copies its output
        // into a new allocation released with LocalFree.
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                null_mut(),
                null(),
                null_mut(),
                null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        // SAFETY: CryptUnprotectData filled `output` with an OS allocation.
        let data = unsafe {
            let data = if output.pb_data.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(output.pb_data, output.cb_data as usize).to_vec()
            };
            LocalFree(output.pb_data as *mut c_void);
            data
        };
        Ok(data)
    }

    pub(super) fn backup_write_at(path: &std::path::Path, key: &str) -> Result<(), String> {
        let data = protect(key)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let temp = path.with_extension("dpapi.tmp");
        std::fs::write(&temp, &data).map_err(|error| error.to_string())?;
        std::fs::rename(&temp, path).map_err(|error| error.to_string())
    }

    pub(super) fn backup_read_at(path: &std::path::Path) -> Option<String> {
        let raw = std::fs::read(path).ok()?;
        if raw.is_empty() {
            return None;
        }
        let bytes = unprotect(&raw).ok()?;
        let key = String::from_utf8_lossy(&bytes).trim().to_string();
        if key.is_empty() {
            None
        } else {
            Some(key)
        }
    }

    pub(super) fn backup_write(key: &str) -> Result<(), String> {
        backup_write_at(&backup_path(), key)
    }

    pub(super) fn backup_read() -> Option<String> {
        backup_read_at(&backup_path())
    }

    pub(super) fn backup_remove() -> Result<(), String> {
        match std::fs::remove_file(backup_path()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }

    pub(super) fn read_blob(target: &str) -> Option<Vec<u8>> {
        let target = wide(target);
        let mut credential: *mut CredentialW = null_mut();
        // SAFETY: `credential` is a valid out-pointer; on success the OS owns
        // the allocation until CredFree.
        let ok = unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) };
        if ok == 0 || credential.is_null() {
            return None;
        }
        // SAFETY: CredReadW returned a valid CREDENTIALW pointer.
        let bytes = unsafe {
            let credential = &*credential;
            if credential.blob.is_null() || credential.blob_size == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(credential.blob, credential.blob_size as usize).to_vec()
            }
        };
        // SAFETY: the pointer came from CredReadW and is freed exactly once.
        unsafe { CredFree(credential as *mut c_void) };
        Some(bytes)
    }

    pub(super) fn delete_target(target: &str) -> Result<(), String> {
        let target = wide(target);
        // SAFETY: target is a valid null-terminated UTF-16 string.
        let ok = unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) };
        if ok == 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_NOT_FOUND) {
                return Ok(());
            }
            return Err(error.to_string());
        }
        Ok(())
    }
}

#[cfg(windows)]
use win::{delete_target, save_to};

#[cfg(windows)]
use win::{backup_read, backup_remove, backup_write, vault_has_key, vault_load};

#[cfg(not(windows))]
fn backup_write(_key: &str) -> Result<(), String> {
    Ok(())
}

#[cfg(not(windows))]
fn backup_read() -> Option<String> {
    None
}

#[cfg(not(windows))]
fn backup_remove() -> Result<(), String> {
    Ok(())
}

#[cfg(target_os = "macos")]
mod mac {
    use super::CREDENTIAL_TARGET;
    use security_framework::passwords::{
        PasswordOptions, delete_generic_password, generic_password, set_generic_password,
    };

    /// The account name inside the generic-password item. The service is the
    /// credential target, so `security find-generic-password -s Cairn/AI/...`
    /// shows exactly one entry, as the Credential Manager target does.
    const ACCOUNT: &str = "api-key";

    /// `errSecItemNotFound`: deleting a key that is not there is a success.
    const ITEM_NOT_FOUND: i32 = -25300;

    pub(super) fn save_to(target: &str, key: &str) -> Result<(), String> {
        set_generic_password(target, ACCOUNT, key.as_bytes())
            .map_err(|error| format!("cannot store the API key in the Keychain: {error}"))
    }

    pub(super) fn vault_load() -> Option<String> {
        generic_password(PasswordOptions::new_generic_password(
            CREDENTIAL_TARGET,
            ACCOUNT,
        ))
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).to_string())
        .filter(|key| !key.is_empty())
    }

    pub(super) fn vault_has_key() -> bool {
        vault_load().is_some()
    }

    pub(super) fn delete_target(target: &str) -> Result<(), String> {
        match delete_generic_password(target, ACCOUNT) {
            Ok(()) => Ok(()),
            Err(error) if error.code() == ITEM_NOT_FOUND => Ok(()),
            Err(error) => Err(format!(
                "cannot delete the API key from the Keychain: {error}"
            )),
        }
    }
}

#[cfg(target_os = "macos")]
use mac::{delete_target, save_to};

#[cfg(target_os = "macos")]
use mac::{vault_has_key, vault_load};

#[cfg(not(any(windows, target_os = "macos")))]
fn save_to(_target: &str, _key: &str) -> Result<(), String> {
    Err("secure key storage is currently implemented for Windows and macOS".into())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn vault_load() -> Option<String> {
    None
}

#[cfg(not(any(windows, target_os = "macos")))]
fn vault_has_key() -> bool {
    false
}

#[cfg(not(any(windows, target_os = "macos")))]
fn delete_target(_target: &str) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn credential_round_trip_uses_a_separate_target() {
        let target = format!("Cairn/AI/test-{}", std::process::id());
        let key = "sk-test-not-a-real-key";
        save_to(&target, key).expect("save test credential");
        assert_eq!(load_key_for(&target).as_deref(), Some(key));
        delete_target(&target).expect("delete test credential");
        assert_eq!(load_key_for(&target), None);
    }

    #[cfg(windows)]
    fn load_key_for(target: &str) -> Option<String> {
        // The production reader hard-codes its target; the test helper reaches
        // the same Win32 path through the private module.
        win::read_blob(target).map(|bytes| String::from_utf8_lossy(&bytes).to_string())
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_backup_is_encrypted_and_round_trips() {
        let path = std::env::temp_dir().join(format!(
            "cairn-dpapi-backup-{}.bin",
            std::process::id()
        ));
        let key = "sk-test-dpapi-backup-not-a-real-key";
        win::backup_write_at(&path, key).expect("write DPAPI backup");
        let raw = std::fs::read(&path).expect("read DPAPI backup");
        assert!(
            !raw.windows(key.len()).any(|window| window == key.as_bytes()),
            "the backup must not contain the key in clear text"
        );
        assert_eq!(win::backup_read_at(&path).as_deref(), Some(key));
        let missing = path.with_extension("missing");
        assert_eq!(win::backup_read_at(&missing), None);
        std::fs::remove_file(&path).ok();
    }
}
