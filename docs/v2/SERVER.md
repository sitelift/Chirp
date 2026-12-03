# chirp-server

Status: 2026-12-03. A dictation server for Linux: a client streams live
audio over a WebSocket and gets text back, recognized on an NVIDIA graphics
card (or the processor). The protocol is in [PROTOCOL.md](PROTOCOL.md). This
is groundwork for a server mode; nothing here changes the Windows app.

## What it is

`server/` is a separate Cargo package, outside the app's build, with one
binary, `chirp-server`. It uses no Tauri, window, microphone or Windows API.
It compiles two of the app's files by path, so there is one recognizer, not
two:

- `src-tauri/src/asr.rs`: builds the sherpa-onnx Parakeet TDT 0.6B v3
  recognizer and decodes audio, including the dropped-segment recovery and
  the long-recording chunking the app uses for its final transcript.
- `src-tauri/src/cleanup.rs`: spoken commands ("comma", "new line", ...).

It also reads the app's pinned download list, `src-tauri/downloads.json`.

```text
chirp-server serve [--listen ADDR:PORT] [--token-file PATH] [MODEL OPTIONS]
                   [--partial-interval-ms N]
chirp-server transcribe <file.wav> [MODEL OPTIONS]
chirp-server download-model [--models DIR] fp32|cpu

MODEL OPTIONS: --provider auto|cuda|cpu, --models DIR, --model-dir DIR
```

- `serve`: dictation over WebSocket at `ws://ADDR:PORT/dictate`, default
  `127.0.0.1:8765`. The model is loaded once at start and stays loaded.
- `transcribe`: prints the text of a 16 kHz WAV file exactly as `final`
  would have it (the app's complete-recording path, then spoken commands).
- `download-model`: fetches a model and checks its SHA-256 hashes (below).

`RUST_LOG=chirp_server=debug` logs every decode with its audio length and
time. The server never logs dictated text.

## How a dictation is decoded

Parakeet here is an offline recognizer: it has no streaming state. "Live"
therefore means decoding the audio received so far again and again:

1. Every 300 ms (`--partial-interval-ms`), when new audio has arrived and no
   decode is running, the audio so far is decoded on a blocking thread, off
   the connection's task. Audio keeps arriving meanwhile. After a decode the
   next one waits at least as long as that decode took, so the recognizer is
   busy at most half the time (this matters on the processor, where decoding
   a long dictation takes longer than the interval).
2. After each decode the server sends `partial` if it changed. `stable` grows
   by the words that the last two decodes agree on, word for word, after the
   words already stable; it never shrinks or changes. `tentative` is the rest
   of the newest decode. Partials are the recognizer's words, before spoken
   commands.
3. At `stop` the server waits for a running decode, decodes the audio once
   more unless the last decode already covered every sample, applies spoken
   commands, and sends `final`. `recognition_ms` is the time from receiving
   `stop` to having the recognized text (including that wait); `cleanup_ms`
   is 0.

`final` is the authoritative text. It is exactly what the app's own final
path produces for the same audio (a test checks this with the real model),
and it can differ from what `stable` promised: rarely in the words, more
often in punctuation or capitals.

**Why stable words are compared after the stable run, not from the start.**
A plain common prefix of the last two decodes stalls: when one early word
flips between decodes ("They" / "the", "said." / "said,"), nothing after it
can ever become stable. On 47 LibriSpeech clips decoded at 300 ms steps, the
plain prefix left 31% of the words stable before the end. Each decode is
therefore first aligned with the stable words (by edit distance over the
last six stable words, within three words of the same position, so a
changed, merged or split word does not lose the place), and the two decodes
are compared from there.

**Why 300 ms.** The interval decides what the agreement of two decodes is
worth: decodes close together see nearly the same audio and repeat each
other's mistakes. On 21 clips decoded at 150 ms steps, a stable word later
changed in 20% of cases (9% ignoring case and punctuation) when decodes
150 ms apart were compared, 7.7% (2.4%) at 300 ms. Requiring three decodes
300 ms apart halves that again (4%, 1.3%) but delays stable words by another
0.3 s; it is one constant (`AGREEING_DECODES` in `partial.rs`). The time
from `stop` to `final` does not depend on the interval (measurements below).

**Long dictations.** The app cuts recordings over 90 s near a pause, with a
second of overlap, and joins the texts (`asr::recording_chunks`,
`asr::merge_transcriptions`). The server cuts at exactly the same places:
once the undecided audio passes 90 s, the first chunk is decoded once and
its text kept, and later decodes cover only the rest. No decode covers more
than about 90 s, and the final text equals the app's for the whole
recording. Dictations are limited to 5 minutes.

**One dictation at a time.** The recognizer and the card serve one
dictation at a time. A second connection that sends `start` while one is
active waits up to 3 s for it to end, then gets `error` ("Another dictation
is in progress."). One person dictates at a time, so a second connection
usually means the previous dictation is still finishing its `final`; a
short wait covers that without queuing anyone for long.

**Other limits.** `start` must arrive within 10 s; during a dictation the
client must send something at least every 30 s; audio messages may be up to
1 s long (clients send 20 to 60 ms).

## Who may connect

- By default the server listens on `127.0.0.1` only and asks for nothing.
- `--listen` may be any address, but then `--token-file <path>` is required,
  and the server refuses to start without it. The file holds one line of at
  least 16 characters. Every connection must send
  `Authorization: Bearer <token>` with the WebSocket request, or it gets
  HTTP 401 before the upgrade. The token can also be required on loopback by
  giving `--token-file`.
- There is no TLS in the server. Put a reverse proxy in front that
  terminates TLS and forwards WebSockets and the `Authorization` header, for
  example Caddy:

  ```text
  dictate.tower.example {
      reverse_proxy 127.0.0.1:8765
  }
  ```

## Providers and models

`--provider auto` (the default) uses the graphics card when CUDA can run and
otherwise the processor, and says which and why in its first log lines:

```text
CUDA is available; loading on the graphics card
recognizer: graphics card (CUDA) (4 threads), model /models/sherpa/..., load 2088 ms, warmup 119 ms
```

or `CUDA not used: <reason>` followed by the processor line. Before creating
a CUDA session the server checks that this build links the GPU sherpa-onnx,
that the NVIDIA driver starts and sees a card, and that the CUDA libraries
onnxruntime's CUDA provider needs (CUDA runtime, cuBLAS, cuFFT, cuRAND,
cuDNN 9) load. `--provider cuda` fails instead of falling back.

As in the app:

- CUDA: the FP32 model (`downloads.json` group `fp32`), 4 threads.
- CPU: the int8 model (group `cpu`), cores clamped to 1..=6 threads (or
  `CHIRP_ASR_THREADS`). Without the int8 model the FP32 one is used.

Models live in the app's layout under a models root (`--models`, else
`$CHIRP_MODELS_DIR`, else `$XDG_CONFIG_HOME/com.chirp.app/models`):

