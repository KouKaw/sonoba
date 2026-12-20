//! Store the optional key outside config.json, under the current Windows user.
use std::{io, ptr, slice};
use windows_sys::Win32::Foundation::ERROR_NOT_FOUND;
use windows_sys::Win32::Security::Credentials::{
    CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CredDeleteW, CredFree, CredReadW,
    CredWriteW,
};

const TARGET: &str = "Sonoba.ExternalTranslation.ApiKey";
const ERROR: &str = "External API: could not access Windows Credential Manager.";
const MAX_BLOB: usize = 2560;

fn target() -> Vec<u16> {
    TARGET.encode_utf16().chain([0]).collect()
}

fn missing(error: &io::Error) -> bool {
    error.raw_os_error() == Some(ERROR_NOT_FOUND as i32)
}

pub fn read() -> Result<Option<(String, String)>, String> {
    let mut raw = ptr::null_mut();
    let target = target();
    if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut raw) } == 0 {
        return if missing(&io::Error::last_os_error()) { Ok(None) } else { Err(ERROR.into()) };
    }
    // The OS owns this allocation until CredFree. Copy only the matching record format.
    let result = unsafe {
        let credential = &*raw;
        let len = credential.CredentialBlobSize as usize;
        if len == 0 || len > MAX_BLOB || credential.CredentialBlob.is_null() {
            None
        } else {
            std::str::from_utf8(slice::from_raw_parts(credential.CredentialBlob, len))
                .ok().and_then(|value| value.split_once('\n'))
                .filter(|(endpoint, key)| !endpoint.is_empty() && !key.is_empty())
                .map(|(endpoint, key)| (endpoint.to_owned(), key.to_owned()))
        }
    };
    unsafe { CredFree(raw.cast()) };
    result.map(Some).ok_or_else(|| ERROR.into())
}

pub fn write(endpoint: &str, key: &str) -> Result<(), String> {
    crate::external_api::checked_key(endpoint, key)?;
    let mut blob = format!("{endpoint}\n{key}").into_bytes();
    if blob.len() > MAX_BLOB {
        return Err("External API: the base URL and key are too long to save.".into());
    }
    let mut target = target();
    let mut user = [b'S' as u16, b'o' as u16, b'n' as u16, b'o' as u16, b'b' as u16, b'a' as u16, 0];
    // All remaining fields are zero/null (no attributes, comment or alias).
    let mut credential: CREDENTIALW = unsafe { std::mem::zeroed() };
    credential.Type = CRED_TYPE_GENERIC;
    credential.TargetName = target.as_mut_ptr();
    credential.CredentialBlob = blob.as_mut_ptr();
    credential.CredentialBlobSize = blob.len() as u32;
    credential.Persist = CRED_PERSIST_LOCAL_MACHINE;
    credential.UserName = user.as_mut_ptr();
    if unsafe { CredWriteW(&credential, 0) } == 0 { Err(ERROR.into()) } else { Ok(()) }
}

pub fn delete() -> Result<(), String> {
    if unsafe { CredDeleteW(target().as_ptr(), CRED_TYPE_GENERIC, 0) } != 0
        || missing(&io::Error::last_os_error())
    {
        Ok(())
    } else {
        Err(ERROR.into())
    }
}
