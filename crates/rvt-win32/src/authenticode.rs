use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::ffi::c_void;
use std::path::Path;
use windows::core::{w, GUID, PCWSTR};
use windows::Win32::Foundation::{GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Security::Cryptography::{
    CertAddEncodedCertificateToStore, CertCloseStore, CertFindCertificateInStore,
    CertFreeCertificateContext, CertGetCertificateContextProperty, CertNameToStrW, CertOpenStore,
    CryptMsgClose, CryptMsgGetParam, CryptQueryObject, CERT_CONTEXT, CERT_FIND_SHA1_HASH,
    CERT_FIND_SUBJECT_CERT, CERT_INFO, CERT_OPEN_STORE_FLAGS,
    CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED_EMBED, CERT_QUERY_CONTENT_TYPE, CERT_QUERY_ENCODING_TYPE,
    CERT_QUERY_FORMAT_FLAG_BINARY, CERT_QUERY_FORMAT_TYPE, CERT_QUERY_OBJECT_FILE,
    CERT_SHA1_HASH_PROP_ID, CERT_STORE_ADD_USE_EXISTING, CERT_STORE_OPEN_EXISTING_FLAG,
    CERT_STORE_PROV_SYSTEM_W, CERT_STORE_READONLY_FLAG, CERT_SYSTEM_STORE_CURRENT_USER_ID,
    CERT_SYSTEM_STORE_LOCAL_MACHINE_ID, CERT_SYSTEM_STORE_LOCATION_SHIFT, CERT_X500_NAME_STR,
    CMSG_SIGNER_INFO, CMSG_SIGNER_INFO_PARAM, CRYPT_INTEGER_BLOB, HCERTSTORE,
    PKCS_7_ASN_ENCODING, X509_ASN_ENCODING,
};
use windows::Win32::Security::WinTrust::{
    WinVerifyTrust, WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0,
    WINTRUST_DATA_UICONTEXT, WINTRUST_FILE_INFO, WTD_CACHE_ONLY_URL_RETRIEVAL, WTD_CHOICE_FILE,
    WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE,
};

use crate::to_wide_null;

const CERT_SYSTEM_STORE_CURRENT_USER: u32 =
    CERT_SYSTEM_STORE_CURRENT_USER_ID << CERT_SYSTEM_STORE_LOCATION_SHIFT;
const CERT_SYSTEM_STORE_LOCAL_MACHINE: u32 =
    CERT_SYSTEM_STORE_LOCAL_MACHINE_ID << CERT_SYSTEM_STORE_LOCATION_SHIFT;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AuthenticodeInfo {
    pub signed: bool,
    pub valid: bool,
    pub verify_status: u32,
    pub subject: Option<String>,
    pub issuer: Option<String>,
    pub thumbprint: Option<String>,
    pub trusted_publisher: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrustPublisherOutcome {
    pub info: AuthenticodeInfo,
    pub added_to_trusted_publisher: bool,
    pub skipped_reason: Option<String>,
}

struct ExtractedSignerCert {
    der_bytes: Vec<u8>,
    subject: String,
    issuer: String,
    thumbprint_hex: String,
    thumbprint_bytes: Vec<u8>,
}

pub fn inspect_authenticode_signature(path: &Path) -> Result<AuthenticodeInfo> {
    if !path.exists() {
        return Err(anyhow!("File does not exist: {}", path.display()));
    }
    let path_w = to_wide_null(path.as_os_str());
    let Some(cert) = extract_signer_cert(&path_w) else {
        return Ok(AuthenticodeInfo::default());
    };

    let (valid, verify_status) = verify_file_signature(&path_w);
    let trusted_publisher = is_thumbprint_in_trusted_publishers(&cert.thumbprint_bytes);

    Ok(AuthenticodeInfo {
        signed: true,
        valid,
        verify_status,
        subject: Some(cert.subject),
        issuer: Some(cert.issuer),
        thumbprint: Some(cert.thumbprint_hex),
        trusted_publisher,
    })
}

pub fn ensure_trusted_publisher_from_file(path: &Path) -> Result<TrustPublisherOutcome> {
    if !path.exists() {
        return Err(anyhow!("File does not exist: {}", path.display()));
    }
    let path_w = to_wide_null(path.as_os_str());
    let Some(cert) = extract_signer_cert(&path_w) else {
        return Ok(TrustPublisherOutcome {
            info: AuthenticodeInfo::default(),
            added_to_trusted_publisher: false,
            skipped_reason: Some("not_signed".to_string()),
        });
    };

    let (valid, verify_status) = verify_file_signature(&path_w);
    let mut trusted = is_thumbprint_in_trusted_publishers(&cert.thumbprint_bytes);
    let mut info = AuthenticodeInfo {
        signed: true,
        valid,
        verify_status,
        subject: Some(cert.subject),
        issuer: Some(cert.issuer),
        thumbprint: Some(cert.thumbprint_hex),
        trusted_publisher: trusted,
    };

    if !valid {
        return Ok(TrustPublisherOutcome {
            info,
            added_to_trusted_publisher: false,
            skipped_reason: Some(format!("invalid_signature:0x{verify_status:08x}")),
        });
    }

    if trusted {
        return Ok(TrustPublisherOutcome {
            info,
            added_to_trusted_publisher: false,
            skipped_reason: None,
        });
    }

    add_cert_to_current_user_trusted_publisher(&cert.der_bytes)?;
    trusted = is_thumbprint_in_trusted_publishers(&cert.thumbprint_bytes);
    info.trusted_publisher = trusted;

    Ok(TrustPublisherOutcome {
        info,
        added_to_trusted_publisher: true,
        skipped_reason: None,
    })
}

fn verify_file_signature(path_w: &[u16]) -> (bool, u32) {
    unsafe {
        let mut file_info = WINTRUST_FILE_INFO {
            cbStruct: std::mem::size_of::<WINTRUST_FILE_INFO>() as u32,
            pcwszFilePath: PCWSTR(path_w.as_ptr()),
            hFile: HANDLE::default(),
            pgKnownSubject: std::ptr::null_mut(),
        };

        let mut trust_data = WINTRUST_DATA {
            cbStruct: std::mem::size_of::<WINTRUST_DATA>() as u32,
            pPolicyCallbackData: std::ptr::null_mut(),
            pSIPClientData: std::ptr::null_mut(),
            dwUIChoice: WTD_UI_NONE,
            fdwRevocationChecks: WTD_REVOKE_NONE,
            dwUnionChoice: WTD_CHOICE_FILE,
            Anonymous: WINTRUST_DATA_0 {
                pFile: &mut file_info,
            },
            dwStateAction: WTD_STATEACTION_VERIFY,
            hWVTStateData: HANDLE::default(),
            pwszURLReference: windows::core::PWSTR::null(),
            dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL,
            dwUIContext: WINTRUST_DATA_UICONTEXT(0),
            pSignatureSettings: std::ptr::null_mut(),
        };

        let mut action: GUID = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        let status = WinVerifyTrust(
            windows::Win32::Foundation::HWND(INVALID_HANDLE_VALUE.0),
            &mut action,
            (&mut trust_data as *mut WINTRUST_DATA).cast(),
        );

        trust_data.dwStateAction = WTD_STATEACTION_CLOSE;
        let _ = WinVerifyTrust(
            windows::Win32::Foundation::HWND(INVALID_HANDLE_VALUE.0),
            &mut action,
            (&mut trust_data as *mut WINTRUST_DATA).cast(),
        );

        let code = status as u32;
        (status == 0, code)
    }
}

fn extract_signer_cert(path_w: &[u16]) -> Option<ExtractedSignerCert> {
    unsafe {
        let mut encoding = CERT_QUERY_ENCODING_TYPE::default();
        let mut content_type = CERT_QUERY_CONTENT_TYPE::default();
        let mut format_type = CERT_QUERY_FORMAT_TYPE::default();
        let mut hstore = HCERTSTORE::default();
        let mut hmsg: *mut c_void = std::ptr::null_mut();

        let ok = CryptQueryObject(
            CERT_QUERY_OBJECT_FILE,
            path_w.as_ptr().cast(),
            CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED_EMBED,
            CERT_QUERY_FORMAT_FLAG_BINARY,
            0,
            Some(&mut encoding),
            Some(&mut content_type),
            Some(&mut format_type),
            Some(&mut hstore),
            Some(&mut hmsg),
            None,
        );
        if ok.is_err() || hstore.is_invalid() || hmsg.is_null() {
            if !hstore.is_invalid() {
                let _ = CertCloseStore(hstore, 0);
            }
            if !hmsg.is_null() {
                let _ = CryptMsgClose(Some(hmsg));
            }
            return None;
        }

        let result = (|| -> Option<ExtractedSignerCert> {
            let mut signer_info_size: u32 = 0;
            if CryptMsgGetParam(
                hmsg,
                CMSG_SIGNER_INFO_PARAM,
                0,
                None,
                &mut signer_info_size,
            )
            .is_err()
                || signer_info_size == 0
            {
                return None;
            }

            let mut signer_buf = vec![0u8; signer_info_size as usize];
            if CryptMsgGetParam(
                hmsg,
                CMSG_SIGNER_INFO_PARAM,
                0,
                Some(signer_buf.as_mut_ptr().cast()),
                &mut signer_info_size,
            )
            .is_err()
            {
                return None;
            }

            let signer_info = &*(signer_buf.as_ptr() as *const CMSG_SIGNER_INFO);
            let mut cert_info: CERT_INFO = std::mem::zeroed();
            cert_info.Issuer = signer_info.Issuer;
            cert_info.SerialNumber = signer_info.SerialNumber;

            let cert_ctx = CertFindCertificateInStore(
                hstore,
                X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
                0,
                CERT_FIND_SUBJECT_CERT,
                Some((&cert_info as *const CERT_INFO).cast()),
                None,
            );
            if cert_ctx.is_null() {
                return None;
            }

            let extracted = read_cert_context(cert_ctx);
            let _ = CertFreeCertificateContext(Some(cert_ctx));
            extracted
        })();

        let _ = CertCloseStore(hstore, 0);
        let _ = CryptMsgClose(Some(hmsg));
        result
    }
}

unsafe fn read_cert_context(cert_ctx: *const CERT_CONTEXT) -> Option<ExtractedSignerCert> {
    let ctx = &*cert_ctx;
    if ctx.pbCertEncoded.is_null() || ctx.cbCertEncoded == 0 || ctx.pCertInfo.is_null() {
        return None;
    }
    let der_bytes =
        std::slice::from_raw_parts(ctx.pbCertEncoded, ctx.cbCertEncoded as usize).to_vec();

    let mut hash_len: u32 = 0;
    let _ = CertGetCertificateContextProperty(cert_ctx, CERT_SHA1_HASH_PROP_ID, None, &mut hash_len);
    if hash_len == 0 {
        return None;
    }
    let mut hash_bytes = vec![0u8; hash_len as usize];
    if CertGetCertificateContextProperty(
        cert_ctx,
        CERT_SHA1_HASH_PROP_ID,
        Some(hash_bytes.as_mut_ptr().cast()),
        &mut hash_len,
    )
    .is_err()
    {
        return None;
    }
    hash_bytes.truncate(hash_len as usize);
    let thumbprint_hex: String = hash_bytes.iter().map(|b| format!("{b:02X}")).collect();

    let info = &*ctx.pCertInfo;
    let subject = cert_name_to_string(&info.Subject);
    let issuer = cert_name_to_string(&info.Issuer);

    Some(ExtractedSignerCert {
        der_bytes,
        subject,
        issuer,
        thumbprint_hex,
        thumbprint_bytes: hash_bytes,
    })
}

unsafe fn cert_name_to_string(blob: &CRYPT_INTEGER_BLOB) -> String {
    let needed = CertNameToStrW(X509_ASN_ENCODING, blob, CERT_X500_NAME_STR, None);
    if needed <= 1 {
        return String::new();
    }
    let mut buf = vec![0u16; needed as usize];
    let written = CertNameToStrW(X509_ASN_ENCODING, blob, CERT_X500_NAME_STR, Some(&mut buf));
    if written <= 1 {
        return String::new();
    }
    let len = (written as usize).saturating_sub(1);
    String::from_utf16_lossy(&buf[..len])
}

fn is_thumbprint_in_trusted_publishers(thumbprint_bytes: &[u8]) -> bool {
    check_system_store_for_thumbprint(CERT_SYSTEM_STORE_CURRENT_USER, thumbprint_bytes)
        || check_system_store_for_thumbprint(CERT_SYSTEM_STORE_LOCAL_MACHINE, thumbprint_bytes)
}

fn check_system_store_for_thumbprint(location_flag: u32, thumbprint_bytes: &[u8]) -> bool {
    unsafe {
        let store = match CertOpenStore(
            CERT_STORE_PROV_SYSTEM_W,
            CERT_QUERY_ENCODING_TYPE::default(),
            None,
            CERT_OPEN_STORE_FLAGS(location_flag)
                | CERT_STORE_OPEN_EXISTING_FLAG
                | CERT_STORE_READONLY_FLAG,
            Some(w!("TrustedPublisher").as_ptr().cast()),
        ) {
            Ok(s) if !s.is_invalid() => s,
            _ => return false,
        };
        let found = find_thumbprint_in_store(store, thumbprint_bytes);
        let _ = CertCloseStore(store, 0);
        found
    }
}

unsafe fn find_thumbprint_in_store(store: HCERTSTORE, thumbprint_bytes: &[u8]) -> bool {
    let mut hash_copy = thumbprint_bytes.to_vec();
    let blob = CRYPT_INTEGER_BLOB {
        cbData: hash_copy.len() as u32,
        pbData: hash_copy.as_mut_ptr(),
    };
    let found = CertFindCertificateInStore(
        store,
        X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
        0,
        CERT_FIND_SHA1_HASH,
        Some((&blob as *const CRYPT_INTEGER_BLOB).cast()),
        None,
    );
    if !found.is_null() {
        let _ = CertFreeCertificateContext(Some(found));
        true
    } else {
        false
    }
}

fn add_cert_to_current_user_trusted_publisher(der_bytes: &[u8]) -> Result<()> {
    unsafe {
        let store = CertOpenStore(
            CERT_STORE_PROV_SYSTEM_W,
            CERT_QUERY_ENCODING_TYPE::default(),
            None,
            CERT_OPEN_STORE_FLAGS(CERT_SYSTEM_STORE_CURRENT_USER),
            Some(w!("TrustedPublisher").as_ptr().cast()),
        )
        .map_err(|e| anyhow!("CertOpenStore(CurrentUser\\TrustedPublisher) failed: {e}"))?;

        let add_res = CertAddEncodedCertificateToStore(
            store,
            X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
            der_bytes,
            CERT_STORE_ADD_USE_EXISTING,
            None,
        );
        let _ = CertCloseStore(store, 0);
        add_res.map_err(|e| {
            anyhow!(
                "CertAddEncodedCertificateToStore(TrustedPublisher) failed: {e} (last error {:?})",
                GetLastError()
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Security::Cryptography::CERT_STORE_PROV_MEMORY;

    #[test]
    fn unsigned_file_is_reported_and_never_trusted() {
        let tmp = std::env::temp_dir().join(format!(
            "rvt-unsigned-test-{}.bin",
            std::process::id()
        ));
        std::fs::write(&tmp, b"not a signed pe binary").unwrap();
        let outcome = ensure_trusted_publisher_from_file(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);

        assert!(!outcome.info.signed);
        assert!(!outcome.info.valid);
        assert!(!outcome.added_to_trusted_publisher);
        assert_eq!(outcome.skipped_reason.as_deref(), Some("not_signed"));
    }

    #[test]
    fn inspects_real_signed_windows_binary_and_imports_to_memory_store() {
        let candidates = [
            Path::new(r"C:\Program Files\Autodesk\Revit 2024\Revit.exe"),
            Path::new(r"C:\Program Files\dotnet\dotnet.exe"),
            Path::new(r"C:\Program Files\GitHub CLI\gh.exe"),
            Path::new(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"),
            Path::new(r"C:\Windows\explorer.exe"),
        ];
        let mut tested = false;
        for cand in candidates {
            if !cand.exists() {
                continue;
            }
            let path_w = to_wide_null(cand.as_os_str());
            if let Some(cert) = extract_signer_cert(&path_w) {
                let info = inspect_authenticode_signature(cand).unwrap();
                eprintln!(
                    "Verified signed binary {}: subject={:?} thumbprint={:?} valid={} trusted={}",
                    cand.display(),
                    info.subject,
                    info.thumbprint,
                    info.valid,
                    info.trusted_publisher
                );
                assert!(info.signed);
                assert!(
                    info.valid,
                    "Expected {} to validate via WinVerifyTrust (status=0x{:08x})",
                    cand.display(),
                    info.verify_status
                );
                assert_eq!(info.thumbprint.as_deref().map(str::len), Some(40));
                assert!(!cert.subject.is_empty());

                unsafe {
                    let mem_store = CertOpenStore(
                        CERT_STORE_PROV_MEMORY,
                        CERT_QUERY_ENCODING_TYPE::default(),
                        None,
                        CERT_OPEN_STORE_FLAGS(0),
                        None,
                    )
                    .unwrap();
                    assert!(!find_thumbprint_in_store(mem_store, &cert.thumbprint_bytes));
                    CertAddEncodedCertificateToStore(
                        mem_store,
                        X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
                        &cert.der_bytes,
                        CERT_STORE_ADD_USE_EXISTING,
                        None,
                    )
                    .unwrap();
                    assert!(find_thumbprint_in_store(mem_store, &cert.thumbprint_bytes));
                    let _ = CertCloseStore(mem_store, 0);
                }
                tested = true;
                break;
            }
        }
        assert!(tested, "Expected at least one embedded-signed Windows binary to be inspected");
    }
}
