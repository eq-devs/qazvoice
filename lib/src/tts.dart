import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:flutter/foundation.dart';

import 'audio.dart';
import 'backends.dart';
import 'engine.dart';
import 'errors.dart';
import 'voice.dart';

/// Output formats of [QazTts.saveAudio].
enum QazAudioFormat {
  /// 16-bit PCM WAV.
  wav,

  /// AAC in an MPEG-4 container (small; good for sharing).
  m4a,
}

/// A synthesized piece of speech, tied to the sentence it reads.
@immutable
class TtsChunk {
  const TtsChunk({
    required this.pcm,
    required this.index,
    required this.text,
    required this.start,
    required this.end,
    required this.sampleRate,
    required this.pauseSamples,
  });

  /// 16-bit mono PCM at [sampleRate], including the pause after the piece.
  /// With `lowLatency`, the first piece may come as several chunks in a row
  /// (same [text], [start] and [end]); the pause is in the last of them.
  final Int16List pcm;

  /// 0-based position in the stream.
  final int index;

  /// The source sentence as written (several chunks may share one). It has
  /// at most 1,000 characters: a longer stretch with no sentence end in it
  /// is read as several sentences.
  final String text;

  /// UTF-16 span of [text] in the input string (`input.substring(start, end)`).
  final int start, end;
  final int sampleRate;

  /// Trailing silence included in [pcm].
  final int pauseSamples;

  Duration get duration =>
      Duration(microseconds: pcm.length * 1000000 ~/ sampleRate);

  @override
  String toString() => 'TtsChunk($index, "$text", $duration)';
}

/// On-device Kazakh text-to-speech (model `tts-kk`).
///
/// ```dart
/// final tts = await QazTts.open();
/// await tts.speak('Сәлеметсіз бе! Бүгін күн ашық.', speaker: 2);
/// ```
///
/// Model loading and synthesis run on a background isolate. One [QazTts]
/// speaks one text at a time; [speak] stops the previous one.
class QazTts extends ModelEngine {
  QazTts._(this._backend, this._voicePath, this.sampleRate, this.speakers,
      this._threads, Duration? idleTimeout)
      : super(idleTimeout);

  /// Model id used by this engine.
  static const modelId = 'tts-kk';

  final TtsBackend _backend;
  final String _voicePath;
  final int _threads;

  /// Output sample rate (22050 for `tts-kk`).
  final int sampleRate;

  /// Speaker names in id order (`speaker:` index into this list).
  final List<String> speakers;

  final ValueNotifier<bool> _speaking = ValueNotifier(false);

  // Recently synthesized pieces (UI prompts and replays come back instantly).
  final _cache = <String, Int16List>{}; // insertion order = LRU order
  int _cacheBytes = 0;
  int _cacheLimit = 8 << 20;

  static String _cacheKey(String piece, int speaker, double speed) =>
      '$speaker|${speed.toStringAsFixed(3)}|$piece';

  /// [stop] stops the synthesis while it runs, where the backend can; a
  /// stopped piece throws [QazCancelled] and is not cached.
  Future<Int16List> _synthCached(
      String piece, int speaker, double speed, QazCancelToken stop) async {
    if (_cacheLimit <= 0) return _synth(piece, speaker, speed, stop);
    final key = _cacheKey(piece, speaker, speed);
    final hit = _cache.remove(key);
    if (hit != null) {
      _cache[key] = hit; // most recently used
      return hit;
    }
    final pcm = await _synth(piece, speaker, speed, stop);
    if (stop.isCancelled) return pcm;
    _cachePut(key, pcm);
    return pcm;
  }

  Future<Int16List> _synth(
      String piece, int speaker, double speed, QazCancelToken stop) {
    final b = _backend;
    if (b is TtsCancellableBackend) {
      return (b as TtsCancellableBackend)
          .synthCancellable(piece, speaker, speed, stop);
    }
    return b.synth(piece, speaker, speed);
  }

