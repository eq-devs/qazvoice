## 0.0.6

- `QazTts.stop()` and cancelling a `synthesize` stream now stop the synthesis
  inside the engine, in the middle of a sentence. Before, the engine finished
  the sentence it was working on (seconds for a long one) before it took the
  next request. On an Apple M4 Pro the running synthesis now ends 15–90 ms
  after the stop; the next request starts at once. A stopped sentence is not
  cached. `close()` while speaking returns at once too.
- Currency before an amount is read after the whole amount: "$1 000 000" →
  "бір миллион доллар", "$3,5" → "үш бүтін оннан бес доллар", "$5 млн" →
  "бес миллион доллар". Before, only the first group of digits was read as the
  amount.
- The install snippet in the README pointed at `^0.0.1`.

## 0.0.5

- Speech starts sooner. The voice is now two files (`tts-kk` version 2: text
  encoder and vocoder), and `speak` plays the beginning of the first sentence
  while the rest is still being synthesized. The chunks are sized from the speed
  measured on the device (with a 40% margin), so that playback does not run out
  of audio and the next sentence is ready in time; a device that is too slow
  gets whole sentences, as before. The waveform is unchanged; the loudness of a sentence played this way
  is set from the speaker's earlier sentences (its own peak is not known yet)
  and eased down if it turns out louder. On an Apple M4 Pro (2 threads) the first
  audio of a 3–5 s sentence comes after 0.19–0.26 s instead of 0.8–1.4 s. Not
  measured on phones yet: the gain grows with how much faster than real time the
  device synthesizes, and is small on a phone that manages only 1.1–1.6×.
- The voice loads faster (0.41 s instead of 0.77 s on the same Mac): two smaller
  graphs, stored with ONNX Runtime's graph optimizations already applied.
- `QazTts.synthesize(text, lowLatency: true)` gives the same early chunks to your
  own player. Without the flag it returns one chunk per piece, as before.
- Apps that have `tts-kk` version 1 installed keep working with it.
  `QazModel.updateAvailable` is true for it and `download()` installs version 2
  (119 MB download, same size on disk).
- For custom backends: `TtsStreamBackend` (optional) and `TtsInfo.streaming`.

## 0.0.4

- More accurate recognition: the default model's word error rate on FLEURS Kazakh
  drops from 10.3% to 9.3%. The upstream NVIDIA tokenizer sometimes produces
  corrupted pieces ("тағы басқаиғи" for "табиғи", "басқаасшысы" for "басшысы");
  these are now repaired in post-processing.
- Optional high-accuracy recognizer `stt-kk-giga` (GigaAM Multilingual, MIT):
  `QazStt.open(model: QazStt.highAccuracyModelId)`. On FLEURS Kazakh: 7.8% WER vs
  9.3%, about 1.6× slower (still 36× faster than real time on the emulator),
  253 MB download. The default model is unchanged.
- TTS look-ahead: synthesis keeps running up to 30 s ahead of playback, so short
  slow-downs no longer cause gaps between sentences.
- TTS cache: recently synthesized sentences are reused (`QazTts.open(cacheBytes:)`,
  8 MB by default), so repeated prompts play instantly.
- Attribution for the voice now cites the KazakhTTS paper, as ISSAI requests.

## 0.0.3

- Smaller downloads: large model files are fetched as zstd copies and unpacked in
  the background (Android download service / iOS download queue, never the UI
  thread). Both the compressed file and the unpacked result are checked against
  SHA-256. Downloads: speech recognition 196 → 153 MB, punctuation 114 → 75 MB,
  voice 128 → 119 MB.
- `QazModel.downloadSize` is now the bytes downloaded; new `QazModel.diskSize` is
  the installed size. `checkDevice` includes room for unpacking.
- The voice runs once while loading (warm-up), so the first sentence starts sooner.

## 0.0.2

- iOS support (iOS 15.1+, arm64 devices and Apple-silicon simulators), same Dart API:
  background `URLSession` downloads (continue while the app is suspended or was
  terminated by the system; resume data kept on pause), SHA-256 verification,
  `AVAudioEngine` playback and microphone capture, `AVAssetReader` decoding of
  audio/video files, AAC (.m4a) export, memory-warning release.
  The native engine ships as a dynamic framework inside the package (Swift Package
  Manager and CocoaPods both supported).

## 0.0.1

First release (Android).

- `QazTts`: on-device Kazakh speech synthesis with 6 voices, streaming by sentence,
  built-in playback with sentence highlighting and level, WAV / M4A export.
- `QazStt`: on-device recognition from the microphone (interim + final results,
  voice activity events, auto-stop), from PCM you feed, and from audio/video files.
  Optional punctuation, numbers as digits, Latin output, hotwords.
- `QazText`: Cyrillic ⇄ Latin, number words ⇄ digits, sentence split, punctuation.
- Model manager: background downloads in a foreground service with a notification,
  resumable, SHA-256 verified, retries with backoff, mirror failover, pause / resume /
  cancel, Wi-Fi only, free-space checks, re-attach after restart.
- `QazVoice.useMock()` for tests.
