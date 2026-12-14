//! Seekable PCM view of a rate-corrected dub. Each byte range starts
//! a decoder at the corresponding input time, never changing video speed.
use super::*;
use crate::services::{fusion::sync, subtitle_extract::cmd};
use std::process::Stdio;

#[derive(Clone, Copy, PartialEq)]
pub struct Tempo {
    pub rate: f64,
    pub seconds: f64,
    pub index: u32,
    pub channels: u32,
}

const HZ: u32 = 48000;
#[cfg(test)]
const HEADER: u64 = 44;

fn range(spec: Option<&str>, size: u64) -> Option<(u64, u64)> {
    let Some(spec) = spec else {
        return Some((0, size - 1));
    };
    let (a, b) = spec.strip_prefix("bytes=")?.split_once('-')?;
    let start = a.parse().ok()?;
    let end = if b.is_empty() {
        size - 1
    } else {
        b.parse::<u64>().ok()?.min(size - 1)
    };
    (start <= end).then_some((start, end))
}

impl Tempo {
    fn header(self) -> Option<(Vec<u8>, u64)> {
        if !(0.95..=1.05).contains(&self.rate)
            || !(1..=8).contains(&self.channels)
            || !self.seconds.is_finite()
            || self.seconds <= 0.
        {
            return None;
        }
        let block = self.channels * 2;
        let len = ((self.seconds * HZ as f64).round() as u64).checked_mul(block as u64)?;
        // 5.1 PCM exceeds classic WAV's size field in about two hours.
        let mut h = Vec::new();
        if let Ok(size) = u32::try_from(len.checked_add(36)?) {
            h.extend(b"RIFF");
            h.extend(size.to_le_bytes());
            h.extend(b"WAVE");
        } else {
            h.extend(b"RF64");
            h.extend(u32::MAX.to_le_bytes());
            h.extend(b"WAVEds64");
            h.extend(28u32.to_le_bytes());
            h.extend(len.checked_add(72)?.to_le_bytes());
            h.extend(len.to_le_bytes());
            h.extend((len / block as u64).to_le_bytes());
            h.extend(0u32.to_le_bytes());
        }
        h.extend(b"fmt ");
        h.extend(16u32.to_le_bytes());
        h.extend(1u16.to_le_bytes());
        h.extend((self.channels as u16).to_le_bytes());
        h.extend(HZ.to_le_bytes());
        h.extend((HZ * block).to_le_bytes());
        h.extend((block as u16).to_le_bytes());
        h.extend(16u16.to_le_bytes());
        h.extend(b"data");
        h.extend(
            if h.starts_with(b"RF64") {
                u32::MAX
            } else {
                len as u32
            }
            .to_le_bytes(),
        );
        Some((h, len))
    }