  void _cachePut(String key, Int16List pcm) {
    if (_cacheLimit <= 0 || _cache.containsKey(key)) return;
    if (pcm.lengthInBytes <= _cacheLimit ~/ 4) {
      _cache[key] = pcm;
      _cacheBytes += pcm.lengthInBytes;
      while (_cacheBytes > _cacheLimit && _cache.isNotEmpty) {
        final k = _cache.keys.first;
        _cacheBytes -= _cache.remove(k)!.lengthInBytes;
      }
    }
  }

  final ValueNotifier<TtsChunk?> _current = ValueNotifier(null);
  final StreamController<double> _level = StreamController.broadcast();
  _Speech? _speech;

  /// Opens the voice. Throws [QazModelNotInstalled] if `tts-kk` is not
  /// installed. The model itself loads on first use (or with [preload]).
  ///
  /// [threads] 0 = choose by CPU count. [idleTimeout] frees the model's
  /// memory after that long without use (it reloads on the next call).
  /// [cacheBytes] keeps recently synthesized pieces so repeated sentences
  /// (prompts, replays) need no new synthesis; 0 turns the cache off.
  static Future<QazTts> open({
    int threads = 0,
    Duration? idleTimeout = const Duration(minutes: 3),
    bool preload = false,
    int cacheBytes = 8 << 20,
  }) async {
    final internals = QazVoice.internals;
    await internals.ensureInit();
    final model = internals.model(modelId)..ensureInstalled();
    final path = '${model.directory}/voice.onnx';
    var rate = 22050;
    var speakers = const <String>[];
    final json = File('$path.json');
    if (!internals.isMock || await json.exists()) {
      try {
        final cfg = jsonDecode(await json.readAsString()) as Map;
        rate =
            ((cfg['audio'] as Map?)?['sample_rate'] as num?)?.toInt() ?? rate;
        final map = (cfg['speaker_id_map'] as Map?) ?? const {};
        final byId = map.entries.toList()
          ..sort((a, b) => (a.value as num).compareTo(b.value as num));
        speakers = [for (final e in byId) '${e.key}'];
      } on FileSystemException {
        throw const QazModelNotInstalled(modelId);
      } on FormatException {
        throw const QazEngineError('voice.onnx.json is not valid JSON',
            kind: 'model');
      }
    } else {
      speakers = const ['F1', 'F2', 'F3', 'M1', 'M2', 'M3'];
    }
    final t = threads > 0 ? threads : Platform.numberOfProcessors.clamp(2, 4);
    final tts = QazTts._(internals.newTts(), path, rate,
        List.unmodifiable(speakers), t, idleTimeout)
      .._cacheLimit = cacheBytes;
    internals.register(tts);
    if (preload) await tts.preload();
    return tts;
  }

  @override
  Iterable<String> get modelIds => const [modelId];

  @override
  bool get isLoaded => _backend.isLoaded;

  @override
  bool get pinned => _speech != null;

  @override
  Future<void> doLoad() async {
    await _backend.load(_voicePath, _threads);
    // One short warm-up run: ONNX Runtime sets up its kernels and buffers on
    // the first inference, so the user's first sentence starts sooner.
    try {
      await _backend.synth('сәлем.', 0, 1.0);
    } catch (_) {}
  }

  @override
  Future<void> doUnload() {
    _cache.clear();
    _cacheBytes = 0;
    return _backend.unload();
  }

  @override
  Future<void> doClose() async {
    await stop();
    await _backend.dispose();
    await _level.close();
  }

  /// Whether [speak] is playing now.
  bool get isSpeaking => _speaking.value;

  /// True while [speak] plays.
  ValueListenable<bool> get speaking => _speaking;

  /// The chunk being heard during [speak] (null otherwise); use its
  /// `start`/`end` to highlight the sentence.
  ValueListenable<TtsChunk?> get current => _current;

  /// Output loudness 0..1 while [speak] plays (~20 updates a second).
  Stream<double> get level => _level.stream;

