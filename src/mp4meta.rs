//! Marks a clip's audio tracks after Media Foundation wrote the MP4: only the
//! first (the mix) stays enabled, all audio tracks share one alternate group
//! (so players play one of them, not all at once), and each gets a name
//! (the handler name, which players and editors show).
//!
//! Media Foundation's MP4 sink doesn't always write the tracks in the order
//! the streams were added. So the audio tracks are put back in order here:
//! each one is matched to the track it should be by its sample sizes (AAC
//! packet sizes differ with the content), and the trak boxes are reordered
//! (moving them inside moov doesn't move any sample data).
//!
//! The patched moov is written over the old one when it is the same size;
//! otherwise it is appended and the old one becomes a 'free' box, so the file
//! is valid at every step and no sample offsets move.
//!
//! Pure Rust with no Windows calls, so it is unit-tested on any platform.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

const ENABLED: u32 = 1;
const IN_MOVIE: u32 = 2;
const IN_PREVIEW: u32 = 4;

struct BoxRef {
    off: u64,
    size: u64,
    kind: [u8; 4],
    header: u64,
}

/// Top-level boxes of the file.
fn top_level(f: &mut std::fs::File) -> std::io::Result<Vec<BoxRef>> {
    let len = f.metadata()?.len();
    let mut out = Vec::new();
    let mut off = 0u64;
    while off + 8 <= len {
        f.seek(SeekFrom::Start(off))?;
        let mut h = [0u8; 16];
        let n = f.read(&mut h)?;
        if n < 8 {
            break;
        }
        let mut size = u32::from_be_bytes(h[0..4].try_into().unwrap()) as u64;
        let kind: [u8; 4] = h[4..8].try_into().unwrap();
        let mut header = 8;
        if size == 1 {
            if n < 16 {
                break;
            }
            size = u64::from_be_bytes(h[8..16].try_into().unwrap());
            header = 16;
        } else if size == 0 {
            size = len - off;
        }
        if size < header || off + size > len {
            break;
        }
        out.push(BoxRef { off, size, kind, header });
        off += size;
    }
    Ok(out)
}

/// Child boxes of a container payload: (start, end, type) with 32-bit sizes.
fn children(buf: &[u8]) -> Vec<(usize, usize, [u8; 4])> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 8 <= buf.len() {
        let size = u32::from_be_bytes(buf[i..i + 4].try_into().unwrap()) as usize;
        let kind: [u8; 4] = buf[i + 4..i + 8].try_into().unwrap();
        let size = if size == 0 { buf.len() - i } else { size };
        if size < 8 || i + size > buf.len() {
            break;
        }
        out.push((i, i + size, kind));
        i += size;
    }
    out
}

fn boxed(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(payload.len() + 8);
    v.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
    v.extend_from_slice(kind);
    v.extend_from_slice(payload);
    v
}

fn handler(trak: &[u8]) -> Option<[u8; 4]> {
    let (s, e, _) = children(trak).into_iter().find(|c| &c.2 == b"mdia")?;
    let mdia = &trak[s + 8..e];
    let (s, e, _) = children(mdia).into_iter().find(|c| &c.2 == b"hdlr")?;
    let h = &mdia[s + 8..e];
    h.get(8..12)?.try_into().ok()
}

/// hdlr payload with a new name (version/flags, pre_defined, type, reserved kept).
fn renamed_hdlr(old: &[u8], name: &str) -> Vec<u8> {
    let mut v = old[..24.min(old.len())].to_vec();
    v.resize(24, 0);
    v.extend_from_slice(name.as_bytes());
    v.push(0);
    v
}

fn patch_tkhd(tkhd: &mut [u8], enabled: bool) {
    if tkhd.len() < 4 {
        return;
    }
    let flags = IN_MOVIE | IN_PREVIEW | if enabled { ENABLED } else { 0 };
    tkhd[1..4].copy_from_slice(&flags.to_be_bytes()[1..4]);
    // alternate_group: after times, track id, reserved, duration, reserved[2], layer.
    let at = if tkhd[0] == 1 { 4 + 8 + 8 + 4 + 4 + 8 + 8 + 2 } else { 4 + 4 + 4 + 4 + 4 + 4 + 8 + 2 };
    if tkhd.len() >= at + 2 {
        tkhd[at..at + 2].copy_from_slice(&1u16.to_be_bytes());
    }
}

