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

// SAFETY: the session is a free-threaded Media Foundation object and every engine thread joins
// the multithreaded apartment (`ensure_com`) before touching it: a live radio track's streamer
// licenses the keys its stream moves on to and hands them to the track that keeps them.
unsafe impl Send for License {}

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
        let pssh = pssh_box(&PLAYREADY_SYSTEM_ID, &playready_object(key_id));
        self.license_with(&pssh, |challenge| client.license(adam_id, key_uri, challenge).map_err(|e| check_token(e, Call::License)))
    }

    /// Licenses the key a PlayReady Object names (a radio stream carries its own, a PlayReady 4.3
    /// header for an AES-CBC key): challenge from the module, license from `post` (which sends
    /// the base64 challenge to Apple and answers with the license bytes), key usable.
    pub fn license_for_object(&self, playready_object: &[u8], post: impl FnOnce(&str) -> Result<Vec<u8>>) -> Result<License> {
        self.license_with(&pssh_box(&PLAYREADY_SYSTEM_ID, playready_object), post)
    }

    fn license_with(&self, pssh: &[u8], post: impl FnOnce(&str) -> Result<Vec<u8>>) -> Result<License> {
        let (tx, rx) = mpsc::channel();
        let session = playready::session(&self.cdm, tx).context("PlayReady session")?;
        // SAFETY: a plain call; the init data lives across it.
        unsafe { session.GenerateRequest(w!("cenc"), pssh) }.context("GenerateRequest")?;
        let message = loop {
            match rx.recv_timeout(Duration::from_secs(15)) {
                Ok(SessionEvent::Message("license-request", b)) => break b,
                Ok(_) => continue,
                Err(e) => bail!("no license request from the module ({e})"),
            }
        };
        let challenge = soap_challenge(&message)?;
        let lic = post(&challenge)?;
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

/// The (first) key id a PlayReady Object's header names, as a CENC key id: the GUID's first
/// three fields swapped back. Reads both `<KID>id</KID>` (v4.0) and `<KID ... VALUE="id">` (v4.1
/// on). None when there is no header or no key id in it.
pub fn playready_kid(object: &[u8]) -> Option<[u8; 16]> {
    let records = u16::from_le_bytes(object.get(4..6)?.try_into().ok()?) as usize;
    let mut at = 6;
    for _ in 0..records {
        let kind = u16::from_le_bytes(object.get(at..at + 2)?.try_into().ok()?);
        let len = u16::from_le_bytes(object.get(at + 2..at + 4)?.try_into().ok()?) as usize;
        let body = object.get(at + 4..at + 4 + len)?;
        at += 4 + len;
        if kind != 1 {
            continue;
        }
        let units: Vec<u16> = body.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        let xml = String::from_utf16_lossy(&units);
        // `<KID>` or `<KID ...>`, not the `<KIDS>` list around them.
        let tag = [xml.find("<KID>"), xml.find("<KID ")].into_iter().flatten().min()?;
        let rest = &xml[tag..];
        let value = match rest.find("VALUE=\"") {
            Some(v) if v < rest.find('>').unwrap_or(usize::MAX) => {
                let from = &rest[v + 7..];
                &from[..from.find('"')?]
            }
            _ => {
                let from = &rest[rest.find('>')? + 1..];
                &from[..from.find('<')?]
            }
        };
        let mut g: [u8; 16] = B64.decode(value.trim()).ok()?.try_into().ok()?;
        g[0..4].reverse();
        g[4..6].reverse();
        g[6..8].reverse();
        return Some(g);
    }
    None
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

    /// A PlayReady 4.3 header for one key of `algid` (as Apple's radio streams carry, AESCBC).
    fn header_v43(kid: &[u8; 16], algid: &str) -> Vec<u8> {
        let mut g = *kid;
        g[0..4].reverse();
        g[4..6].reverse();
        g[6..8].reverse();
        let xml = format!(
            "<WRMHEADER xmlns=\"http://schemas.microsoft.com/DRM/2007/03/PlayReadyHeader\" version=\"4.3.0.0\">\
             <DATA><PROTECTINFO><KIDS><KID ALGID=\"{algid}\" VALUE=\"{}\"></KID></KIDS></PROTECTINFO></DATA></WRMHEADER>",
            B64.encode(g)
        );
        let rec: Vec<u8> = xml.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut out = ((10 + rec.len()) as u32).to_le_bytes().to_vec();
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&(rec.len() as u16).to_le_bytes());
        out.extend_from_slice(&rec);
        out
    }

    #[test]
    fn the_key_id_reads_back_out_of_both_header_versions() {
        let kid = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x01];
        assert_eq!(playready_kid(&playready_object(&kid)), Some(kid));
        assert_eq!(playready_kid(&header_v43(&kid, "AESCBC")), Some(kid));
        assert_eq!(playready_kid(&[]), None);
        assert_eq!(playready_kid(&[10, 0, 0, 0, 1, 0, 1, 0, 0, 0]), None);
    }

    /// Whether Windows' PlayReady, opened as the engine opens it (software security), builds a
    /// license request for a PlayReady 4.3 header with an AES-CBC key, the kind Apple's live
    /// radio and radio episodes carry. Local only: a made-up key id, a temporary store, nothing
    /// sent anywhere, no sound (run by hand: it needs Windows' PlayReady).
    #[test]
    #[ignore]
    fn the_system_module_asks_for_an_aes_cbc_key() {
        prestissimo_media::win::ensure_com();
        let store = std::env::temp_dir().join("prestissimo-cbc-check");
        let cdm = playready::create(playready::RECOMMENDATION, false, "prestissimo-test", &store).expect("PlayReady module");
        let drm = Drm { cdm };
        let kid = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x01];
        for algid in ["AESCTR", "AESCBC"] {
            let seen = std::cell::RefCell::new(None::<String>);
            let r = drm.license_for_object(&header_v43(&kid, algid), |challenge| {
                *seen.borrow_mut() = Some(challenge.to_string());
                bail!("not sent: a local check")
            });
            let challenge = seen.into_inner();
            let soap = challenge.as_deref().and_then(|c| B64.decode(c).ok()).map(|b| String::from_utf8_lossy(&b).into_owned());
            eprintln!(
                "{algid}: challenge built: {} ({} bytes of SOAP, names AESCBC: {}); result: {}",
                challenge.is_some(),
                soap.as_ref().map_or(0, String::len),
                soap.as_ref().is_some_and(|s| s.contains("AESCBC")),
                r.err().map(|e| format!("{e:#}")).unwrap_or_default()
            );
            assert!(challenge.is_some(), "{algid}: Windows' PlayReady built no license request");
        }
        let _ = std::fs::remove_dir_all(&store);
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