  /// Synthesizes [text] sentence by sentence. The next piece is synthesized
  /// while the consumer handles the current one. Cancel the subscription to stop.
  ///
  /// [speaker] indexes [speakers]; [speed] 1.0 is natural (0.5–2.0);
  /// [sentencePause] is the silence after each sentence (0–60 s). Values
  /// outside these ranges throw a [RangeError].
  ///
  /// With [lowLatency] the first piece is delivered in several chunks while it
  /// is still being synthesized, so playback can start sooner ([speak] does
  /// this). The chunks are sized for the device's speed: played one after
  /// another as they arrive, they leave no gap. It needs `tts-kk` version 2;
  /// with version 1 every piece comes whole, as without the flag.
  Stream<TtsChunk> synthesize(String text,
      {int speaker = 0,
      double speed = 1.0,
      Duration sentencePause = const Duration(milliseconds: 250),
      bool lowLatency = false}) {
    checkOpen();
    _checkArgs(speaker, speed, sentencePause);
    late StreamController<TtsChunk> c;
    var cancelled = false;
    // Stops the synthesis running for this stream inside the engine, so a
    // cancel does not wait for the sentence to finish.
    final stop = QazCancelToken();
    Future<void> run() async {
      try {
        await use(() async {
          final plan = await _backend.plan(text);
          final pause = sentencePause.inMicroseconds * sampleRate ~/ 1000000;
          var index = 0;
          void emit(PlanItem p, Int16List pcm, int tail) {
            final out = tail == 0
                ? pcm
                : (Int16List(pcm.length + tail)..setAll(0, pcm));
            c.add(TtsChunk(
                pcm: out,
                index: index++,
                text: p.sentence,
                start: p.start,
                end: p.end,
                sampleRate: sampleRate,
                pauseSamples: tail));
          }

          // Wait while the listener is paused (back-pressure).
          Future<void> whilePaused() async {
            while (c.isPaused && !cancelled) {
              await Future<void>.delayed(const Duration(milliseconds: 10));
            }
          }

          Future<Int16List>? lookAhead(int i) {
            if (i >= plan.length) return null;
            return _synthCached(plan[i].piece, speaker, speed, stop)..ignore();
          }

          var first = 0;
          Future<Int16List>? next;
          final backend = _backend;
          if (lowLatency &&
              plan.isNotEmpty &&
              backend is TtsStreamBackend &&
              !_cache.containsKey(_cacheKey(plan[0].piece, speaker, speed))) {
            // The first piece in parts, as they are synthesized.
            final p = plan[0];
            final tail = p.pause ? pause : 0;
            final nextRatio = plan.length > 1 && p.piece.isNotEmpty
                ? plan[1].piece.length / p.piece.length
                : 0.0;
            final parts = backend is TtsCancellableBackend
                ? (backend as TtsCancellableBackend).synthStreamCancellable(
                    p.piece, speaker, speed, nextRatio, stop)
                : (backend as TtsStreamBackend)
                    .synthStream(p.piece, speaker, speed, nextRatio: nextRatio);
            // Queued behind the stream in the worker.
            next = lookAhead(1);
            final got = <Int16List>[];
            var tailSent = false;
            await for (final part in parts) {
              if (cancelled) break;
              got.add(part.pcm);
              tailSent = part.isLast;
              emit(p, part.pcm, part.isLast ? tail : 0);
              await whilePaused();
              if (cancelled) break;
            }
            if (cancelled) {
              await next?.catchError((_) => Int16List(0));
              return;
            }
            if (got.isNotEmpty) {
              if (!tailSent && tail > 0) emit(p, Int16List(0), tail);
              final all = Int16List(got.fold(0, (a, b) => a + b.length));
              var o = 0;
              for (final g in got) {
                all.setAll(o, g);
                o += g.length;
              }
              _cachePut(_cacheKey(p.piece, speaker, speed), all);
            }
            first = 1;
          } else {
            next = lookAhead(0);
          }
          for (var i = first; i < plan.length; i++) {
            final pcm = await next!;
            if (cancelled) return;
            next = lookAhead(i + 1);
            if (pcm.isEmpty) continue;
            final p = plan[i];
            emit(p, pcm, p.pause ? pause : 0);
            await whilePaused();
            if (cancelled) {
              await next?.catchError((_) => Int16List(0));
              return;
            }
          }
        });
      } catch (e, st) {
        if (!cancelled) c.addError(e, st);
      } finally {
        if (!c.isClosed) await c.close();
      }
    }

    c = StreamController<TtsChunk>(
      onListen: () => unawaited(run()),
      onCancel: () {
        cancelled = true;
        stop.cancel();
      },
    );
    return c.stream;
  }