fn child<'a>(buf: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    children(buf).into_iter().find(|c| &c.2 == kind).map(|(s, e, _)| &buf[s + 8..e])
}

/// Sample sizes of a trak (from stbl/stsz).
fn sample_sizes(trak: &[u8]) -> Vec<u32> {
    let stsz = child(trak, b"mdia").and_then(|m| child(m, b"minf")).and_then(|m| child(m, b"stbl")).and_then(|m| child(m, b"stsz"));
    let Some(z) = stsz.filter(|z| z.len() >= 12) else { return Vec::new() };
    let fixed = u32::from_be_bytes(z[4..8].try_into().unwrap());
    let count = u32::from_be_bytes(z[8..12].try_into().unwrap()) as usize;
    if fixed != 0 {
        return vec![fixed; count.min(1 << 20)];
    }
    z[12..].chunks_exact(4).take(count).map(|c| u32::from_be_bytes(c.try_into().unwrap())).collect()
}

/// How well a trak's sample sizes match a reference track's. The trak may be
/// a stretch of it (a trimmed copy): its first sizes are looked for anywhere
/// in the reference.
fn match_score(got: &[u32], want: &[u32]) -> usize {
    let k = got.len().min(64);
    if k == 0 || want.is_empty() {
        return 0;
    }
    let probe = &got[..k];
    if want.windows(k).any(|w| w == probe) {
        return 1000 + k;
    }
    got.iter().zip(want).filter(|(a, b)| a == b).count()
}

/// Order of the audio traks (indexes into `sizes`) that best matches
/// `reference`, pairing the best matches first. Traks that match nothing
/// keep their place after the matched ones.
fn audio_order(sizes: &[Vec<u32>], reference: &[Vec<u32>]) -> Vec<usize> {
    order_by(sizes, reference, match_score)
}

/// Like `audio_order`, for tracks that hold all the same samples as the
/// reference (the same file read another way): every size counts.
pub fn same_order(sizes: &[Vec<u32>], reference: &[Vec<u32>]) -> Vec<usize> {
    order_by(sizes, reference, |got, want| {
        let same = got.iter().zip(want).filter(|(a, b)| a == b).count();
        if same == 0 { 0 } else { same * 2 + (got.len() == want.len()) as usize }
    })
}

fn order_by(sizes: &[Vec<u32>], reference: &[Vec<u32>], score: impl Fn(&[u32], &[u32]) -> usize) -> Vec<usize> {
    let mut pairs: Vec<(usize, usize, usize)> = Vec::new(); // (score, ref, trak)
    for (r, want) in reference.iter().enumerate() {
        for (t, got) in sizes.iter().enumerate() {
            pairs.push((score(got, want), r, t));
        }
    }
    pairs.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    let mut slot: Vec<Option<usize>> = vec![None; reference.len()];
    let mut used = vec![false; sizes.len()];
    for (score, r, t) in pairs {
        if score > 0 && slot[r].is_none() && !used[t] {
            slot[r] = Some(t);
            used[t] = true;
        }
    }
    let mut order: Vec<usize> = slot.into_iter().flatten().collect();
    order.extend((0..sizes.len()).filter(|&t| !used[t]));
    order
}

/// Sample sizes of each audio track of an MP4, in file order.
pub fn audio_sample_sizes(path: &Path) -> std::io::Result<Vec<Vec<u32>>> {
    let mut f = std::fs::File::open(path)?;
    let boxes = top_level(&mut f)?;
    let moov = boxes.iter().find(|b| &b.kind == b"moov").ok_or_else(|| std::io::Error::other("no moov box"))?;
    if moov.size > 64 << 20 {
        return Err(std::io::Error::other("moov too large"));
    }
    let mut payload = vec![0u8; (moov.size - moov.header) as usize];
    f.seek(SeekFrom::Start(moov.off + moov.header))?;
    f.read_exact(&mut payload)?;
    Ok(children(&payload)
        .into_iter()
        .filter(|c| &c.2 == b"trak")
        .map(|(s, e, _)| &payload[s + 8..e])
        .filter(|t| handler(t) == Some(*b"soun"))
        .map(sample_sizes)
        .collect())
}

