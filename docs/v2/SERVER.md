# chirp-server

Status: 2026-12-03. A dictation server for Linux: a client streams live
audio over a WebSocket and gets text back, recognized on an NVIDIA graphics
card (or the processor). The protocol is in [PROTOCOL.md](PROTOCOL.md). This
is groundwork for a server mode; nothing here changes the Windows app.

## What it is

`server/` is a separate Cargo package, outside the app's build, with one
binary, `chirp-server`. It uses no Tauri, window, microphone or Windows API.
It compiles three of the app's files by path, so there is one of each, not
two:

- `src-tauri/src/asr.rs`: builds the sherpa-onnx Parakeet TDT 0.6B v3
  recognizer and decodes audio, including the dropped-segment recovery and
  the long-recording chunking the app uses for its final transcript.
- `src-tauri/src/cleanup.rs`: spoken commands ("comma", "new line", ...).
- `src-tauri/src/router.rs`: whether a dictation needs the cleanup model
  (see "Cleanup" below).

It also reads the app's pinned download list, `src-tauri/downloads.json`.

```text
chirp-server serve [--listen ADDR:PORT] [--token-file PATH] [MODEL OPTIONS]
                   [--partial-interval-ms N] [--rebuild-above-mb N] [--exit-idle-s N]
                   [CLEANUP OPTIONS]
chirp-server transcribe <file.wav> [MODEL OPTIONS]
chirp-server download-model [--models DIR] fp32|cpu
chirp-server clean --cleanup-url URL [--kind KIND] [--app CLASS] [CLEANUP OPTIONS]

MODEL OPTIONS: --provider auto|cuda|cpu, --models DIR, --model-dir DIR
CLEANUP OPTIONS: --cleanup-url URL, --cleanup-deadline-ms N (400), --cleanup-model NAME
```

- `serve`: dictation over WebSocket at `ws://ADDR:PORT/dictate`, default
  `127.0.0.1:8765`. The model is loaded once, in the background at start,
  and stays loaded: a dictation that starts meanwhile gets `ready` at once
  and its audio is received, and only its `stop` waits for the model. With
  `--exit-idle-s` the server stops when no dictation has come for that long
  (see "Running only around dictations").
