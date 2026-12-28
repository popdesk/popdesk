//! Encrypts secrets with Windows, so only this user on this PC can read them.

use anyhow::Result;
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};

pub fn seal(secret: &[u8]) -> Result<Vec<u8>> {
    with_windows(secret, true)
}

pub fn unseal(sealed: &[u8]) -> Result<Vec<u8>> {
    with_windows(sealed, false)
}

fn with_windows(data: &[u8], protect: bool) -> Result<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        let quiet = CRYPTPROTECT_UI_FORBIDDEN;
        if protect {
            CryptProtectData(&input, None, None, None, None, quiet, &mut output)?;
        } else {
            CryptUnprotectData(&input, None, None, None, None, quiet, &mut output)?;
        }
        let result = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(Some(HLOCAL(output.pbData.cast())));
        Ok(result)
    }
}