    pub(super) async fn serve(
        self,
        socket: &mut TcpStream,
        req: &Request,
        ctx: HttpCtx,
    ) -> Option<()> {
        let (h, len) = self.header()?;
        let header = h.len() as u64;
        let size = header.checked_add(len)?;
        let Some((a, b)) = range(req.range.as_deref(), size) else {
            reply(socket, 416, "Range Not Satisfiable", false).await;
            return None;
        };
        let status = if req.range.is_some() {
            format!("206 Partial Content\r\nContent-Range: bytes {a}-{b}/{size}")
        } else {
            "200 OK".into()
        };
        let head = format!("HTTP/1.1 {status}\r\nAccept-Ranges: bytes\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", b-a+1);
        socket.write_all(head.as_bytes()).await.ok()?;
        if req.head {
            return Some(());
        }
        if a < header {
            socket
                .write_all(&h[a as usize..(b + 1).min(header) as usize])
                .await
                .ok()?;
            if b < header {
                return Some(());
            }
        }
        let block = u64::from(self.channels) * 2;
        let byte = a.saturating_sub(header);
        let sample = byte / block;
        // Preroll for the time stretcher, then discard exactly to the requested frame.
        let pre = sample.min(u64::from(HZ));
        let seek = (sample - pre) as f64 / HZ as f64 * self.rate;
        let src = sync::Source {
            ctx,
            stream: Some(self.index),
        };
        let mut c = cmd(&sync::ffmpeg_path().await.ok()?);
        c.kill_on_drop(true)
            .args(["-nostdin", "-v", "error"])
            .args(sync::input_args(&src, seek, None, true))
            .args([
                "-map",
                &format!("0:{}", self.index),
                "-af",
                &format!(
                    "aresample={HZ}:async=1:first_pts=0,atempo={:.12},atrim=start_sample={pre}",
                    self.rate
                ),
                "-ac",
                &self.channels.to_string(),
                "-f",
                "s16le",
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped());
        let mut child = c.spawn().ok()?;
        let mut audio = child.stdout.take()?;
        let mut buf = [0u8; 16384];
        let skip = (byte % block) as usize;
        audio.read_exact(&mut buf[..skip]).await.ok()?;
        let mut left = b + 1 - a.max(header);
        while left > 0 {
            let count = buf.len().min(left as usize);
            let n = tokio::time::timeout(Duration::from_secs(25), audio.read(&mut buf[..count]))
                .await
                .ok()?
                .ok()?;
            if n == 0 {
                // Only pad a short codec tail, never mask an upstream failure.
                if left > block * HZ as u64 / 4 || !child.wait().await.ok()?.success() {
                    return None;
                }
                socket.write_all(&vec![0; left as usize]).await.ok()?;
                break;
            }
            socket.write_all(&buf[..n]).await.ok()?;
            left -= n as u64;
        }
        Some(())
    }
}

#[test]
fn op13_wav_ranges() {
    let clock = Tempo {
        rate: 1001. / 960.,
        seconds: 300.,
        index: 1,
        channels: 6,
    };
    let (h, _) = clock.header().unwrap();
    assert_eq!(h.len(), 44);
    assert_eq!(
        u32::from_le_bytes(h[40..].try_into().unwrap()),
        300 * 48000 * 12
    );
    assert_eq!(range(Some("bytes=45-"), 100), Some((45, 99)));
    assert_eq!(range(Some("bytes=100-"), 100), None);
    let (h, len) = Tempo {
        seconds: 9000.,
        ..clock
    }
    .header()
    .unwrap();
    assert_eq!(h.len(), 80);
    assert_eq!(&h[..4], b"RF64");
    assert_eq!(len, 9000 * 48000 * 12);
    assert_eq!(u64::from_le_bytes(h[28..36].try_into().unwrap()), len);
}

#[tokio::test]
#[ignore = "ffmpeg"]
async fn op13_seek_and_tempo() {
    let dir = crate::services::smartskip::stream::TempDir::new("tempo-test").unwrap();
    let file = dir.0.join("pulse.wav");
    let input = file.to_str().unwrap();
    let ff = sync::ffmpeg_path().await.unwrap();
    let ok = cmd(&ff)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=500:duration=1:sample_rate=48000",
            "-af",
            "adelay=20000:all=1,apad=pad_dur=3",
            input,
        ])
        .status()
        .await
        .unwrap();
    assert!(ok.success());
    let ctx = HttpCtx::from_pairs(input, [], None);
    for rate in [1001. / 960., 960. / 1001.] {
        let clock = Tempo {
            rate,
            seconds: 24. / rate,
            index: 0,
            channels: 1,
        };
        let local = super::register_with(&ctx, &ctx, Some(clock)).unwrap();
        for start in [0u64, 17] {
            let a = HEADER + start * 96000;
            let b = HEADER + 23 * 96000 - 1;
            let res = reqwest::Client::new()
                .get(&local.url)
                .header("Range", format!("bytes={a}-{b}"))
                .send()
                .await
                .ok()
                .unwrap();
            assert_eq!(res.status(), 206);
            let bytes = res.bytes().await.ok().unwrap();
            let sample = bytes
                .chunks_exact(2)
                .position(|v| i16::from_le_bytes([v[0], v[1]]).abs() > 500)
                .unwrap();
            let error = start as f64 + sample as f64 / 48000. - 20. / rate;
            println!("rate={rate:.6} start={start} error_ms={:.2}", error * 1000.);
            assert!(error.abs() < 0.060);
        }
    }
}
