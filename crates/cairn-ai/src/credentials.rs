//! API-key storage.
//!
//! The key lives in the operating system's own vault: Windows Credential
//! Manager, protected by DPAPI for the signed-in user, or the macOS Keychain.
//! Cairn itself does not keep a key in `AiConfig`, on disk, or in logs. It is
//! read only when the supervised DSH child is (re)started and handed to that
//! process over its stdin; the child necessarily holds it while the model
//! client is alive, but it is never written by Cairn.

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
        save_to(CREDENTIAL_TARGET, key)
    }
}

pub fn delete() -> Result<(), String> {
    delete_target(CREDENTIAL_TARGET)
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

    pub(super) fn load_key() -> Option<String> {
        read_blob(CREDENTIAL_TARGET).map(|bytes| String::from_utf8_lossy(&bytes).to_string())
    }

    pub(super) fn has_stored_key() -> bool {
        read_blob(CREDENTIAL_TARGET)
            .map(|bytes| !bytes.is_empty())
            .unwrap_or(false)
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
use win::{delete_target, has_stored_key, load_key, save_to};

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

    pub(super) fn load_key() -> Option<String> {
        generic_password(PasswordOptions::new_generic_password(
            CREDENTIAL_TARGET,
            ACCOUNT,
        ))
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).to_string())
        .filter(|key| !key.is_empty())
    }

    pub(super) fn has_stored_key() -> bool {
        load_key().is_some()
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
use mac::{delete_target, has_stored_key, load_key, save_to};

#[cfg(not(any(windows, target_os = "macos")))]
fn save_to(_target: &str, _key: &str) -> Result<(), String> {
    Err("secure key storage is currently implemented for Windows and macOS".into())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn load_key() -> Option<String> {
    None
}

#[cfg(not(any(windows, target_os = "macos")))]
fn has_stored_key() -> bool {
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
}