fn track_id_at(tkhd: &[u8]) -> usize {
    if tkhd.first() == Some(&1) { 20 } else { 12 }
}

/// A trak's track_ID (from tkhd).
fn track_id(trak: &[u8]) -> Option<u32> {
    let t = child(trak, b"tkhd")?;
    let at = track_id_at(t);
    Some(u32::from_be_bytes(t.get(at..at + 4)?.try_into().ok()?))
}

fn patched_trak(body: &[u8], n: usize, names: &[&str], id: Option<u32>) -> Vec<u8> {
    let mut trak = Vec::with_capacity(body.len() + 16);
    for (s2, e2, k2) in children(body) {
        let b2 = &body[s2 + 8..e2];
        match &k2 {
            b"tkhd" => {
                let mut t = b2.to_vec();
                patch_tkhd(&mut t, n == 0);
                // Track ids stay in file order, so readers that go by id agree.
                let at = track_id_at(&t);
                if let (Some(id), true) = (id, t.len() >= at + 4) {
                    t[at..at + 4].copy_from_slice(&id.to_be_bytes());
                }
                trak.extend(boxed(&k2, &t));
            }
            b"mdia" => {
                let mut mdia = Vec::with_capacity(b2.len() + 16);
                for (s3, e3, k3) in children(b2) {
                    match (&k3, names.get(n)) {
                        (b"hdlr", Some(name)) => mdia.extend(boxed(&k3, &renamed_hdlr(&b2[s3 + 8..e3], name))),
                        _ => mdia.extend_from_slice(&b2[s3..e3]),
                    }
                }
                trak.extend(boxed(&k2, &mdia));
            }
            _ => trak.extend_from_slice(&body[s2..e2]),
        }
    }
    boxed(b"trak", &trak)
}

/// The moov payload with the audio tracks in `reference` order (by sample
/// sizes; None keeps the file's order), marked and named. None when it has
/// no audio track.
pub fn patch_moov(moov: &[u8], names: &[&str], reference: Option<&[Vec<u32>]>) -> Option<Vec<u8>> {
    let kids = children(moov);
    let audio: Vec<&[u8]> = kids
        .iter()
        .map(|&(s, e, _)| &moov[s + 8..e])
        .zip(kids.iter())
        .filter(|(b, c)| &c.2 == b"trak" && handler(b) == Some(*b"soun"))
        .map(|(b, _)| b)
        .collect();
    if audio.is_empty() {
        return None;
    }
    let order: Vec<usize> = match reference {
        Some(r) if !r.is_empty() => audio_order(&audio.iter().map(|t| sample_sizes(t)).collect::<Vec<_>>(), r),
        _ => (0..audio.len()).collect(),
    };
    let mut ids: Vec<Option<u32>> = audio.iter().map(|t| track_id(t)).collect();
    if ids.iter().all(Option::is_some) {
        ids.sort();
    } else {
        ids = vec![None; audio.len()];
    }
    let mut out = Vec::with_capacity(moov.len() + 64);
    let mut slot = 0usize;
    for (s, e, kind) in kids {
        let body = &moov[s + 8..e];
        if &kind != b"trak" || handler(body) != Some(*b"soun") {
            out.extend_from_slice(&moov[s..e]);
            continue;
        }
        out.extend(patched_trak(audio[order[slot]], slot, names, ids[slot]));
        slot += 1;
    }
    Some(out)
}