  /// The whole text as one PCM buffer (pauses included): 2.6 MB a minute,
  /// and twice that while it is put together. For a long text, [synthesize]
  /// gives the audio sentence by sentence and [saveAudio] writes it to a file
  /// that way.
  Future<Int16List> synthesizeAll(String text,
      {int speaker = 0,
      double speed = 1.0,
      Duration sentencePause = const Duration(milliseconds: 250)}) async {
    final parts = await synthesize(text,
            speaker: speaker, speed: speed, sentencePause: sentencePause)
        .toList();
    final n = parts.fold<int>(0, (a, c) => a + c.pcm.length);
    final out = Int16List(n);
    var o = 0;
    for (final c in parts) {
      out.setAll(o, c.pcm);
      o += c.pcm.length;
    }
    return out;
  }

  /// 16-bit mono PCM → WAV bytes.
  static Uint8List toWav(Int16List pcm, int sampleRate) =>
      pcm16ToWav(pcm, sampleRate);

  /// Synthesizes [text] into a file at [path] ([QazAudioFormat.wav] or
  /// [QazAudioFormat.m4a]) and returns it. The audio goes to disk sentence by
  /// sentence, so a long text takes no more memory than a short one, and the
  /// file appears at [path] only when it is complete.
  Future<File> saveAudio(String path, String text,
      {QazAudioFormat format = QazAudioFormat.wav,
      int speaker = 0,
      double speed = 1.0,
      Duration sentencePause = const Duration(milliseconds: 250)}) async {
    // Bad arguments throw here, before any file exists.
    final chunks = synthesize(text,
        speaker: speaker, speed: speed, sentencePause: sentencePause);
    final wav = format == QazAudioFormat.wav;
    final p = QazVoice.internals.platform;
    final out = File(path);
    await out.parent.create(recursive: true);
    final part = File(wav
        ? '$path.part'
        : '${await p.tempDir()}/qazvoice_${DateTime.now().microsecondsSinceEpoch}.pcm');
    try {
      final file = await part.open(mode: FileMode.write);
      try {
        var bytes = 0;
        if (wav) await file.writeFrom(wavHeader(0, sampleRate));
        await for (final c in chunks) {
          await file.writeFrom(pcm16ToBytes(c.pcm));
          bytes += c.pcm.lengthInBytes;
        }
        if (wav) {
          // The header again, now that the length is known.
          await file.setPosition(0);
          await file.writeFrom(wavHeader(bytes, sampleRate));
        }
        await file.flush();
      } finally {
        await file.close();
      }
      if (wav) {
        await part.rename(out.path);
      } else {
        await p.encodeM4a(part.path, sampleRate, out.path);
      }
    } finally {
      if (await part.exists()) await part.delete();
    }
    return out;
  }

