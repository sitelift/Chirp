//! Audio sources: the default microphone through PipeWire's own recorder
//! (`pw-record` as a child process, raw s16le on its standard output), or a
//! WAV file played at real-time speed for tests. Both deliver 16 kHz mono
//! s16le in chunks of 20 to 60 ms. Audio only ever lives in memory.
use crate::protocol::{MAX_CHUNK_BYTES, MIN_CHUNK_BYTES, SAMPLE_RATE};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// The recorder command. `--raw` writes bare samples (no WAV header) to
/// stdout (`-`); `--latency 20ms` hands audio over in 20 ms periods instead
/// of the default 100 ms. No `--target`: it follows the default microphone.
pub const PW_RECORD: &str = "pw-record";
pub const PW_RECORD_ARGS: &[&str] = &[
    "--raw",
    "--rate", "16000",
    "--channels", "1",
    "--format", "s16",
    "--latency", "20ms",
    "-P", "{ application.name = \"Chirp\" }",
    "-",
];

#[derive(Clone)]
pub enum Source {
    Microphone,
    /// A WAV already converted to 16 kHz mono s16le bytes.
    File(Arc<Vec<u8>>),
}

impl Source {
    /// A file running out counts as the key being released; the microphone
    /// running out is a failure.
    pub fn ends_as_release(&self) -> bool {
        matches!(self, Source::File(_))
    }
}

pub struct Recording {
    rx: mpsc::Receiver<Vec<u8>>,
    child: Option<Child>,
    task: JoinHandle<()>,
}

pub fn start(source: &Source) -> Result<Recording, String> {
    let (tx, rx) = mpsc::channel(256);
    match source {
        Source::Microphone => {
            let mut child = Command::new(PW_RECORD)
                .args(PW_RECORD_ARGS)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .map_err(|e| format!("{PW_RECORD}: {e}"))?;
            let stdout = child.stdout.take().ok_or("pw-record has no stdout")?;
            let task = tokio::spawn(read_chunks(stdout, tx));
            Ok(Recording { rx, child: Some(child), task })
        }
        Source::File(bytes) => {
            let bytes = bytes.clone();
            let task = tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_millis(20));
                for chunk in bytes.chunks(MIN_CHUNK_BYTES) {
                    tick.tick().await;
                    if tx.send(chunk.to_vec()).await.is_err() {
                        return;
                    }
                }
            });
            Ok(Recording { rx, child: None, task })
        }
    }
}

/// Forward the recorder's output in whole samples, 20 to 60 ms at a time.
async fn read_chunks(mut out: impl tokio::io::AsyncRead + Unpin, tx: mpsc::Sender<Vec<u8>>) {
    let mut pending = Vec::with_capacity(MAX_CHUNK_BYTES * 2);
    let mut buf = [0u8; MAX_CHUNK_BYTES];
    loop {
        match out.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => pending.extend_from_slice(&buf[..n]),
        }
        while pending.len() >= MIN_CHUNK_BYTES {
            let take = pending.len().min(MAX_CHUNK_BYTES) & !1;
            if tx.send(pending.drain(..take).collect()).await.is_err() {
                return;
            }
        }
    }
    let whole = pending.len() & !1;
    if whole > 0 {
        let _ = tx.send(pending[..whole].to_vec()).await;
    }
}

impl Recording {
    /// The next chunk; `None` once the source has ended.
    pub async fn next(&mut self) -> Option<Vec<u8>> {
        self.rx.recv().await
    }

    /// Stop recording. The microphone gets SIGINT so pw-record flushes what
    /// it has; the chunks still on their way keep arriving through `next`
    /// until it returns `None`.
    pub fn stop(&mut self) {
        match &self.child {
            Some(child) => {
                if let Some(pid) = child.id() {
                    // SAFETY: plain syscall on our own unreaped child.
                    unsafe { libc::kill(pid as libc::pid_t, libc::SIGINT) };
                }
            }
            None => self.task.abort(),
        }
    }
}

impl Recording {
    /// Stop at once, dropping whatever pw-record still holds.
    pub fn kill(&mut self) {
        self.task.abort();
        if let Some(child) = &mut self.child {
            let _ = child.start_kill();
        }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Read a WAV and convert it to 16 kHz mono s16le: channels averaged,
/// other sample rates resampled linearly.
pub fn load_wav(path: &std::path::Path) -> Result<Vec<u8>, String> {
    let mut reader = hound::WavReader::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let spec = reader.spec();
    let channels = spec.channels.max(1) as usize;
    let samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader.samples::<f32>().collect::<Result<_, _>>(),
        hound::SampleFormat::Int => {
            let full = (1i64 << (spec.bits_per_sample - 1)) as f32;
            reader.samples::<i32>().map(|s| s.map(|v| v as f32 / full)).collect::<Result<_, _>>()
        }
    }
    .map_err(|e| format!("{}: {e}", path.display()))?;
    let mono: Vec<f32> =
        samples.chunks(channels).map(|frame| frame.iter().sum::<f32>() / frame.len() as f32).collect();
    let resampled = resample(&mono, spec.sample_rate, SAMPLE_RATE);
    Ok(resampled
        .iter()
        .flat_map(|&v| ((v.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16).to_le_bytes())
        .collect())
}

fn resample(input: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to || input.is_empty() {
        return input.to_vec();
    }
    let len = (input.len() as u64 * to as u64 / from as u64) as usize;
    let step = from as f64 / to as f64;
    (0..len)
        .map(|i| {
            let pos = i as f64 * step;
            let i0 = pos as usize;
            let i1 = (i0 + 1).min(input.len() - 1);
            let frac = (pos - i0 as f64) as f32;
            input[i0] * (1.0 - frac) + input[i1] * frac
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_is_converted_to_16k_mono_s16() {
        let dir = std::env::temp_dir().join(format!("chirp-client-wav-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("stereo48k.wav");
        let spec = hound::WavSpec { channels: 2, sample_rate: 48_000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
        let mut w = hound::WavWriter::create(&path, spec).unwrap();
        for _ in 0..48_000 {
            w.write_sample(8192i16).unwrap();
            w.write_sample(-8192i16 / 2).unwrap();
        }
        w.finalize().unwrap();
        let bytes = load_wav(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(bytes.len(), 16_000 * 2);
        let first = i16::from_le_bytes([bytes[0], bytes[1]]);
        assert!((first - 2048).abs() <= 1, "{first}");
    }

    #[tokio::test]
    async fn recorder_output_is_chunked_in_whole_samples() {
        let (tx, mut rx) = mpsc::channel(64);
        let data: Vec<u8> = (0..5001u32).map(|i| i as u8).collect();
        read_chunks(&data[..], tx).await;
        let mut got = Vec::new();
        while let Some(c) = rx.recv().await {
            assert!(c.len() % 2 == 0 && c.len() <= MAX_CHUNK_BYTES);
            got.extend(c);
        }
        assert_eq!(got, data[..5000]);
    }

    #[tokio::test]
    async fn file_source_plays_in_real_time_and_ends() {
        let bytes = Arc::new(vec![0u8; MIN_CHUNK_BYTES * 10]);
        let started = std::time::Instant::now();
        let mut rec = start(&Source::File(bytes)).unwrap();
        let mut total = 0;
        while let Some(c) = rec.next().await {
            total += c.len();
        }
        assert_eq!(total, MIN_CHUNK_BYTES * 10);
        assert!(started.elapsed() >= Duration::from_millis(170), "{:?}", started.elapsed());
    }
}
