//! PlayReady licenses for Apple Music keys through Windows' content decryption module.
//!
//! Apple's AES-CTR streams carry a bare CENC key id; we wrap it in a PlayReady header, let the
//! system module build the SOAP challenge, and post it to Apple's license endpoint with
//! `key-system: com.microsoft.playready`. The module keeps the key; we never see it.

use crate::apple::{cache_dir, Client};
use crate::fatal::{check_token, Call};
use prestissimo_media::win::playready::{self, SessionEvent};
use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use windows::core::w;
use windows::Win32::Media::MediaFoundation::{IMFContentDecryptionModule, IMFContentDecryptionModuleSession};

/// PlayReady's protection system id, big-endian as a PSSH box carries it.
const PLAYREADY_SYSTEM_ID: [u8; 16] = [
    0x9a, 0x04, 0xf0, 0x79, 0x98, 0x40, 0x42, 0x86, 0xab, 0x92, 0xe6, 0x5b, 0xe0, 0x88, 0x5f, 0x95,
];
const LICENSE_URL: &str =
    "https://play.itunes.apple.com/WebObjects/MZPlay.woa/wa/acquireWebPlaybackLicense";

pub struct Drm {
    pub cdm: IMFContentDecryptionModule,
}

// SAFETY: the content decryption module is a free-threaded Media Foundation object and every
// engine thread joins the multithreaded apartment (`ensure_com`) before touching it, so worker
// threads may license keys on it concurrently with playback.
unsafe impl Send for Drm {}
unsafe impl Sync for Drm {}

/// A licensed key: keep it alive while its track plays.
pub struct License {
    pub session: IMFContentDecryptionModuleSession,
}

impl Drop for License {
    fn drop(&mut self) {
        // SAFETY: closing our own session.
        let _ = unsafe { self.session.Close() };
    }
}

impl Drm {
    /// Opens the system PlayReady module (software security level, the one this PC supports).
    pub fn open() -> Result<Drm> {
        let store = cache_dir().join("cdm");
        let cdm = playready::create(playready::RECOMMENDATION, false, "prestissimo", &store)
            .context("opening Windows' PlayReady module")?;
        Ok(Drm { cdm })
    }

    /// Licenses one key: challenge from the module, license from Apple, key usable.
    pub fn license(&self, client: &Client, adam_id: &str, key_id: &[u8; 16], key_uri: &str) -> Result<License> {
        let (tx, rx) = mpsc::channel();
        let session = playready::session(&self.cdm, tx).context("PlayReady session")?;
        let pssh = pssh_box(&PLAYREADY_SYSTEM_ID, &playready_object(key_id));
        // SAFETY: a plain call; the init data lives across it.
        unsafe { session.GenerateRequest(w!("cenc"), &pssh) }.context("GenerateRequest")?;
        let message = loop {
            match rx.recv_timeout(Duration::from_secs(15)) {
                Ok(SessionEvent::Message("license-request", b)) => break b,
                Ok(_) => continue,
                Err(e) => bail!("no license request from the module ({e})"),
            }
        };
        let challenge = soap_challenge(&message)?;
        let lic = client.license(adam_id, key_uri, &challenge).map_err(|e| check_token(e, Call::License))?;
        // SAFETY: a plain call; the response lives across it.
        unsafe { session.Update(&lic) }.context("the module rejected Apple's license")?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let statuses = playready::key_statuses(&session).unwrap_or_default();
            if statuses.iter().any(|(_, s)| *s == "usable") {
                return Ok(License { session });
            }
            if let Some((_, s)) = statuses.iter().find(|(_, s)| *s != "status-pending") {
                bail!("key status {s}");
            }
            if Instant::now() > deadline {
                bail!("key not usable within 5 s");
            }
            let _ = rx.recv_timeout(Duration::from_millis(5));
        }
    }
}

/// The base64 SOAP challenge inside the module's EME message (UTF-16LE XML).
fn soap_challenge(message: &[u8]) -> Result<String> {
    let words: Vec<u16> = message.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    let xml = String::from_utf16_lossy(&words);
    let start = xml.find("<Challenge").and_then(|i| xml[i..].find('>').map(|j| i + j + 1));
    let end = xml.find("</Challenge>");
    match (start, end) {
        (Some(s), Some(e)) if s < e => {
            let b64 = xml[s..e].trim().to_string();
            B64.decode(&b64).map_err(|_| anyhow!("challenge is not base64"))?;
            Ok(b64)
        }
        _ => bail!("no <Challenge> in the module's message"),
    }
}

/// A PlayReady Object (WRMHEADER v4.0, AES-CTR) for a CENC key id. PlayReady stores the key id
/// as a little-endian GUID, so its first three fields are byte-swapped.
pub fn playready_object(kid: &[u8; 16]) -> Vec<u8> {
    let mut g = *kid;
    g[0..4].reverse();
    g[4..6].reverse();
    g[6..8].reverse();
    let xml = format!(
        "<WRMHEADER xmlns=\"http://schemas.microsoft.com/DRM/2007/03/PlayReadyHeader\" version=\"4.0.0.0\">\
         <DATA><PROTECTINFO><KEYLEN>16</KEYLEN><ALGID>AESCTR</ALGID></PROTECTINFO><KID>{}</KID>\
         <LA_URL>{LICENSE_URL}</LA_URL></DATA></WRMHEADER>",
        B64.encode(g)
    );
    let rec: Vec<u8> = xml.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let total = (10 + rec.len()) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // one record
    out.extend_from_slice(&1u16.to_le_bytes()); // type 1: rights management header
    out.extend_from_slice(&(rec.len() as u16).to_le_bytes());
    out.extend_from_slice(&rec);
    out
}

/// A version-0 PSSH box.
pub fn pssh_box(system_id: &[u8; 16], data: &[u8]) -> Vec<u8> {
    let size = (32 + data.len()) as u32;
    let mut out = Vec::with_capacity(size as usize);
    out.extend_from_slice(&size.to_be_bytes());
    out.extend_from_slice(b"pssh");
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(system_id);
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playready_header_swaps_guid_fields_and_sizes_correctly() {
        let kid = [0, 0, 0, 0, 0x41, 0x70, 0x0f, 0xc4, 0, 0x1d, 0xc9, 0x11, 0x8e, 0x77, 0x47, 0x95];
        let pro = playready_object(&kid);
        assert_eq!(u32::from_le_bytes(pro[0..4].try_into().unwrap()) as usize, pro.len());
        let words: Vec<u16> = pro[10..].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        let xml = String::from_utf16(&words).unwrap();
        // The probe's verified value for this key id.
        assert!(xml.contains("<KID>AAAAAHBBxA8AHckRjndHlQ==</KID>"), "{xml}");
        let pssh = pssh_box(&PLAYREADY_SYSTEM_ID, &pro);
        assert_eq!(&pssh[4..8], b"pssh");
        assert_eq!(u32::from_be_bytes(pssh[0..4].try_into().unwrap()) as usize, pssh.len());
    }

    #[test]
    fn extracts_the_soap_challenge() {
        let xml = "<PlayReadyKeyMessage type=\"LicenseAcquisition\"><LicenseAcquisition Version=\"1\">\
                   <Challenge encoding=\"base64encoded\">PHNvYXA+</Challenge></LicenseAcquisition></PlayReadyKeyMessage>";
        let msg: Vec<u8> = xml.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(soap_challenge(&msg).unwrap(), "PHNvYXA+");
        assert!(soap_challenge(b"\0\0").is_err());
    }
}
