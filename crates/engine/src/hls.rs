//! The media playlists Apple serves for a track: one fragmented MP4 file addressed by byte
//! ranges (an `EXT-X-MAP` init segment, then ~10 s segments), under one CENC key. A radio
//! episode's playlist names a file per segment instead (see crate::radio): [`MediaPlaylist::urls`].

use anyhow::{anyhow, Result};

#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    pub duration: f64,
    pub offset: u64,
    pub len: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MediaPlaylist {
    /// Absolute URL of the MP4 file all ranges refer to (with [`MediaPlaylist::urls`], the init
    /// segment's file; an `init` of length 0 is that whole file).
    pub file: String,
    /// The `EXT-X-KEY` URI (`data:;base64,<16-byte key id>`), as the license request names it.
    pub key_uri: String,
    pub key_id: [u8; 16],
    pub init: Segment,
    pub segments: Vec<Segment>,
    /// A file per segment, in order (radio episodes), whose offsets and lengths are unknown until
    /// fetched; empty when every segment is a byte range of `file` (songs).
    pub urls: Vec<String>,
}

impl MediaPlaylist {
    pub fn duration(&self) -> f64 {
        self.segments.iter().map(|s| s.duration).sum()
    }
    /// One past the last byte of segment `i` (`init` precedes segment 0).
    pub fn end_of(&self, i: usize) -> u64 {
        let s = &self.segments[i];
        s.offset + s.len
    }
    /// Seconds into the song at which segment `i` starts (the whole duration for `i` past the
    /// last one).
    pub fn start_of(&self, i: usize) -> f64 {
        self.segments.iter().take(i).map(|s| s.duration).sum()
    }
    /// The segment holding `position` seconds (the last one past the end, the first one before 0).
    pub fn segment_at(&self, position: f64) -> usize {
        let mut t = 0.0;
        for (i, s) in self.segments.iter().enumerate() {
            t += s.duration;
            if position < t {
                return i;
            }
        }
        self.segments.len() - 1
    }
}

fn attr(line: &str, name: &str) -> Option<String> {
    let at = line.find(&format!("{name}="))? + name.len() + 1;
    let rest = &line[at..];
    Some(if let Some(r) = rest.strip_prefix('"') {
        r[..r.find('"')?].to_string()
    } else {
        rest.split(',').next()?.to_string()
    })
}

/// "len@offset"
fn byterange(s: &str) -> Option<(u64, u64)> {
    let (len, off) = s.trim().split_once('@')?;
    Some((len.parse().ok()?, off.parse().ok()?))
}

pub(crate) fn join(base: &str, rel: &str) -> String {
    if rel.starts_with("http") {
        return rel.to_string();
    }
    let base = base.split('?').next().unwrap_or(base);
    match base.rfind('/') {
        Some(i) => format!("{}{}", &base[..=i], rel),
        None => rel.to_string(),
    }
}

