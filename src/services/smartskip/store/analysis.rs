//! Recomputable evidence, separate from decisions, corrections and the catalog.
//! v1 is additive. A schema or DSP change gets a fresh key namespace.
//! Never persist the request context, PCM, track titles or subtitle text.
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, SystemTime},
};

const BUDGET: u64 = 32 * 1024 * 1024;
const MAX_ENTRY: u64 = 4 * 1024 * 1024;
const TTL: Duration = Duration::from_secs(14 * 86400);
static WRITER: Mutex<()> = Mutex::new(());
// Keep duplicate CPU work out of concurrent searches. No player/UI locks.
static LANES: [Mutex<()>; 4] = [const { Mutex::new(()) }; 4];

#[cfg(not(test))]
fn directory() -> PathBuf {
    super::root().join("analysis")
}
#[cfg(test)]
fn directory() -> PathBuf {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        std::env::temp_dir().join(format!(
            "ks-analysis-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    })
    .clone()
}

// The path scopes the work/episode. The complete decoded input, not the path,
// verifies the cut for this exact interval. No URL can authorize a disk hit.
pub(crate) fn key(media: &str, track: &str, at: f64, kind: &str, inputs: &[&[f32]]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"v1/copyts/8000/256/80/");
    let name = media.split(['?', '#']).next().unwrap_or_default();
    for field in [name, track, kind] {
        h.update((field.len() as u64).to_le_bytes());
        h.update(field.as_bytes());
    }
    h.update(at.to_bits().to_le_bytes());
    let mut buf = [0u8; 4096];
    for input in inputs {
        h.update((input.len() as u64).to_le_bytes());
        for chunk in input.chunks(1024) {
            for (v, b) in chunk.iter().zip(buf.chunks_exact_mut(4)) {
                b.copy_from_slice(&v.to_le_bytes());
            }
            h.update(&buf[..4 * chunk.len()]);
        }
    }
    h.finalize().into()
}

fn load<const N: usize>(path: &Path, key: &[u8; 32], count: usize) -> Option<Vec<[f32; N]>> {
    let mut f = fs::File::open(path).ok()?;
    let m = f.metadata().ok()?;
    let len = 32 + count * N * 4;
    if m.len() != len as u64 || m.modified().ok()?.elapsed().ok()? > TTL {
        return None;
    }
    let mut data = Vec::with_capacity(len);
    (&mut f).take(len as u64).read_to_end(&mut data).ok()?;
    if data.len() != len
        || Sha256::new()
            .chain_update(key)
            .chain_update(&data[32..])
            .finalize()[..]
            != data[..32]
    {
        return None;
    }
    let mut out = vec![[0.; N]; count];
    for (v, bytes) in out
        .as_flattened_mut()
        .iter_mut()
        .zip(data[32..].chunks_exact(4))
    {
        *v = f32::from_le_bytes(bytes.try_into().ok()?);
        if !v.is_finite() {
            return None;
        }
    }
    if let Ok(w) = fs::OpenOptions::new().write(true).open(path) {
        let _ = w.set_modified(SystemTime::now());
    }
    Some(out)
}

fn make_room(dir: &Path, budget: u64) -> io::Result<()> {
    let mut files = Vec::new();
    let mut total = 0;
    for e in fs::read_dir(dir)? {
        let e = e?;
        if !e.file_type()?.is_file() {
            continue;
        }
        let m = e.metadata()?;
        let t = m.modified()?;
        if e.path().extension().is_some_and(|x| x == "tmp") || t.elapsed().map_or(true, |d| d > TTL)
        {
            fs::remove_file(e.path())?;
        } else {
            total += m.len();
            files.push((t, m.len(), e.path()));
        }
    }
    files.sort_unstable();
    for (_, len, p) in files {
        if total <= budget {
            break;
        }
        fs::remove_file(p)?;
        total -= len;
    }
    Ok(())
}

fn save(path: &Path, key: &[u8; 32], values: &[f32]) -> io::Result<()> {
    let bytes: Vec<u8> = values.iter().flat_map(|x| x.to_le_bytes()).collect();
    let sum = Sha256::new()
        .chain_update(key)
        .chain_update(&bytes)
        .finalize();
    let _guard = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    let dir = path.parent().unwrap();
    fs::create_dir_all(dir)?;
    make_room(dir, BUDGET - 32 - bytes.len() as u64)?;
    let tmp = path.with_extension("tmp");
    let mut f = fs::File::create_new(&tmp)?;
    f.write_all(&sum)?;
    f.write_all(&bytes)?;
    f.flush()?;
    drop(f);
    fs::rename(tmp, path)
}

pub(crate) fn cached<const N: usize>(
    key: [u8; 32],
    count: usize,
    compute: impl FnOnce() -> Vec<[f32; N]>,
) -> Vec<[f32; N]> {
    if count == 0 || count > (MAX_ENTRY as usize - 32) / (4 * N) {
        return compute();
    }
    let _lane = LANES[key[0] as usize % LANES.len()]
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let path = directory().join(format!("{:x}", Sha256::digest(key)));
    if let Some(rows) = load(&path, &key, count) {
        tracing::debug!(frames = count, "analysis: disk hit");
        return rows;
    }
    let rows = compute();
    if rows.len() == count {
        let _ = save(&path, &key, rows.as_flattened());
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn op102_version_stream_cut_and_recovery() {
        let k = key("ep?rev=a", "0:1", 3., "vad", &[&[1.]]);
        assert_eq!(k, key("ep?rev=b", "0:1", 3., "vad", &[&[1.]]));
        assert_ne!(k, key("ep?rev=b", "0:1", 3., "vad", &[&[2.]]));
        assert_ne!(k, key("ep", "0:2", 3., "vad", &[&[1.]]));
        assert_ne!(k, key("ep", "0:1", 4., "vad", &[&[1.]]));
        assert_ne!(k, key("ep", "0:1", 3., "vad-v2", &[&[1.]]));
        assert_ne!(k, key("ep2", "0:1", 3., "vad", &[&[1.]]));
        let expected = vec![[0.25], [0.75]];
        assert_eq!(cached(k, 2, || expected.clone()), expected);
        let p = directory().join(format!("{:x}", Sha256::digest(k)));
        assert_eq!(load::<1>(&p, &k, 2).unwrap(), expected);
        fs::write(&p, [0; 40]).unwrap();
        assert_eq!(cached(k, 2, || expected.clone()), expected);
        assert_eq!(cached::<1>(k, 2, || panic!("must hit")), expected);
        fs::remove_file(p).unwrap();
    }
    #[test]
    fn op102_expiry_and_lru() {
        let dir = directory().join("isolated");
        fs::create_dir_all(&dir).unwrap();
        for (name, age) in [
            ("stale", TTL.as_secs() + 2),
            ("old", 120),
            ("new", 1),
            ("partial.tmp", 2),
        ] {
            let mut f = fs::File::create(dir.join(name)).unwrap();
            f.write_all(&[1, 2, 3]).unwrap();
            f.set_modified(SystemTime::now() - Duration::from_secs(age))
                .unwrap();
        }
        make_room(&dir, 3).unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        assert!(dir.join("new").exists());
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn op102_smartskip_to_fusion() {
        use crate::services::{fusion::sync, smartskip::audio};
        let mid: Vec<f32> = (0..80000).map(|i| (i as f32 * 0.11).sin()).collect();
        let side = vec![0.; mid.len()];
        let start = std::time::Instant::now();
        let expected = sync::features(&mid);
        let plain = start.elapsed();
        let a = audio::analyse_window("movie", "0:2", &mid, &side, 42.);
        let k = key("movie", "0:2", 42., "mel-mid", &[&mid]);
        let p = directory().join(format!("{:x}", Sha256::digest(k)));
        let start = std::time::Instant::now();
        let actual = sync::prepared_features("movie", "0:2", 42., sync::Mode::Mid, &mid);
        eprintln!(
            "mel us={} hit_us={} disk={}",
            plain.as_micros(),
            start.elapsed().as_micros(),
            p.metadata().unwrap().len()
        );
        assert_eq!(expected, actual);
        assert_eq!(a, audio::analyse_pcm(&mid, &side, 42.));
        assert_eq!(
            cached::<20>(k, actual.len(), || panic!("expected disk record")),
            actual
        );
        fs::remove_file(p).unwrap();
    }
}
