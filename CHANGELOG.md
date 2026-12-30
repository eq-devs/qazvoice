## 0.0.9

- New optional recognizer `stt-kk-tiny` (`QazStt.compactModelId`): a 39 MB
  download instead of 228 MB for `stt-kk` with punctuation. It is
  [TinyASR](https://github.com/dkaraush/tinyasr) by Telegram (Apache-2.0) and
  writes punctuation, capitals and digits itself, so `punct-kk` is not needed.
  Like every model it is downloaded only when the app asks for it, and
  `stt-kk` stays the default. It is less accurate on short, informal
  recordings. Word error rate through the plugin, with `stt-kk` in brackets:
  15.6% (11.4%) on Common Voice Kazakh, 7.9% (7.0%) on FLEURS Kazakh.
- `QazStt.hasBuiltInPunctuation(model)` tells whether a recognizer needs
  `punct-kk` for punctuation.
- The example app chooses between the three recognizers, and downloads one
  from the same place, while the current one keeps working.

## 0.0.8

- Punctuation no longer turns characters it does not know into `<unk>`. Its
  vocabulary has no Latin letters, so "менің iPhone телефоным" came out as
  "Менің <unk><unk>…"; the same happened to `$`, `№` and emoji, with any
  recognizer, in hotwords and in `QazText.punctuate`. They are now kept as
  written.
- The high-accuracy recognizer (`stt-kk-giga`) no longer writes Kazakh in Latin
  letters, which it did on some short utterances. Word error rate, with
  punctuation: 11.7% instead of 17.8% on Common Voice Kazakh (536 recordings),
  6.5% instead of 6.6% on FLEURS Kazakh (856), 9.6% as before on FLEURS Russian
  (300). It now writes foreign names in Cyrillic; add a name to `hotwords` to
  get your spelling where the two are close enough.
- The models are unchanged: nothing has to be downloaded again. The output of
  `stt-kk` is the same on the 736 recordings compared.

## 0.0.7

Measured against 0.0.6 with ONNX Runtime 1.22 on a 4-core x86-64 Linux machine
(the app's own memory, without mapped files) and on an Apple M4 Pro (the peak
memory footprint of the process). A phone is still to be measured.

- Memory. On 64-bit devices a loaded model's weights are mapped from the model
  files instead of copied into memory, and the recognizer and the punctuation
  model no longer keep ONNX Runtime's second copy of their quantized weights.
  At the peak, on the M4 Pro: 179–233 MB instead of 330–367 MB while speaking,
  105–108 MB instead of 429 MB while recognizing, 115 MB instead of 549 MB
  with punctuation. On x86-64: 133 MB instead of 272 MB with the voice, 87 MB
  instead of 371 MB with the recognizer, 97 MB instead of 571 MB with
  punctuation, 40 MB instead of 536 MB with the high-accuracy recognizer. The
  output is the same bit for bit. Doing without the second copy costs the
  recognizer 9–20% of the speed gained below.
- Memory while speaking no longer grows without limit with the sentence. The
  voice's working memory was a quarter of a megabyte for every 12 ms of a
  sentence. A sentence longer than 4.5 s of audio is now made in several runs:
  for a sentence of 12 s, 211–297 MB instead of 443–463 MB on the M4 Pro and
  131–166 MB instead of 308 MB on x86-64, 2–4% slower on such a sentence (each
  cut repeats 0.3 s of audio). Shorter sentences are made as before.
- Recognition speed. Audio that is not at 16 kHz is resampled about 75 times
  faster (0.14 ms per second of audio instead of 10 ms), and the features of
  both recognizers are computed 5.7 times faster. On x86-64 a 22 kHz file is
  recognized 70–82 times faster than real time instead of 43–44 (63–65 instead
  of 42–43 with punctuation), and 63–69 instead of 37–39 with the
  high-accuracy model. On the M4 Pro, on battery: 76–89 instead of 46, and
  56–79 instead of 40–54 with punctuation. The recognized text and its times
  are the same. The voice is as fast as before.
- Models load faster: the recognizer with punctuation in 0.46 s instead of
  0.73 s on x86-64 and 0.62 s instead of 0.80 s on the M4 Pro, the voice in
  0.26 s instead of 0.35 s on x86-64.
- Interim results adapt to the device: the next one waits at least twice as
  long as the last one took, so they take a third of the engine at most.
  Before, on a slow device or late in a long utterance, they could take most
  of it and delay the final result.
- `saveAudio` writes the file sentence by sentence. A long text no longer
  needs three copies of its whole audio in memory, and a failed synthesis
  leaves no partial file.
- Fixed: after an utterance was cut at `maxSegment`, speech that ended within
  the next 0.25 s was lost, and a pause that began before the cut did not end
  the next utterance on time.
- Fixed: a `minSilence` under 20 ms made the recognizer return nothing.
  `minSilence` is now kept within 100 ms–10 s and `maxSegment` within 1–60 s.
- Fixed: `transcribeFile` sized its read buffer from the sample rate and
  channel count in the file's header, unchecked. Rates outside
  4,000–384,000 Hz and channel counts outside 1–8 are refused with a
  `QazEngineError` of kind `audio`, in sessions too.
- Fixed: infinite sample values made a recognizer without Silero deaf until
  it was reset. Samples that are not numbers count as silence.
- Fixed: the level reported during `speak` drifted behind the audio, by up to
  23 ms for each chunk played (seconds by the end of a long text).
- Fixed: with `numbersToDigits`, numbers said one after another were added
  up: "нөл нөл жеті" gave "7" and "он бес он алтыншы" gave "31-шы". They are
  written apart now: "0 0 7", "15 16-шы".
- Fixed: a word within reach of two hotwords became the one given first, even
  when it was the other one already. The closer one wins now.
- Fixed: planning a text to read aloud took time with the square of its
  length: 2.2 s for 200,000 characters and 42 s for a million on x86-64,
  before the first sound. Now 0.04 s and 0.16 s.
- Fixed: a long stretch with no sentence end (a list, a chat log) was kept
  once for each piece of it, so 300,000 such characters took 2.2 GB. A
  sentence in `TtsChunk.text` now has at most 1,000 characters, and a longer
  stretch is read as several sentences: 14 MB.
- `sentencePause` must be within 0–60 s (`RangeError` otherwise, as for
  `speed`).
- iOS: model files are kept readable while the device is locked, also in apps
  that set complete data protection, so speech in the background keeps working
  with mapped models.
- The README has a new section, Limits, with every range the plugin accepts
  and what happens outside it.
- The prebuilt libraries no longer name the home folder of the machine they
  were built on. It was part of the source paths in their panic messages.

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
