# Dictation protocol

How a Chirp client talks to a Chirp server: the client records the
microphone and pastes; the server runs speech recognition and cleanup on a
machine with a graphics card. The Linux client in `client/` speaks it.

## Connection

One WebSocket connection per dictation, to the server's dictation URL, for
example `ws://tower.example:8765/dictate` (`wss://` works the same way over
TLS). Control messages are JSON in text frames; audio goes in binary frames.

## Messages, in order

1. **Client → server, text:** `start`, with the audio format and what the
   focused app is.

   ```json
   {"type":"start","sample_rate":16000,"format":"s16le","channels":1,
    "context":{"app":"<window class>","title":"<window title>","kind":"terminal"}}
   ```

   `kind` is one of `terminal`, `chat`, `email`, `code`, `other`. `app` and
   `title` may be empty: there is no focused window, or the client withholds
   the title (password managers, private browser windows).

2. **Server → client, text:** `{"type":"ready"}` once it can take audio.

3. **Client → server, binary:** raw PCM, signed 16-bit little-endian, mono,
   16 kHz, in chunks of 20 to 60 ms (640 to 1920 bytes) as recorded. The
   client starts recording before it connects, so the first frames after
   `ready` carry the audio buffered meanwhile; live audio follows.

4. **Server → client, text, optional, any number:** a live transcript.

   ```json
   {"type":"partial","stable":"text that won't change","tentative":"text that may"}
   ```

5. **Client → server, text:** `{"type":"stop"}` when the key is released
   (all audio has been sent before it), or `{"type":"cancel"}` to throw the
   dictation away. After `cancel` the server closes the connection and sends
   nothing more.

6. **Server → client, text:** the result, then the server closes.

   ```json
   {"type":"final","text":"...","audio_seconds":3.2,"recognition_ms":95,"cleanup_ms":640}
   ```

   `text` may be empty (nothing was said). On failure, at any point, the
   server sends `{"type":"error","message":"..."}` instead and closes;
   `message` is one short sentence a person can read.

Either side ignores message types it doesn't know, so new ones can be added
without breaking older peers.

## Timeouts (client side)

- No `ready` within 5 s of starting: the dictation fails ("The server
  doesn't answer.").
- No `final` within 10 s of `stop`: the dictation fails ("The server took too
  long to answer.").
- A connection closed before `final` is a failure ("Lost the connection to
  the server.").

A server should treat a connection that closes without `stop` like `cancel`.