- `transcribe`: prints the text of a 16 kHz WAV file exactly as `final`
  would have it (the app's complete-recording path, then spoken commands).
- `download-model`: fetches a model and checks its SHA-256 hashes (below).
- `clean`: runs the cleanup step on each line of standard input as `final`
  would for a dictation into `--kind`, and prints the decision, the time
  and the text. For trying the cleanup model without speaking.

`RUST_LOG=chirp_server=debug` logs every decode with its audio length and
time. The server never logs dictated text.

## How a dictation is decoded

Parakeet here is an offline recognizer: it has no streaming state. "Live"
therefore means decoding the audio received so far again and again.
`--partial-interval-ms 0` turns that off, for a client that shows no words
while you speak: no `partial` is sent and nothing is decoded before `stop`,
except the whole chunks of a long dictation (step 4), which never change.
The final text is the same either way. `stop` to recognized text stayed in
the same range without live decoding: 20, 59 and 53 ms for recordings of
2.2, 6.8 and 10.2 s on the RTX 4080 SUPER (one run each).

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
   commands, runs the cleanup step when there is one (below), and sends
   `final`. `recognition_ms` is the time from receiving `stop` to having the
   recognized text (including that wait); `cleanup_ms` is the cleanup
   step's time, 0 when there is none or it was skipped.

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

## Cleanup

With `--cleanup-url`, `final` is rewritten by S1-mini by Superwhisper, a
0.6B model made for one job: turning a raw transcript into written text.
It removes fillers, resolves self-corrections and restarts to what the
speaker landed on, adds punctuation, writes numbers, times, money and
addresses in written form ("three thirty" as "3:30", "support at example
dot com" as "support@example.com"), and makes lists and email layout when
asked. It is not a chat model and does not follow instructions in the
text. It is English only, and the server does not detect the language:
give `--cleanup-url` only to a server that is dictated to in English. Without
`--cleanup-url` there is no cleanup and `final` is exactly as before.

The model runs in llama.cpp's `llama-server` next to `chirp-server`,
which talks to its OpenAI-compatible `/v1/chat/completions`. S1-mini is
Apache 2.0 with a naming clause (its LICENSE and NOTICE come with the
model). The GGUF build is 462 MB:

```bash
mkdir -p models && curl -L -o models/s1-mini-q4_k_m.gguf \
  https://huggingface.co/superwhisper/s1-mini-GGUF/resolve/main/s1-mini-q4_k_m.gguf
# sha256 3b41ebe2502cbd03e811d5d16b022f5ab551eda58d62597d152f89535003c634

podman run -d --name s1-mini --device nvidia.com/gpu=all \
  -v ./models:/models:ro -p 127.0.0.1:8770:8080 \
  ghcr.io/ggml-org/llama.cpp:server-cuda \
  -m /models/s1-mini-q4_k_m.gguf --jinja \
  --chat-template-kwargs '{"enable_thinking":false}' --temp 0 \
  -ngl 99 -c 2048 -np 1 --host 0.0.0.0 --port 8080

chirp-server serve ... --cleanup-url http://127.0.0.1:8770
```

The flags: `--jinja --chat-template-kwargs '{"enable_thinking":false}'`
turns thinking off, which S1-mini needs (with thinking on it returns an
empty think block and nothing else; `--reasoning-budget 0` is not the same
and makes it worse); `--temp 0` is greedy decoding; `-ngl 99` puts every
layer on the card; `-c 2048 -np 1` is one slot of 2,048 tokens, which is
what one dictation needs and what keeps the card memory down (below).
`chirp-server` also sends thinking-off and temperature 0 with every
request, so a server started without those flags still works.

What the step does, after spoken commands:

1. **Decide.** Terminals and code editors (`context.kind` `terminal`,
   `code`) are never cleaned: S1-mini writes sentences, so "git commit dash
   m fix the login timeout" would become "Git commit -m fix the login
   timeout and push to origin main." with a capital and a period. One or two
   words are never cleaned. Otherwise the app's router decides
   (`router::needs_llm`): text over ten words, or shorter text with a
   filler, a self-correction, a formatting cue, a spoken number, a repeated
   word or a line break, or going to an email client or a document or code
   app (by window class), goes to the model; short plain text ("I'll be five
   minutes late") is already right and is not sent. Email always goes.
2. **Choose the control line** from `context.kind`. One table in
   `server/src/normalizer.rs`:

   | `kind` | Control line |
   |---|---|
   | `email` | `[Styling: semi-formal] [Structure: lists] [Context: email]` |
   | `chat` | `[Styling: semi-formal] [Structure: prose] [Context: general]` |
   | `other` | `[Styling: semi-formal] [Structure: lists] [Context: general]` |
   | `terminal`, `code` | no cleanup |

   `semi-formal` everywhere: `casual` and `semi-casual` write everything or
   every sentence start in lowercase, drop apostrophes and keep "um"
   (measured), which is worse than the recognizer's own text; `formal`
   expands every contraction, which changes the speaker's voice. Chat stays
   prose (a chat message rarely wants bullets); email gets S1-mini's email
   layout (greeting, body, sign-off on their own lines, only when spoken).
   The recognizer's punctuated text is sent as it is: lowercasing it and
   removing the punctuation first, the shape S1-mini was trained on, gave
   the same or worse results on the same inputs.
3. **Clean** with S1-mini's exact system prompt, the control line and the
   text; `max_tokens` 1.3 × the input's tokens + 32 (the model card's
   ceiling). Text over 2,400 characters (about 600 tokens) is cut at
   sentence ends and the pieces cleaned in turn, so a request fits the
   2,048-token context.
4. **Never slower than the deadline, never worse than no cleanup.** If
   the whole step has not finished within `--cleanup-deadline-ms` (400 by
   default) of the recognized text, or the endpoint is unreachable,
   answers an HTTP error or something that is not a chat completion, cuts
   the reply at `max_tokens`, returns nothing for text that is not only
   filler, or returns text far longer (over 1.5 × + 20 characters) or far
   shorter (under a quarter, for inputs of 40 characters or more) than the
   input, the uncleaned text is sent and the reason is logged. The text
   itself is never logged.

The step runs entirely after `stop`. Cleaning the stable sentences while
the person was still talking, and only the last one at `stop`, was built
and measured: on the live clips below it saved nothing measurable (121 vs
122 ms at 13 s, 253 vs 254 ms at 30 s: the final decode's punctuation
rarely matched the stable text exactly, so the early work was redone), and
cleaning sentences separately made the text worse: in five multi-sentence
dictations, "Friday? I mean Saturday." kept both days, "Tuesday. Actually
no, he said Wednesday." kept the correction, and two lists said over
several sentences stayed prose. Only the last one was the same.

### Cleanup measurements

2026-12-03, the same machine as below; `llama-server` from
`ghcr.io/ggml-org/llama.cpp:server-cuda` with S1-mini Q4_K_M, the flags
above, and `chirp-server` from the container image, both on the card.

Card memory of `llama-server`:

| Flags | Idle | After use |
|---|---|---|
| no `-c`, `-np` (the defaults) | 5,208 MiB | 5,212 MiB |
| `-c 2048 -np 1` | 914 MiB | 918 MiB |
| `-c 2048 -np 1 -b 256 -ub 256` | 900 MiB | 904 MiB |
| `-c 2048 -np 1 -b 128 -ub 128` | 892 MiB | 896 MiB |
| `-c 1536 -np 1 -b 256 -ub 256` | 842 MiB | 846 MiB |

Speed was the same with each (`-fa on` changed nothing either). Smaller
batches save only 14 to 22 MiB, and a context under 2,048 tokens would
limit a request to fewer than about 600 input tokens, so `-c 2048 -np 1`
it is: about 0.9 GB. The rest is the model and the CUDA runtime.

Time for one request, median of 7 with varying text (so only the system
prompt is cached): 15 words 30 ms, 50 words 86 ms, 150 words 253 ms. It is
nearly all generation, about 1.5 ms per output token, so about 1.6 ms per
word. The 400 ms deadline therefore covers about 200 to 250 words, roughly
80 to 90 s of speech; longer dictations are sent uncleaned.

Time from `stop` to `final` for LibriSpeech clips (plain read speech, sent
as chat), 6 runs each, 3 of them with 0 to 300 ms of silence before
`stop`:

| Audio | No cleanup | With cleanup | `cleanup_ms` |
|---|---|---|---|
| 3 s | 36 ms | 35 ms | 0 (10 plain words: not sent) |
| 7 s | 45 ms | 88 ms | 42 to 47 ms |
| 13 s | 56 ms | 122 ms | 66 to 70 ms |
| 30 s | 93 ms | 254 ms | 159 to 162 ms |

(medians; `recognition_ms` did not change.) Book prose has nothing to
clean, and S1-mini left these texts as they were.

Five dictation-like clips from the bench corpus (`bench/corpus`, synthetic
voices with fillers and corrections), through the WebSocket, then six
dictation-like texts sent with `chirp-server clean`. Before is the
recognizer's text after spoken commands:

| Clip, kind | Before | After | `cleanup_ms` |
|---|---|---|---|
| chat-05, chat | Stand-up is moved to 10 30 tomorrow, no wait, 11, because Joris has the dentist. | Stand-up is moved to 11, because Joris has the dentist. | 35 |
| email-03, email | Hi Ingrid, uh, the Q3 invoice from Hetzner is attached, sorry it's late, um, the amount is €187.40, and the other one from Anthropic I'll forward separately, thanks, Peter. | Hi Ingrid,<br><br>The Q3 invoice from Hetzner is attached. Sorry, it's late. The amount is €187.40, and the other one from Anthropic I'll forward separately.<br><br>Thanks,<br>Peter | 84 |
| list-03, other | First, call the accountant about the VAT return. Second, um, renew the domain for Crashvelt. Third, order a new mic, the Sure 1, uh, MV7 Plus. | First, call the accountant about the VAT return. Second, renew the domain for Crashvelt. Third, order a new mic, the Sure 1, MV7 Plus. | 73 |
| ramble-02, chat | Can you book the room for, um, six people, scratch that, eight people, sun and thidges are joining too, for Thursday afternoon, like from 2 to uh, 4, no, 3 30. | Can you book the room for eight people, sun and thidges are joining too, for Thursday afternoon, like from 3:30? | 58 |
| prompt-02, other | Explain the difference between um a mutex and a a rw lock in rust, and when I should use which, keep it short. | Explain the difference between a mutex and a RW lock in Rust, and when I should use which, keep it short. | 51 |
| code-04, terminal | Cargo built, a dash-release dash dash features CUDA. | (not sent) | 0 |
| text, chat | Um, so I was thinking we could, uh, push the launch to next week because the, the designs aren't ready yet. | So I was thinking we could push the launch to next week because the designs aren't ready yet. | 50 |
| text, chat | Can you send me the, can you forward me the deck from Tuesday? | Can you forward me the deck from Tuesday? | 20 |
| text, other | Let's meet on Tuesday at three, no wait, Wednesday at three thirty. | Let's meet on Wednesday at 3:30. | 25 |
| text, other | For the release we need to update the changelog, bump the version number, run the full test suite and tag the commit. | For the release we need to:<br>- Update the changelog.<br>- Bump the version number.<br>- Run the full test suite.<br>- Tag the commit. | 56 |
| text, other | I think the budget is around twenty five thousand dollars, sorry, twenty seven thousand, for the whole quarter. | I think the budget is around $27,000 for the whole quarter. | 38 |
| text, chat | Okay so, like, the main thing is that the API, you know, it times out after thirty seconds and we need to, um, make it retry. | Okay, so the main thing is that the API times out after 30 seconds, and we need to make it retry. | 45 |

The mistakes: ramble-02 dropped "from 2 to" (the speaker corrected only
the end time, "4, no, 3 30"); list-03 stayed prose (S1-mini makes lists
from enumerations within a sentence, not from "First, ... Second, ..."
sentences); "Sure 1" and "Crashvelt" are the recognizer's errors, which
S1-mini cannot know about (the app's Words and dictionary are not used
here).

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

## Card memory

On the card the recognizer holds about 3.55 GB when idle: 264 MB is the
process's CUDA context (measured with the recognizer dropped), the rest is
onnxruntime's memory arena holding the FP32 weights (2.5 GB) plus room for
decoding. The arena grows as a dictation's decodes get longer, in doubling
steps, and never gives memory back. After dictations of growing length on
one server (one run each, memory after each):

| Dictation | 3 s | 7 s | 13 s | 30 s | 66 s | 87 s |
|---|---|---|---|---|---|---|
| Card memory | 3,578 MiB | 3,578 | 3,578 | 4,604 | 6,652 | 8,700 |

Where the steps come varies from run to run (another run stayed at 3,560
after 30 s and reached 4,584 after 66 s). It is the live decoding that
grows it: one 87 s decode alone, by sherpa-onnx's own command-line program,
peaks at 3.6 GB.

sherpa-onnx 1.12.36 offers no control over this: its C API sets only the
CUDA device and the cuDNN algorithm search, onnxruntime has no documented
environment variable for its CUDA arena, and the arena shrinking
onnxruntime has is a per-run option that sherpa-onnx does not pass.
sherpa-onnx 2.0 (2.0.3 tried, with onnxruntime 1.28.2) takes a provider
config file (`--provider cuda:<file>`) whose keys go to the CUDA provider
and the session. `src-tauri/src/asr.rs` compiles against it unchanged.
Measured with the same dictations:

| sherpa-onnx 2.0.3 | Idle | After 13 s | After 30 to 87 s | One decode |
|---|---|---|---|---|
| defaults | 3,564 MiB | 3,598 | 4,624, then 7,696 | about 2 times slower (3 s: 82 ms to `final`, 1.12.36: 36 ms) |
| `arena_extend_strategy=kSameAsRequested` | 2,824 | 5,244 | the server crashed on the 30 s dictation (an arena allocation failed inside a decode) | same as defaults |
| the same with `session.use_device_allocator_for_initializers=1` | 2,824 | 5,150 | crashed the same way | same |

So a newer sherpa-onnx is slower and its arena options trade a lower idle
figure for faster growth and a crash. `gpu_mem_limit` caps the arena by
failing the decode that needs more, which is worse.

The server therefore gives the memory back itself (`server/src/memory.rs`):
after a dictation, while it still holds the recognizer's slot, it reads
its own card memory from the NVIDIA driver (NVML; inside a container the
driver reports the container's process IDs), and if it is above
`--rebuild-above-mb` (4096 MiB by default; 0 turns this off), it drops the
recognizer and loads it again in the background. The default rebuilds
after the arena's first step (3.6 to 4.6 GB): a threshold near 4.5 GB
would sit a few megabytes under that step and flip on noise.

Measured: 7,656 MiB before, 264 MiB with the recognizer dropped, 3,590 MiB
after; a rebuild takes 1.6 to 2.3 s (the model is read again from the page
cache and warmed up). The old recognizer is dropped before the new one
loads, so the two never hold the card together. A dictation that starts
during a rebuild gets `ready` at once and its audio is received as always;
its live decodes wait for the new recognizer (a 7 s dictation started right
after a rebuild began showed its first partial at 1.8 s instead of about
0.4 s, and its `final` took the usual 45 ms), and `stop` waits for it if it
comes first (a 1 s dictation started at the same moment took 1.13 s from
`stop` to `final` instead of 36 ms). If loading fails, it is tried again
every 10 s, and `stop` waits up to 30 s before answering with an error.

What else was tried for a smaller footprint, on the same clips:

- **int8 model on the card** (the app's CPU model): 452 MiB idle, but
  slow (probably quantized operators the CUDA provider has no kernels for,
  run on the processor instead): `stop` to
  `final` was 85 ms at 3 s, 462 ms at 13 s, 900 ms at 30 s and 1.26 s at
  66 s (FP32: 36, 55, 89 and 163 ms), and the arena still grew to 2.4 GB.
  Not usable.
- **FP16 model** (converted from the FP32 one with onnxconverter-common,
  integer length arithmetic kept in FP32, inputs and outputs FP32 for
  sherpa-onnx): the same text as FP32 on the ten clips compared, but the
  same 3,568 MiB idle (the arena reserves its blocks in powers of two, so
  1.25 GB of weights take the same blocks as 2.5 GB) and the same growth,
  with slower and more uneven decodes (longest live decode about 175 ms at
  any length, `stop` to `final` 158 ms at 7 s in one run). With sherpa-onnx
  2.0's `kSameAsRequested` it peaked 0.3 GB under FP32 in single decodes,
  but that option crashes in live use (above). Not worth it.
- Threads (`CUDA_THREADS`, 4) are processor threads and do not change card
  memory; not changed.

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

## Running only around dictations

A graphics card that is also used for other things (games) should not hold
4.5 GB for a dictation server all day. With systemd socket activation the
server runs, and holds memory, only around dictations:

- systemd holds the port. The first connection starts the server and waits
  in the socket meanwhile. Started this way (`LISTEN_PID` and `LISTEN_FDS`
  set), `chirp-server` serves on the socket systemd passes; leave out
  `--listen`. Podman hands the socket on to the container.
- The server accepts the dictation at once and receives its audio while the
  model loads (about 2 s); the cleanup step's first request is tried until
  its endpoint answers, and a dictation that ends before that waits for it.
- `--exit-idle-s N` stops the server when no connection has been open for N
  seconds. Stopping the process is the only way to give all of the card
  memory back: dropping the recognizer inside a running process leaves the
  CUDA context (264 MB).

Units for a Podman Quadlet (the socket is a plain systemd unit of the same
name as the container's service):

```ini
# chirp.socket
[Socket]
ListenStream=127.0.0.1:8765
NoDelay=true
[Install]
WantedBy=sockets.target

# chirp.container
[Unit]
Wants=chirp-cleanup.service
[Container]
Image=chirp-server
AddDevice=nvidia.com/gpu=all
Network=host
Volume=chirp-models:/models
Exec=serve --provider cuda --exit-idle-s 300 --cleanup-url http://127.0.0.1:8766
[Service]
Restart=on-failure
```

The cleanup model's unit (llama-server) gets `StopWhenUnneeded=yes` and no
`[Install]` section: `Wants=` starts it with the server, and it stops when
the server has.

Measured on the RTX 4080 SUPER, the server stopped and the card empty, one
dictation of a 2.2 s recording through a TLS reverse proxy: the container
was up and accepting 0.14 s after the connection arrived, the cleanup model
answered after 0.53 s, the recognizer was loaded after 2.26 s, and `final`
came 229 ms after `stop`. So only a dictation shorter than about 2.3 s
waits for the cold start, and only until 2.3 s after it began. With the
server warm, the same recording's `final` came 20 ms after `stop`. Five
minutes after the last dictation both processes had stopped and held no
card memory.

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
- Card memory used by the server: 3.55 GB idle after warmup, growing with
  long dictations until the recognizer is rebuilt (see "Card memory"
  below). Card use while dictating: 9% on average (200 ms samples), 66% at
  most.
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

`tests/cleanup.rs` runs the cleanup step against a fake chat-completions
endpoint: the request S1-mini needs (system prompt, control line per kind,
thinking off, temperature 0, `max_tokens`), skipping, the deadline, every
fallback (HTTP errors, not JSON, no choices, cut off, empty, think block
only, far too long or short, nothing listening), and `final` with
`cleanup_ms` in a real dictation. `tests/memory.rs` checks the recognizer
rebuild with fake recognizers and a fake memory probe: none below the
threshold, one above it, and a dictation started during a rebuild gets
`ready` at once and its `final` from the new recognizer.

The protocol tests run over a real socket with a fake recognizer: message
order, partials, cancel, bad input (format, text where audio is expected,
odd or oversized audio, more than the limit), the busy rule, the token
check, and that stable words are never taken back. One test uses the real
CPU model when it is installed (`CHIRP_TEST_MODEL_DIR`, else the int8 model
under the default models root; `CHIRP_TEST_WAV` for speech, else silence)
and checks that `final` over the WebSocket equals the app's path for the
same audio; it is skipped otherwise.

## Not there yet

- Cleanup in languages other than English (S1-mini is English only), and
  the app's Words as spellings for the cleanup.
- TLS: use a reverse proxy.
- Snippets and Words; resampling (audio must be 16 kHz); more than one
  dictation at a time.
- A service unit or quadlet for the container, and a client.