pub fn parse(text: &str, url: &str) -> Result<MediaPlaylist> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let (mut key_uri, mut init, mut file) = (None, None, None);
    let mut segments = Vec::new();
    let (mut duration, mut range) = (None::<f64>, None::<(u64, u64)>);
    for line in text.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
            key_uri = attr(rest, "URI");
        } else if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            let (len, offset) = byterange(&attr(rest, "BYTERANGE").ok_or_else(|| anyhow!("EXT-X-MAP without BYTERANGE"))?)
                .ok_or_else(|| anyhow!("bad EXT-X-MAP BYTERANGE"))?;
            file = attr(rest, "URI").map(|u| join(url, &u));
            init = Some(Segment { duration: 0.0, offset, len });
        } else if let Some(rest) = line.strip_prefix("#EXTINF:") {
            duration = rest.split(',').next().and_then(|d| d.trim().parse().ok());
        } else if let Some(rest) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            range = byterange(rest);
        } else if !line.is_empty() && !line.starts_with('#') {
            let (len, offset) = range.take().ok_or_else(|| anyhow!("segment without EXT-X-BYTERANGE"))?;
            if file.is_none() {
                file = Some(join(url, line));
            }
            segments.push(Segment { duration: duration.take().unwrap_or(0.0), offset, len });
        }
    }
    let key_uri = key_uri.ok_or_else(|| anyhow!("no EXT-X-KEY"))?;
    let kid_b64 = key_uri.rsplit_once("base64,").map(|(_, b)| b).ok_or_else(|| anyhow!("key URI is not a data URI"))?;
    let key_id: [u8; 16] = STANDARD
        .decode(kid_b64)?
        .try_into()
        .map_err(|_| anyhow!("key id is not 16 bytes"))?;
    if segments.is_empty() {
        return Err(anyhow!("playlist has no segments"));
    }
    Ok(MediaPlaylist {
        file: file.ok_or_else(|| anyhow!("no media file"))?,
        key_uri,
        key_id,
        init: init.ok_or_else(|| anyhow!("no EXT-X-MAP"))?,
        segments,
        urls: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXT-X-VERSION:7\n#EXT-X-PLAYLIST-TYPE:VOD\n\
#EXT-X-KEY:METHOD=ISO-23001-7,URI=\"data:;base64,AAAAAEFwD8QAHckRjndHlQ==\"\n\
#EXT-X-MAP:URI=\"mzaf_A1.rmhq.aac.wa.mp4\",BYTERANGE=\"1006@0\"\n\
#EXTINF:9.98458,\t\n#EXT-X-BYTERANGE:386168@1006\nmzaf_A1.rmhq.aac.wa.mp4\n\
#EXTINF:1.86005,\t\n#EXT-X-BYTERANGE:66668@387174\nmzaf_A1.rmhq.aac.wa.mp4\n#EXT-X-ENDLIST\n";

    #[test]
    fn parses_apples_ctr_playlist() {
        let p = parse(SAMPLE, "https://aod-ssl.itunes.apple.com/a/b/P1.m3u8?x=1").unwrap();
        assert_eq!(p.file, "https://aod-ssl.itunes.apple.com/a/b/mzaf_A1.rmhq.aac.wa.mp4");
        assert_eq!(p.init, Segment { duration: 0.0, offset: 0, len: 1006 });
        assert_eq!(p.segments.len(), 2);
        assert_eq!(p.segments[1], Segment { duration: 1.86005, offset: 387174, len: 66668 });
        assert_eq!(p.end_of(0), 387174);
        assert_eq!(p.key_id[4..8], [0x41, 0x70, 0x0f, 0xc4]);
        assert!((p.duration() - 11.84463).abs() < 1e-6);
        assert_eq!(p.segment_at(-3.0), 0);
        assert_eq!(p.segment_at(0.0), 0);
        assert_eq!(p.segment_at(9.98), 0);
        assert_eq!(p.segment_at(9.99), 1);
        assert_eq!(p.segment_at(500.0), 1);
        assert_eq!(p.start_of(0), 0.0);
        assert_eq!(p.start_of(1), 9.98458);
        assert!((p.start_of(2) - p.duration()).abs() < 1e-9);
        assert!((p.start_of(99) - p.duration()).abs() < 1e-9);
    }

    /// Largest plausible input: a 90-minute DJ mix (540 segments) parses well inside a frame.
    #[test]
    fn parses_a_long_mix_fast() {
        let mut text = String::from("#EXTM3U\n#EXT-X-KEY:METHOD=ISO-23001-7,URI=\"data:;base64,AAAAAEFwD8QAHckRjndHlQ==\"\n#EXT-X-MAP:URI=\"f.mp4\",BYTERANGE=\"1006@0\"\n");
        let mut off = 1006u64;
        for _ in 0..540 {
            text.push_str(&format!("#EXTINF:10.0,\n#EXT-X-BYTERANGE:400000@{off}\nf.mp4\n"));
            off += 400_000;
        }
        let t = std::time::Instant::now();
        let p = parse(&text, "https://h/x.m3u8").unwrap();
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(p.segments.len(), 540);
        assert!(ms < 5.0, "540-segment playlist took {ms:.2} ms (budget 5 ms)");
    }
}