/// Marks and names the audio tracks of the MP4 at `path` (see the module docs).
/// `reference`: the sample sizes each audio track should have, in the wanted
/// order (see the module docs); None keeps the order in the file.
pub fn label_audio(path: &Path, names: &[&str], reference: Option<&[Vec<u32>]>) -> std::io::Result<()> {
    let mut f = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
    let boxes = top_level(&mut f)?;
    let moov = boxes.iter().find(|b| &b.kind == b"moov").ok_or_else(|| std::io::Error::other("no moov box"))?;
    if moov.size > 64 << 20 {
        return Err(std::io::Error::other("moov too large"));
    }
    let mut payload = vec![0u8; (moov.size - moov.header) as usize];
    f.seek(SeekFrom::Start(moov.off + moov.header))?;
    f.read_exact(&mut payload)?;
    let Some(new) = patch_moov(&payload, names, reference) else { return Ok(()) };
    if new == payload {
        return Ok(());
    }
    if new.len() as u64 == moov.size - moov.header {
        f.seek(SeekFrom::Start(moov.off + moov.header))?;
        f.write_all(&new)?;
        return f.sync_all();
    }
    // Append the new moov, then turn the old one into free space.
    let end = f.seek(SeekFrom::End(0))?;
    let last = boxes.last().map(|b| b.off + b.size).unwrap_or(end);
    if last != end {
        return Err(std::io::Error::other("trailing bytes after the last box"));
    }
    f.write_all(&boxed(b"moov", &new))?;
    f.sync_all()?;
    f.seek(SeekFrom::Start(moov.off + 4))?;
    f.write_all(b"free")?;
    f.sync_all()
}

#[cfg(test)]
mod tests {
    #[test]
    fn same_order_finds_reversed_tracks() {
        let a = vec![10, 11, 12, 13];
        let b = vec![10, 11, 12, 14];
        let c = vec![6, 6, 6, 6];
        let file = vec![a.clone(), b.clone(), c.clone()];
        assert_eq!(super::same_order(&[c, b, a], &file), vec![2, 1, 0]);
    }

    use super::*;

    fn tkhd(flags: u32) -> Vec<u8> {
        let mut t = vec![0u8; 84];
        t[1..4].copy_from_slice(&flags.to_be_bytes()[1..4]);
        boxed(b"tkhd", &t)
    }
    fn hdlr(kind: &[u8; 4], name: &str) -> Vec<u8> {
        let mut h = vec![0u8; 8];
        h.extend_from_slice(kind);
        h.extend_from_slice(&[0; 12]);
        h.extend_from_slice(name.as_bytes());
        h.push(0);
        boxed(b"hdlr", &h)
    }
    fn stsz(sizes: &[u32]) -> Vec<u8> {
        let mut z = vec![0u8; 4];
        z.extend_from_slice(&(sizes.len() as u32).to_be_bytes());
        for s in sizes {
            z.extend_from_slice(&s.to_be_bytes());
        }
        boxed(b"minf", &boxed(b"stbl", &boxed(b"stsz", &[&[0u8; 4][..], &z].concat())))
    }
    fn trak(kind: &[u8; 4]) -> Vec<u8> {
        trak_sized(kind, &[])
    }
    fn trak_sized(kind: &[u8; 4], sizes: &[u32]) -> Vec<u8> {
        let mut mdia = boxed(b"mdhd", &[0; 24]);
        mdia.extend(hdlr(kind, "SoundHandler"));
        mdia.extend(stsz(sizes));
        let mut t = tkhd(3);
        t.extend(boxed(b"mdia", &mdia));
        boxed(b"trak", &t)
    }
    fn moov() -> Vec<u8> {
        let mut m = boxed(b"mvhd", &[0; 100]);
        m.extend(trak(b"vide"));
        for _ in 0..4 {
            m.extend(trak(b"soun"));
        }
        m
    }

