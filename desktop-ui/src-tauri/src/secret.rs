//! Keeps the proxy password out of the database as readable text.
//!
//! Windows encrypts it with DPAPI, tied to the user's Windows account: a
//! copied database, or another user on the PC, cannot read it. Linux has no
//! equivalent that is always present (a keyring service may not be running),
//! so there the database file is private to the user instead (see `Db::open`).
#![cfg_attr(not(windows), allow(dead_code))]

/// Split "scheme://user:pass@host" into the URL without its password, and the
/// password. None when the URL carries no password.
pub fn split_password(url: &str) -> Option<(String, String)> {
    let start = url.find("://").map_or(0, |i| i + 3);
    let end = url[start..].find('/').map_or(url.len(), |i| start + i);
    let at = start + url[start..end].rfind('@')?;
    let colon = start + url[start..at].find(':')?;
    let password = &url[colon + 1..at];
    (!password.is_empty()).then(|| {
        (
            format!("{}{}", &url[..colon], &url[at..]),
            password.to_string(),
        )
    })
}

/// Undo `split_password`.
pub fn join_password(url: &str, password: &str) -> String {
    let start = url.find("://").map_or(0, |i| i + 3);
    let end = url[start..].find('/').map_or(url.len(), |i| start + i);
    match url[start..end].rfind('@') {
        Some(i) => format!("{}:{password}{}", &url[..start + i], &url[start + i..]),
        None => url.to_string(),
    }
}

#[cfg(windows)]
pub fn encrypt(plain: &str) -> Result<String, String> {
    use windows::Win32::Security::Cryptography::{
        CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };
    let input = blob(plain.as_bytes());
    let mut out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: `input` points at `plain`, which outlives the call; on success
    // Windows allocates `out`, which `take` copies and frees.
    unsafe {
        CryptProtectData(
            &input,
            windows::core::PCWSTR::null(),
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        )
        .map_err(|e| format!("Windows could not encrypt the proxy password: {e}"))?;
        Ok(take(out).iter().map(|b| format!("{b:02x}")).collect())
    }
}

/// None if the text is damaged, or was encrypted by another account or PC.
#[cfg(windows)]
pub fn decrypt(hex: &str) -> Option<String> {
    use windows::Win32::Security::Cryptography::{
        CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };
    if hex.is_empty() || hex.len() % 2 != 0 || !hex.is_ascii() {
        return None;
    }
    let bytes: Vec<u8> = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
        .collect::<Option<_>>()?;
    let input = blob(&bytes);
    let mut out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: as in `encrypt`.
    unsafe {
        CryptUnprotectData(
            &input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        )
        .ok()?;
        String::from_utf8(take(out)).ok()
    }
}

#[cfg(windows)]
fn blob(bytes: &[u8]) -> windows::Win32::Security::Cryptography::CRYPT_INTEGER_BLOB {
    windows::Win32::Security::Cryptography::CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr() as *mut u8,
    }
}

/// Copy a buffer Windows allocated, then free it.
#[cfg(windows)]
unsafe fn take(out: windows::Win32::Security::Cryptography::CRYPT_INTEGER_BLOB) -> Vec<u8> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    if out.pbData.is_null() {
        return Vec::new();
    }
    let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
    let _ = LocalFree(Some(HLOCAL(out.pbData as _)));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_splits_and_joins_back_exactly() {
        for (url, bare, pass) in [
            ("http://bob:s3cret@proxy:8080", "http://bob@proxy:8080", "s3cret"),
            ("socks5://bob:a:b@c@h:1080/", "socks5://bob@h:1080/", "a:b@c"),
            ("bob:pw@proxy:8080", "bob@proxy:8080", "pw"),
            ("http://:pw@proxy", "http://@proxy", "pw"),
        ] {
            assert_eq!(split_password(url), Some((bare.into(), pass.into())), "{url}");
            assert_eq!(join_password(bare, pass), url);
        }
        for url in ["", "http://proxy:8080", "socks5://bob@proxy:1080", "http://h/a:b@c"] {
            assert_eq!(split_password(url), None, "{url}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn encryption_round_trips_and_rejects_damage() {
        let e = encrypt("pä:ss").unwrap();
        assert_eq!(decrypt(&e).as_deref(), Some("pä:ss"));
        assert_eq!(decrypt("00ff"), None);
        assert_eq!(decrypt("zz"), None);
        assert_eq!(decrypt(""), None);
    }
}