```text
<models>/sherpa/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3/        fp32: encoder.onnx, encoder.weights, decoder.onnx, joiner.onnx, tokens.txt
<models>/sherpa/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8/   cpu
```

`chirp-server download-model [--models DIR] fp32|cpu` downloads a group's
files from the URLs pinned in `downloads.json`, in parallel byte ranges (one
connection to these hosts is often slow), checks every SHA-256 hash, and
moves the verified files into place with a `.verified` marker. Files already
in the staging directory with the right hash are not downloaded again. The
FP32 model is 2.5 GB, the int8 archive 0.5 GB.

## Build

Linux x86_64 with Rust (rustup) and a C toolchain.

Processor only (sherpa-onnx linked statically; one binary):

```bash
cd server
cargo build --release
```

The `sherpa-onnx-sys` build script downloads
`sherpa-onnx-v1.12.36-linux-x64-static-lib.tar.bz2`; offline, put it in a
directory and set `SHERPA_ONNX_ARCHIVE_DIR`.

Graphics card: link sherpa-onnx's CUDA 12 / cuDNN 9 shared libraries
(`sherpa-onnx-v1.12.36-cuda-12.x-cudnn-9.x-linux-x64-gpu.tar.bz2`, the
`lib` directory) and run with the CUDA 12 runtime, cuBLAS, cuFFT, cuRAND and
cuDNN 9 on the library path:

```bash
SHERPA_ONNX_LIB_DIR=/path/to/sherpa-onnx-gpu/lib \
  cargo build --release --no-default-features --features shared
```

The container image does exactly this.

## Container

`server/Containerfile` builds `chirp-server` with the GPU sherpa-onnx (its
archive pinned by SHA-256) and runs it on
`nvidia/cuda:12.9.1-cudnn-runtime-ubuntu24.04` as an unprivileged user
(uid 10001). The model is not in the image; it lives in a volume at
`/models`. From the repository root:

```bash
podman build -f server/Containerfile -t chirp-server .

# Once: the model into a volume (2.5 GB).
podman run --rm -v chirp-models:/models chirp-server download-model fp32

# A token, readable by uid 10001.
head -c 32 /dev/urandom | base64 > chirp-token

# Serve on the card. Inside the container it listens on 0.0.0.0, so the
# token is required (that is the image's default command).
podman run -d --name chirp --device nvidia.com/gpu=all \
  -v chirp-models:/models:ro \
  -v ./chirp-token:/run/secrets/chirp-token:ro \
  -p 127.0.0.1:8765:8765 chirp-server
```

A bind-mounted models directory must be readable by uid 10001 (and writable
for `download-model`). The image is about 5.3 GB, nearly all of it NVIDIA's
CUDA and cuDNN libraries.

## Measuring

`server/examples/dictate.rs` streams WAV files to a running server at
real-time speed in 20 ms messages, as a microphone would, and reports the
time to `ready`, the time from `stop` to `final`, the delay from a word's
audio being sent to the word appearing in `tentative` and in `stable`, and
the word errors against a reference text beside each WAV:

```bash
cargo run --release --example dictate -- --url ws://127.0.0.1:8765/dictate \
  --token-file chirp-token --timings <int8 model dir> clip.wav
```

`--timings` decodes each clip once locally to learn where each word ends
from the recognizer's token timestamps; without it, word ends are spread
evenly over the clip. `--trace` prints every partial.

### Measurements

2026-12-03, on an RTX 4080 SUPER 16 GB (driver 620.73.04) with a Ryzen 9
7900X, the container image above, interval 300 ms. LibriSpeech test-clean
clips of 3.2, 7.4 and 13.2 s, and of 29.5 and 60.7 s made by joining clips,
sent at real-time speed in 20 ms messages from a separate container on the
same machine, through an SSH tunnel to the server container's published
loopback port. CUDA: 7 runs per clip,
4 of them with a random 0 to 300 ms of silence before `stop` (so `stop`
lands at random points of the decode cycle). CPU (int8, 6 threads): 4 runs
per clip, 2 with that silence.

Time from `stop` to `final`, as the client saw it (the server's own
`recognition_ms` was within 1 ms):

| Audio | CUDA | CPU |
|---|---|---|
| 3 s | 39 to 43 ms | 66 to 83 ms |
| 7 s | 46 to 54 ms (once 84) | 137 to 252 ms |
| 13 s | 56 to 64 ms | 311 to 511 ms |
| 30 s | 86 to 124 ms | 0.59 to 1.06 s |
| 60 s | 159 to 167 ms (once 297) | 1.56 to 2.47 s |

That time is one decode of the whole dictation, plus the rest of a live
decode when `stop` arrives during one (the two outliers above). So on the
card the worst case is about two decodes: roughly 185 ms at 30 s and 325 ms
at 60 s of audio.

One decode of the audio so far, by length (median):

| Audio | 2 s | 5 s | 10 s | 20 s | 30 s | 60 s |
|---|---|---|---|---|---|---|
| CUDA | 38 ms | 44 ms | 52 ms | 73 ms | 91 ms | 161 ms |
| CPU | 55 ms | 113 ms | 200 ms | 420 ms | 650 ms | 1.6 s |

- Connection to `ready`: 0 to 4 ms (with the model loaded; the model loads
  at start in about 2 s, warmup about 110 ms on the card).
- Word delays on the card, from sending the audio that ends a word (from the
  recognizer's timestamps) to the word appearing at its place: `tentative`
  median −57 to +78 ms, 90th percentile 190 to 400 ms (Parakeet often
  names a word before its last sound has arrived); `stable` median 280 to
  405 ms, 90th percentile 500 to 700 ms. On the processor `tentative` is
  85 ms to 1.0 s at the median and `stable` 0.44 to 2.8 s, growing with the
  dictation's length.
- Card memory used by the server: 3.55 GB idle after warmup. It grows with
  the longest decode so far and is kept: 4.6 GB after 60 s dictations in
  one run, 6.7 to 7.7 GB in others (onnxruntime's memory arena; sherpa-onnx's
  API does not expose its settings). Card use while dictating: 9% on average
  (200 ms samples), 66% at most.
- Processor use of the server container: about a third of one core on
  average while dictating with CUDA; about 2.7 cores with the CPU provider.
- Text: in every run, `final` was identical to `chirp-server transcribe`
  on the same audio with the same provider. Against the references: 3, 7
  and 13 s without errors; 30 s one error and 60 s four (CPU five), all but
  one proper names ("Raoul" as "Rao", "Bragelonne", "Manicamp").

The interval was chosen by also running 150, 200 and 500 ms on the 7, 13
and 30 s clips: stop-to-final was the same at every interval (the decode at
stop dominates); shorter intervals made words appear in `tentative` up to
~100 ms sooner, at twice the card use and with more stable words that later
changed (see "Why 300 ms" above); 500 ms delayed `tentative` by 100 to
130 ms and `stable` by 250 to 380 ms.

## Tests

```bash
cd server
cargo test --release
```

The protocol tests run over a real socket with a fake recognizer: message
order, partials, cancel, bad input (format, text where audio is expected,
odd or oversized audio, more than the limit), the busy rule, the token
check, and that stable words are never taken back. One test uses the real
CPU model when it is installed (`CHIRP_TEST_MODEL_DIR`, else the int8 model
under the default models root; `CHIRP_TEST_WAV` for speech, else silence)
and checks that `final` over the WebSocket equals the app's path for the
same audio; it is skipped otherwise.

## Not there yet

- Language-model cleanup. `final` is the recognizer's text after spoken
  commands; `cleanup_ms` is 0. The step goes after recognition in
  `server/src/pipeline.rs`, with the start message's `context`.
- TLS: use a reverse proxy.
- Snippets and Words; resampling (audio must be 16 kHz); more than one
  dictation at a time.
- A service unit or quadlet for the container, and a client.