    #[test]
    fn marks_and_names_audio_tracks() {
        let out = patch_moov(&moov(), &["Mix", "System", "Mic", "Voice chat"], None).unwrap();
        let traks: Vec<_> = children(&out).into_iter().filter(|c| &c.2 == b"trak").collect();
        assert_eq!(traks.len(), 5);
        let info: Vec<(u32, u16, String)> = traks
            .iter()
            .map(|&(s, e, _)| {
                let t = &out[s + 8..e];
                let (ts, te, _) = children(t)[0];
                let tk = &t[ts + 8..te];
                let flags = u32::from_be_bytes([0, tk[1], tk[2], tk[3]]);
                let alt = u16::from_be_bytes([tk[34], tk[35]]);
                let (ms, me, _) = children(t)[1];
                let mdia = &t[ms + 8..me];
                let (hs, he, _) = children(mdia)[1];
                let name = String::from_utf8_lossy(&mdia[hs + 8 + 24..he - 1]).into_owned();
                (flags, alt, name)
            })
            .collect();
        assert_eq!(info[0], (3, 0, "SoundHandler".into())); // video untouched
        assert_eq!(info[1], (7, 1, "Mix".into()));
        assert_eq!(info[2], (6, 1, "System".into()));
        assert_eq!(info[3], (6, 1, "Mic".into()));
        assert_eq!(info[4], (6, 1, "Voice chat".into()));
        // Patching again changes nothing.
        assert_eq!(patch_moov(&out, &["Mix", "System", "Mic", "Voice chat"], None).unwrap(), out);
    }

    #[test]
    fn file_stays_readable() {
        let dir = std::env::temp_dir().join(format!("al-mp4meta-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.mp4");
        let mut file = boxed(b"ftyp", b"isom\0\0\0\0");
        file.extend(boxed(b"mdat", &[9; 50]));
        file.extend(boxed(b"moov", &moov()));
        std::fs::write(&p, &file).unwrap();
        label_audio(&p, &["Mix", "System", "Mic", "Voice chat"], None).unwrap();
        let mut f = std::fs::File::open(&p).unwrap();
        let kinds: Vec<[u8; 4]> = top_level(&mut f).unwrap().iter().map(|b| b.kind).collect();
        assert_eq!(kinds, vec![*b"ftyp", *b"mdat", *b"free", *b"moov"]);
        // A second pass finds nothing to change.
        let len = std::fs::metadata(&p).unwrap().len();
        label_audio(&p, &["Mix", "System", "Mic", "Voice chat"], None).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().len(), len);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn puts_tracks_back_in_order() {
        // Written as System, Mix, Voice, Mic; reference says Mix, System, Mic, Voice.
        let (mix, sys, mic, voice) = (vec![300u32, 310, 320, 330], vec![200u32, 210, 220, 230], vec![6u32, 6, 6, 6], vec![100u32, 110, 105, 120]);
        let mut m = boxed(b"mvhd", &[0; 100]);
        m.extend(trak(b"vide"));
        for s in [&sys, &mix, &voice, &mic] {
            m.extend(trak_sized(b"soun", s));
        }
        let reference = vec![mix.clone(), sys.clone(), mic.clone(), voice.clone()];
        let out = patch_moov(&m, &["Mix", "System", "Mic", "Voice chat"], Some(&reference)).unwrap();
        let got: Vec<Vec<u32>> = children(&out).into_iter().filter(|c| &c.2 == b"trak").map(|(s, e, _)| &out[s + 8..e]).filter(|t| handler(t) == Some(*b"soun")).map(sample_sizes).collect();
        assert_eq!(got, reference);
        // A trimmed copy (a stretch of each track) matches too.
        let cut: Vec<Vec<u32>> = reference.iter().map(|r| r[1..3].to_vec()).collect();
        let mut m2 = boxed(b"mvhd", &[0; 100]);
        for i in [3usize, 2, 1, 0] {
            m2.extend(trak_sized(b"soun", &cut[i]));
        }
        let out2 = patch_moov(&m2, &["Mix", "System", "Mic", "Voice chat"], Some(&reference)).unwrap();
        let got2: Vec<Vec<u32>> = children(&out2).into_iter().filter(|c| &c.2 == b"trak").map(|(s, e, _)| sample_sizes(&out2[s + 8..e])).collect();
        assert_eq!(got2, cut);
    }
}