  /// Reads [text] aloud through the speaker and completes when done (or
  /// stopped). Playback starts as soon as the beginning of the first sentence
  /// is synthesized (`tts-kk` version 2; with version 1, after the whole
  /// first sentence).
  /// [current] and [level] follow playback.
  Future<void> speak(String text,
      {int speaker = 0,
      double speed = 1.0,
      Duration sentencePause = const Duration(milliseconds: 250)}) async {
    checkOpen();
    _checkArgs(speaker, speed, sentencePause);
    // Claim the slot synchronously, so concurrent speak() calls each stop the
    // one before them and only the newest keeps playing.
    final previous = _speech;
    final s = _speech = _Speech();
    _speaking.value = true;
    if (previous != null) await _stopSpeech(previous);
    final p = QazVoice.internals.platform;
    var finished = false;
    final chunks = <(int, TtsChunk)>[];
    StreamSubscription<Map<String, Object?>>? sub;
    StreamSubscription<TtsChunk>? synth;
    try {
      if (s.stopped) return;
      s.player = await p.playerCreate(sampleRate);
      if (s.stopped) return;
      sub = QazVoice.internals.events
          .where((e) => e['type'] == 'player' && e['id'] == s.player)
          .listen((e) {
        final frames = (e['frames'] as num).toInt();
        final lv = (e['level'] as num?)?.toDouble() ?? 0;
        if (!_level.isClosed) _level.add(lv);
        TtsChunk? now;
        for (final (offset, c) in chunks) {
          if (offset <= frames) now = c;
        }
        if (now != null && !identical(now, _current.value)) {
          _current.value = now;
        }
      });
      var offset = 0;
      final done = Completer<void>();
      synth = synthesize(text,
              speaker: speaker,
              speed: speed,
              sentencePause: sentencePause,
              lowLatency: true)
          .listen((c) {
        chunks.add((offset, c));
        offset += c.pcm.length;
        _current.value ??= c;
        synth!.pause(p
            .playerWrite(s.player!, pcm16ToBytes(c.pcm))
            .catchError((Object e) {
          if (!done.isCompleted) done.completeError(e);
        }));
      }, onError: (Object e) {
        if (!done.isCompleted) done.completeError(e);
      }, onDone: () {
        if (!done.isCompleted) done.complete();
      });
      s.synth = synth;
      await Future.any([done.future, s.stoppedFuture]);
      if (!s.stopped) {
        await Future.any([
          p.playerFinish(s.player!).then((_) => finished = true),
          s.stoppedFuture
        ]);
      }
    } finally {
      await synth?.cancel();
      await sub?.cancel();
      // Stopped, failed or still playing: release the AudioTrack and audio focus.
      if (s.player != null && !finished) {
        await p.playerStop(s.player!).catchError((Object _) {});
      }
      if (identical(_speech, s)) {
        _speech = null;
        _speaking.value = false;
        _current.value = null;
        if (!_level.isClosed) _level.add(0);
        touch();
      }
    }
  }

  /// Stops [speak] at once.
  Future<void> stop() async {
    final s = _speech;
    if (s != null) await _stopSpeech(s);
  }

  Future<void> _stopSpeech(_Speech s) async {
    s.stop();
    await s.synth?.cancel();
    if (s.player != null) {
      await QazVoice.internals.platform.playerStop(s.player!);
    }
  }

  void _checkArgs(int speaker, double speed, Duration sentencePause) {
    if (speaker < 0 || (speakers.isNotEmpty && speaker >= speakers.length)) {
      throw RangeError.range(speaker, 0, speakers.length - 1, 'speaker');
    }
    if (!(speed >= 0.5 && speed <= 2.0)) {
      throw RangeError.value(speed, 'speed', 'must be within 0.5–2.0');
    }
    // The pause is audio too: silence appended to the sentence.
    if (sentencePause.isNegative ||
        sentencePause > const Duration(seconds: 60)) {
      throw RangeError.value(sentencePause.inMilliseconds, 'sentencePause',
          'must be within 0–60 s');
    }
  }
}

class _Speech {
  int? player;
  StreamSubscription<TtsChunk>? synth;
  bool stopped = false;
  final Completer<void> _stopped = Completer();
  Future<void> get stoppedFuture => _stopped.future;
  void stop() {
    stopped = true;
    if (!_stopped.isCompleted) _stopped.complete();
  }
}
