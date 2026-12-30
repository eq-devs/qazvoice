import 'dart:async';
import 'dart:io';
import 'dart:math' as math;
import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:qazvoice/qazvoice.dart';
import 'package:qazvoice/src/audio.dart';
import 'package:qazvoice/src/backends.dart' show TtsCancellableBackend;
import 'package:qazvoice/src/native/worker.dart' show fileChunkBytes;

Future<T> waitFor<T>(Stream<T> s, bool Function(T) test,
        {Duration timeout = const Duration(seconds: 5)}) =>
    s.firstWhere(test).timeout(timeout);

Future<void> until(bool Function() test,
    {Duration timeout = const Duration(seconds: 5)}) async {
  final end = DateTime.now().add(timeout);
  while (!test()) {
    if (DateTime.now().isAfter(end)) {
      throw TimeoutException('condition not met');
    }
    await Future<void>.delayed(const Duration(milliseconds: 5));
  }
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  late MockQazPlatform platform;

  Future<void> setUpMock(
      {Map<String, int> installed = const {}, int freeBytes = 8 << 30}) async {
    platform = MockQazPlatform(installed: installed, freeBytes: freeBytes);
    QazVoice.useMock(platform: platform);
    await QazVoice.init(fetchCatalog: false);
  }

  group('models', () {
    setUp(() => setUpMock());

    test('init lists catalog models, all not installed', () {
      expect(QazVoice.isMock, isTrue);
      expect(QazVoice.models.map((m) => m.id),
          containsAll(['tts-kk', 'stt-kk', 'punct-kk']));
      final m = QazVoice.model('tts-kk');
      expect(m.state.value, const NotInstalled());
      expect(m.isInstalled, isFalse);
      expect(m.downloadSize, greaterThan(100 << 20));
      expect(() => QazVoice.model('nope'), throwsArgumentError);
      expect(QazVoice.attributions.first.text, isNotEmpty);
      expect(QazVoice.version, '0.0.9');
    });

    test('download goes through progress to installed', () async {
      final m = QazVoice.model('tts-kk');
      final states = <ModelState>[];
      m.state.addListener(() => states.add(m.state.value));
      final progress = <DownloadProgress>[];
      final sub = m.progress.listen(progress.add);
      await m.download();
      await sub.cancel();
      expect(m.isInstalled, isTrue);
      expect(m.installedVersion, 2);
      expect(states.whereType<Downloading>(), isNotEmpty);
      expect(states.whereType<Verifying>(), hasLength(1));
      expect(states.last, isA<Installed>());
      expect(progress.first.fraction, lessThan(progress.last.fraction));
      expect(progress.last.eta, isNotNull);
      // Downloading an installed model is a no-op.
      await m.download();
      expect(await QazVoice.storageUsed, m.diskSize);
    });

    test('an installed older version keeps working and offers the update',
        () async {
      await setUpMock(installed: {'tts-kk': 1});
      final m = QazVoice.model('tts-kk');
      expect(m.isInstalled, isTrue);
      expect(m.updateAvailable, isTrue);
      final tts = await QazTts.open();
      expect(await tts.synthesizeAll('Сәлем.'), isNotEmpty);
      await tts.close();
      await m.download();
      expect(m.installedVersion, 2);
      expect(m.updateAvailable, isFalse);
    });

    test('concurrent download calls share one future and one job', () async {
      final m = QazVoice.model('stt-kk');
      final a = m.download();
      final b = m.download();
      expect(identical(a, b), isTrue);
      await Future.wait([a, b]);
      expect(m.isInstalled, isTrue);
    });

    test('pause keeps progress, resume finishes', () async {
      final m = QazVoice.model('tts-kk');
      final done = m.download();
      await until(() => m.state.value is Downloading);
      await m.pause();
      expect(m.state.value, isA<Paused>());
      final p = (m.state.value as Paused).progress;
      expect(p.received, greaterThan(0));
      await m.resume();
      await done;
      expect(m.isInstalled, isTrue);
    });

    test('cancel throws QazCancelled and resets', () async {
      final m = QazVoice.model('tts-kk');
      final done = m.download();
      await until(() => m.state.value is Downloading);
      await m.cancel();
      await expectLater(done, throwsA(isA<QazCancelled>()));
      expect(m.state.value, const NotInstalled());
    });

    test('failures surface as typed errors and Failed state', () async {
      final m = QazVoice.model('punct-kk');
      platform.failNext['punct-kk'] = const QazChecksumMismatch('model.onnx');
      await expectLater(m.download(), throwsA(isA<QazChecksumMismatch>()));
      expect(m.state.value, isA<Failed>());
      expect((m.state.value as Failed).error, isA<QazChecksumMismatch>());
      // Retrying works.
      await m.download();
      expect(m.isInstalled, isTrue);
    });

    test('delete returns to NotInstalled and closes engines', () async {
      final m = QazVoice.model('tts-kk');
      await m.download();
      final tts = await QazTts.open();
      await tts.preload();
      await m.delete();
      expect(m.state.value, const NotInstalled());
      expect(tts.isClosed, isTrue);
      expect(() => QazTts.open(), throwsA(isA<QazModelNotInstalled>()));
    });

    test('device check', () async {
      final d = await QazVoice.checkDevice('tts-kk');
      expect(d.ok, isTrue, reason: '${d.problems}');
      final m = QazVoice.model('tts-kk');
      // Download plus room to unpack the compressed voice next to it.
      expect(d.requiredBytes, m.downloadSize + m.spec.files.first.size);
    });
  });

  test('insufficient storage', () async {
    await setUpMock(freeBytes: 1000);
    final d = await QazVoice.checkDevice('tts-kk');
    expect(d.enoughStorage, isFalse);
    await expectLater(
        QazVoice.model('tts-kk').download(),
        throwsA(isA<QazInsufficientStorage>()
            .having((e) => e.neededBytes, 'needed', greaterThan(1000))));
  });

  test('engines refuse to open without their model', () async {
    await setUpMock();
    expect(() => QazTts.open(), throwsA(isA<QazModelNotInstalled>()));
    expect(() => QazStt.open(), throwsA(isA<QazModelNotInstalled>()));
    await QazVoice.model('stt-kk').download();
    expect(
        () => QazStt.open(punctuation: true),
        throwsA(isA<QazModelNotInstalled>()
            .having((e) => e.modelId, 'id', 'punct-kk')));
    expect(() => QazText.punctuate('x'), throwsA(isA<QazModelNotInstalled>()));
  });

  test('repeated sentences come from the cache; cache can be off', () async {
    var calls = 0;
    platform = MockQazPlatform(installed: {'tts-kk': 1});
    QazVoice.useMock(
        platform: platform, tts: () => _CountingTts(() => calls++));
    await QazVoice.init(fetchCatalog: false);
    final tts = await QazTts.open();
    await tts.synthesizeAll('Сәлем. Қалайсыз?');
    final first = calls;
    await tts.synthesizeAll('Сәлем. Қалайсыз?');
    expect(calls, first, reason: 'second time fully cached');
    await tts.synthesizeAll('Сәлем.', speed: 1.5);
    expect(calls, first + 1, reason: 'different speed is a different entry');
    await tts.close();
    final off = await QazTts.open(cacheBytes: 0);
    await off.preload(); // includes one warm-up synthesis
    final before = calls;
    await off.synthesizeAll('Сәлем.');
    await off.synthesizeAll('Сәлем.');
    expect(calls - before, 2);
    await off.close();
  });

  test(
      'stop reaches the synthesis running in the engine; nothing partial is cached',
      () async {
    final backend = _StoppableTts();
    platform = MockQazPlatform(installed: {'tts-kk': 1});
    QazVoice.useMock(platform: platform, tts: () => backend);
    await QazVoice.init(fetchCatalog: false);
    final tts = await QazTts.open();
    await tts.preload();
    const text = 'Бірінші ұзын сөйлем. Екінші ұзын сөйлем.';
    final speech = tts.speak(text);
    // The first piece is streaming and the second is synthesizing behind it.
    await until(() => backend.running == 2);
    final sw = Stopwatch()..start();
    await tts.stop();
    await speech.timeout(const Duration(seconds: 1));
    // Both runs were told to stop, so stop() did not wait for them.
    expect(backend.stopped, 2);
    expect(sw.elapsedMilliseconds, lessThan(500));
    expect(tts.isSpeaking, isFalse);
    // Nothing of the stopped pieces was cached: they are synthesized again.
    final calls = backend.calls;
    backend.slow = false;
    final all = await tts.synthesizeAll(text);
    expect(all, isNotEmpty);
    expect(backend.calls, calls + 2);
    // A stopped synthesize stream stops its look-ahead too.
    backend.slow = true;
    final sub = tts.synthesize('Үшінші сөйлем. Төртінші сөйлем.').listen(null);
    await until(() => backend.running == 1);
    await sub.cancel();
    await until(() => backend.running == 0);
    expect(backend.stopped, 3);
    await tts.close();
  });

  test('high-accuracy recognizer is selected by model id', () async {
    await setUpMock(installed: {'stt-kk-giga': 1});
    expect(() => QazStt.open(), throwsA(isA<QazModelNotInstalled>()));
    final stt = await QazStt.open(model: QazStt.highAccuracyModelId);
    expect(stt.model, 'stt-kk-giga');
    expect(QazVoice.model('stt-kk-giga').downloadSize,
        lessThan(QazVoice.model('stt-kk-giga').diskSize));
    await stt.close();
    expect(() => QazStt.open(model: 'tts-kk'), throwsA(anything));
  });

  test('compact recognizer needs no punctuation model', () async {
    await setUpMock(installed: {'stt-kk-tiny': 1});
    final m = QazVoice.model(QazStt.compactModelId);
    expect(m.downloadSize, lessThan(40000000));
    final stt =
        await QazStt.open(model: QazStt.compactModelId, punctuation: true);
    expect(stt.modelIds, ['stt-kk-tiny']);
    await stt.close();
  });

  group('tts', () {
    late QazTts tts;
    setUp(() async {
      await setUpMock(installed: {'tts-kk': 1});
      tts = await QazTts.open(idleTimeout: const Duration(milliseconds: 100));
    });
    tearDown(() => tts.close());

    test('loads lazily, synthesizes a chunk per sentence with spans', () async {
      expect(tts.isLoaded, isFalse);
      expect(tts.speakers, hasLength(6));
      const text = 'Сәлем! Қалың қалай?';
      final chunks = await tts.synthesize(text, speaker: 1).toList();
      expect(tts.isLoaded, isTrue);
      expect(chunks, hasLength(2));
      expect(text.substring(chunks[1].start, chunks[1].end), 'Қалың қалай?');
      expect(chunks[0].pauseSamples, tts.sampleRate ~/ 4);
      expect(chunks.map((c) => c.index), [0, 1]);
      final all = await tts.synthesizeAll(text);
      expect(all.length, chunks.fold<int>(0, (a, c) => a + c.pcm.length));
    });

    test('lowLatency delivers the first piece in parts with the same audio',
        () async {
      const text = 'Бірінші сөйлем. Екінші сөйлем.';
      final plain = await QazTts.open(cacheBytes: 0);
      final whole = await plain.synthesizeAll(text, speaker: 1);
      await plain.close();
      final chunks =
          await tts.synthesize(text, speaker: 1, lowLatency: true).toList();
      expect(chunks.map((c) => c.index), [0, 1, 2, 3]);
      expect(chunks.map((c) => c.text), [
        'Бірінші сөйлем.',
        'Бірінші сөйлем.',
        'Бірінші сөйлем.',
        'Екінші сөйлем.'
      ]);
      // The sentence pause comes once, at the end of the piece.
      expect(chunks.map((c) => c.pauseSamples),
          [0, 0, tts.sampleRate ~/ 4, tts.sampleRate ~/ 4]);
      expect([for (final c in chunks) ...c.pcm], whole);
      // A piece that is already cached comes whole.
      final again =
          await tts.synthesize(text, speaker: 1, lowLatency: true).toList();
      expect(again, hasLength(2));
      expect([for (final c in again) ...c.pcm], whole);
    });

    test('a cancelled lowLatency stream stops and the engine stays usable',
        () async {
      final sub = tts
          .synthesize('Ұзын мәтін осында. ' * 5, lowLatency: true)
          .listen(null);
      await Future<void>.delayed(const Duration(milliseconds: 2));
      await sub.cancel();
      expect(await tts.synthesizeAll('Бір.'), isNotEmpty);
    });

    test('rejects bad arguments', () {
      expect(() => tts.synthesize('x', speaker: 9), throwsRangeError);
      expect(() => tts.synthesize('x', speaker: -1), throwsRangeError);
      expect(() => tts.synthesize('x', speed: 3), throwsRangeError);
      expect(() => tts.synthesize('x', speed: 0.49), throwsRangeError);
      expect(() => tts.synthesize('x', speed: double.nan), throwsRangeError);
      for (final pause in const [
        Duration(microseconds: -1),
        Duration(seconds: 60, microseconds: 1)
      ]) {
        expect(
            () => tts.synthesize('x', sentencePause: pause), throwsRangeError);
        expect(tts.speak('x', sentencePause: pause), throwsRangeError);
        expect(tts.saveAudio('/nonexistent/x.wav', 'x', sentencePause: pause),
            throwsRangeError);
      }
      // The limits themselves are taken.
      tts.synthesize('x', speed: 0.5, sentencePause: Duration.zero);
      tts.synthesize('x', speed: 2, sentencePause: const Duration(seconds: 60));
    });

    test('idle timeout releases the model, next call reloads', () async {
      await tts.preload();
      expect(tts.isLoaded, isTrue);
      await until(() => !tts.isLoaded, timeout: const Duration(seconds: 2));
      await tts.synthesizeAll('Бір.');
      expect(tts.isLoaded, isTrue);
    });

    test('speak plays, reports current chunk and level, completes', () async {
      final seen = <String>[];
      tts.current.addListener(() {
        final c = tts.current.value;
        if (c != null && (seen.isEmpty || seen.last != c.text)) {
          seen.add(c.text);
        }
      });
      final levels = <double>[];
      final sub = tts.level.listen(levels.add);
      await tts.speak('Бірінші сөйлем. Екінші сөйлем.');
      await sub.cancel();
      expect(seen, ['Бірінші сөйлем.', 'Екінші сөйлем.']);
      expect(levels, isNotEmpty);
      expect(tts.isSpeaking, isFalse);
      expect(tts.current.value, isNull);
    });

    test('stop ends speak early; a new speak replaces the old', () async {
      final first = tts.speak('Ұзын мәтін. ' * 20);
      await until(() => tts.isSpeaking);
      await tts.stop();
      await first.timeout(const Duration(seconds: 2));
      expect(tts.isSpeaking, isFalse);
      final a = tts.speak('Бір. Екі. Үш.');
      await until(() => tts.isSpeaking);
      final b = tts.speak('Төрт.');
      await Future.wait([a, b]).timeout(const Duration(seconds: 5));
    });

    test('saveAudio writes a valid wav and an m4a', () async {
      final dir = await Directory.systemTemp.createTemp('qv');
      final wav = await tts.saveAudio('${dir.path}/a.wav', 'Сәлем.');
      final info = await readWavInfo(wav);
      expect(info!.sampleRate, 22050);
      expect(info.channels, 1);
      expect(info.dataLength, greaterThan(0));
      final m4a = await tts.saveAudio('${dir.path}/a.m4a', 'Сәлем.',
          format: QazAudioFormat.m4a);
      expect(await m4a.length(), greaterThan(0));
      await dir.delete(recursive: true);
    });

    test('saveAudio writes what synthesizeAll gives, and nothing if it fails',
        () async {
      final dir = await Directory.systemTemp.createTemp('qv');
      const text = 'Бірінші сөйлем. Екінші сөйлем! Үшінші?';
      const pause = Duration(milliseconds: 100);
      final pcm =
          await tts.synthesizeAll(text, speed: 1.3, sentencePause: pause);
      final wav = await tts.saveAudio('${dir.path}/sub/a.wav', text,
          speed: 1.3, sentencePause: pause);
      expect(await wav.readAsBytes(), pcm16ToWav(pcm, 22050));
      final m4a = await tts.saveAudio('${dir.path}/a.m4a', text,
          speed: 1.3, sentencePause: pause, format: QazAudioFormat.m4a);
      // The mock platform's "encoder" copies the PCM it was given.
      expect(await m4a.readAsBytes(), pcm16ToBytes(pcm));
      // Saving again replaces the file.
      await tts.saveAudio(wav.path, 'Бір.');
      expect(await wav.length(), lessThan(44 + pcm.lengthInBytes));
      // No text: a WAV file without samples.
      final empty = await tts.saveAudio('${dir.path}/empty.wav', '');
      expect(await empty.readAsBytes(), pcm16ToWav(Int16List(0), 22050));
      await tts.close();

      // A synthesis that fails at the second sentence leaves no file and no
      // part of one, and what was at the path before stays.
      platform = MockQazPlatform(installed: {'tts-kk': 1});
      QazVoice.useMock(platform: platform, tts: _FailingTts.new);
      await QazVoice.init(fetchCatalog: false);
      tts = await QazTts.open(cacheBytes: 0);
      final before = await wav.readAsBytes();
      for (final format in QazAudioFormat.values) {
        await expectLater(tts.saveAudio(wav.path, text, format: format),
            throwsA(isA<QazEngineError>()));
        await expectLater(
            tts.saveAudio('${dir.path}/new.${format.name}', text,
                format: format),
            throwsA(isA<QazEngineError>()));
      }
      expect(await wav.readAsBytes(), before);
      expect(
          dir
              .listSync(recursive: true)
              .whereType<File>()
              .map((f) => f.path.substring(dir.path.length + 1)),
          unorderedEquals(['sub/a.wav', 'a.m4a', 'empty.wav']));
      expect(Directory(await platform.tempDir()).listSync(), isEmpty);
      await dir.delete(recursive: true);
    });

    test('memory pressure releases an idle model, not a speaking one',
        () async {
      await tts.preload();
      platform.emitTrimMemory();
      await until(() => !tts.isLoaded, timeout: const Duration(seconds: 2));
      final speaking = tts.speak('Бір. Екі. Үш. Төрт. Бес.');
      await until(() => tts.isSpeaking);
      platform.emitTrimMemory();
      await Future<void>.delayed(const Duration(milliseconds: 50));
      expect(tts.isLoaded, isTrue);
      await speaking;
    });
  });

  group('stt', () {
    late QazStt stt;
    setUp(() async {
      await setUpMock(installed: {'stt-kk': 1, 'punct-kk': 1});
      stt = await QazStt.open(punctuation: true);
    });
    tearDown(() => stt.close());

    Int16List tone(double secs, {bool loud = true}) =>
        Int16List.fromList(List.generate((16000 * secs).round(),
            (i) => loud ? (math.sin(i * 0.08) * 9000).round() : 0));

    test('session: events, interim and final results', () async {
      final s = stt.session();
      final results = <SttResult>[];
      final events = <SttEvent>[];
      s.results.listen(results.add);
      s.events.listen(events.add);
      final levels = <double>[];
      s.level.listen(levels.add);
      await s.addPcm16(tone(0.3, loud: false));
      await s.addPcm16(tone(1.0));
      await Future<void>.delayed(const Duration(milliseconds: 800));
      expect(s.isSpeaking, isTrue);
      await s.addPcm16(tone(0.8, loud: false));
      final finals = await s.finish();
      expect(events, [SttEvent.speechStart, SttEvent.speechEnd]);
      expect(finals.single.text, 'Сәлем әлем');
      expect(finals.single.startMs, inInclusiveRange(250, 350));
      expect(results.where((r) => !r.isFinal), isNotEmpty);
      expect(results.last.isFinal, isTrue);
      expect(levels.any((l) => l > 0.5), isTrue);
      expect(s.isClosed, isTrue);
      expect(() => s.addPcm16(tone(0.1)), throwsStateError);
    });

    test('interim text leaves the engine free two thirds of the time',
        () async {
      expect(SttSession.interimDelay(Duration.zero), SttSession.interimEvery);
      expect(SttSession.interimDelay(const Duration(milliseconds: 100)),
          const Duration(milliseconds: 600));
      expect(SttSession.interimDelay(const Duration(milliseconds: 250)),
          const Duration(milliseconds: 500));
      expect(SttSession.interimDelay(const Duration(seconds: 2)),
          const Duration(seconds: 4));

      // A device that needs 400 ms for an interim text: asked every 700 ms,
      // as before, it would have 300 ms in 700 for everything else.
      final slow = _SlowInterimStt(const Duration(milliseconds: 400));
      platform = MockQazPlatform(installed: {'stt-kk': 1});
      QazVoice.useMock(platform: platform, stt: () => slow);
      await QazVoice.init(fetchCatalog: false);
      final engine = await QazStt.open();
      final s = engine.session();
      final interim = <SttResult>[];
      s.results.where((r) => !r.isFinal).listen(interim.add);
      await s.addPcm16(tone(1.0));
      await until(() => slow.started.length >= 2,
          timeout: const Duration(seconds: 10));
      // Audio is taken while interim text is being made or waited for.
      await s.addPcm16(tone(0.2));
      final finals = await s.finish();
      for (var i = 1; i < slow.started.length; i++) {
        final took = slow.ended[i - 1] - slow.started[i - 1];
        expect(slow.started[i] - slow.ended[i - 1],
            greaterThanOrEqualTo(took * 2 - const Duration(milliseconds: 20)));
      }
      expect(interim, isNotEmpty);
      expect(finals.single.text, 'Сәлем әлем');
      // Nothing is asked of a finished session.
      final asked = slow.started.length;
      await Future<void>.delayed(const Duration(milliseconds: 900));
      expect(slow.started.length, asked);
      await engine.close();
    });

    test('audio that no recorder produces is refused at once', () async {
      final s = stt.session();
      final audio =
          isA<QazEngineError>().having((e) => e.kind, 'kind', 'audio');
      for (final (rate, channels) in [
        (3999, 1),
        (384001, 1),
        (0, 1),
        (-16000, 1),
        (16000, 0),
        (16000, 9),
        (16000, -1),
      ]) {
        expect(
            () => s.addPcm16(tone(0.1), sampleRate: rate, channels: channels),
            throwsA(audio));
        expect(
            () => s.addFloat32(Float32List(160),
                sampleRate: rate, channels: channels),
            throwsA(audio));
      }
      // The limits themselves are taken.
      await s.addPcm16(tone(0.1), sampleRate: 4000);
      await s.addPcm16(tone(0.1), sampleRate: 384000, channels: 8);
      await s.finish();

      // A file header can claim anything.
      final dir = await Directory.systemTemp.createTemp('qv');
      final wav = pcm16ToWav(tone(1), 16000);
      final b = ByteData.sublistView(wav);
      Future<void> refused(void Function() damage) async {
        damage();
        final f = File('${dir.path}/bad.wav')..writeAsBytesSync(wav);
        await expectLater(stt.transcribeFile(f.path), throwsA(audio));
        b.setUint16(22, 1, Endian.little);
        b.setUint32(24, 16000, Endian.little);
      }

      await refused(() => b.setUint32(24, 0xFFFFFFFF, Endian.little));
      await refused(() => b.setUint32(24, 0, Endian.little));
      await refused(() => b.setUint16(22, 0xFFFF, Endian.little));
      // The engine is free again after each refusal.
      final ok = File('${dir.path}/ok.wav')..writeAsBytesSync(wav);
      expect((await stt.transcribeFile(ok.path)).single.text, 'Сәлем әлем');
      await dir.delete(recursive: true);
    });

    test('pause and utterance length are kept within their limits', () async {
      Future<Map<String, Object?>> config(
          {Duration? minSilence, Duration? maxSegment}) async {
        final backend = _ConfigStt();
        platform = MockQazPlatform(installed: {'stt-kk': 1});
        QazVoice.useMock(platform: platform, stt: () => backend);
        await QazVoice.init(fetchCatalog: false);
        final engine = await QazStt.open(
            minSilence: minSilence, maxSegment: maxSegment, preload: true);
        await engine.close();
        return backend.config!;
      }

      var c = await config();
      expect([c['min_silence_ms'], c['max_segment_ms']], [0, 0]);
      c = await config(
          minSilence: const Duration(milliseconds: 5),
          maxSegment: const Duration(milliseconds: 5));
      expect([c['min_silence_ms'], c['max_segment_ms']], [100, 1000]);
      c = await config(
          minSilence: const Duration(milliseconds: -5),
          maxSegment: const Duration(hours: 1));
      expect([c['min_silence_ms'], c['max_segment_ms']], [100, 60000]);
      c = await config(
          minSilence: const Duration(hours: 1),
          maxSegment: const Duration(seconds: 30));
      expect([c['min_silence_ms'], c['max_segment_ms']], [10000, 30000]);
    });

    test('a file is read in pieces of whole frames, 4 MiB at most', () {
      expect(fileChunkBytes(16000, 1), 160000);
      expect(fileChunkBytes(48000, 2), 960000);
      for (final rate in [4000, 22050, 44100, 96000, 384000]) {
        for (var channels = 1; channels <= 8; channels++) {
          final n = fileChunkBytes(rate, channels);
          expect(n, inInclusiveRange(channels * 2, 4 << 20));
          expect(n % (channels * 2), 0);
        }
      }
    });

    test('float input and resampling path', () async {
      final s = stt.session();
      final f = Float32List.fromList(List.generate(
          48000, (i) => i > 8000 ? math.sin(i * 0.03) * 0.3 : 0.0));
      await s.addFloat32(f, sampleRate: 48000, channels: 1);
      final r = await s.finish();
      expect(r, hasLength(1));
    });

    test('listen records from the microphone and auto-stops after silence',
        () async {
      final session =
          await stt.listen(autoStopAfter: const Duration(milliseconds: 300));
      expect(stt.isListening, isTrue);
      final finals = <SttResult>[];
      session.results.where((r) => r.isFinal).listen(finals.add);
      await until(() => !stt.isListening, timeout: const Duration(seconds: 10));
      expect(finals.single.text, 'Сәлем әлем');
      expect(session.isClosed, isTrue);
    });

    test('listen without microphone permission', () async {
      platform.micAllowed = false;
      await expectLater(stt.listen(), throwsA(isA<QazPermissionDenied>()));
    });

    test('transcribeFile on a wav with progress; cancellable', () async {
      final dir = await Directory.systemTemp.createTemp('qv');
      final f = File('${dir.path}/a.wav')
        ..writeAsBytesSync(pcm16ToWav(tone(1), 16000));
      final progress = <double>[];
      final r = await stt.transcribeFile(f.path, onProgress: progress.add);
      expect(r.single.text, 'Сәлем әлем');
      expect(progress.last, 1.0);
      final token = QazCancelToken()..cancel();
      await expectLater(stt.transcribeFile(f.path, cancelToken: token),
          throwsA(isA<QazCancelled>()));
      await expectLater(stt.transcribeFile('${dir.path}/missing.wav'),
          throwsA(isA<QazEngineError>()));
      await dir.delete(recursive: true);
    });

    test('hotwords can change at run time', () async {
      await stt.preload();
      await stt.setHotwords(['Алматы']);
    });

    test('punctuate (mock model)', () async {
      expect(await QazText.punctuate('сәлем әлем'), 'Сәлем әлем.');
      await QazText.releasePunctuation();
    });

    test('closed engine refuses work', () async {
      await stt.close();
      expect(() => stt.session(), throwsA(isA<QazEngineError>()));
    });
  });
}

/// A voice that fails at its second sentence.
class _FailingTts extends MockTtsBackend {
  int _calls = 0;

  @override
  Future<Int16List> synth(String piece, int speaker, double speed) {
    if (++_calls % 2 == 0) throw const QazEngineError('no voice');
    return super.synth(piece, speaker, speed);
  }
}

/// A recognizer that keeps the configuration it was loaded with.
class _ConfigStt extends MockSttBackend {
  Map<String, Object?>? config;

  @override
  Future<Map<String, Object?>> load(Map<String, Object?> config) {
    this.config = config;
    return super.load(config);
  }
}

/// A recognizer whose interim text takes [takes] to make, as on a slow
/// device or late in a long utterance.
class _SlowInterimStt extends MockSttBackend {
  _SlowInterimStt(this.takes);
  final Duration takes;
  final _clock = Stopwatch()..start();
  final started = <Duration>[], ended = <Duration>[];

  @override
  Future<RawResult?> partial() async {
    started.add(_clock.elapsed);
    await Future<void>.delayed(takes);
    ended.add(_clock.elapsed);
    return super.partial();
  }
}

class _CountingTts extends MockTtsBackend {
  _CountingTts(this.onSynth);
  final void Function() onSynth;
  @override
  Future<Int16List> synth(String piece, int speaker, double speed) {
    onSynth();
    return super.synth(piece, speaker, speed);
  }
}

/// A voice whose synthesis runs until it is stopped (while [slow]), as a long
/// sentence does in the engine.
class _StoppableTts extends MockTtsBackend implements TtsCancellableBackend {
  bool slow = true;
  int running = 0, stopped = 0, calls = 0;

  Future<void> _run(QazCancelToken token) async {
    if (!slow) return;
    running++;
    final done = Completer<void>();
    token.addListener(() {
      if (!done.isCompleted) done.complete();
    });
    await done.future.timeout(const Duration(seconds: 10));
    running--;
    stopped++;
    throw const QazCancelled();
  }

  @override
  Future<Int16List> synthCancellable(String piece, int speaker, double speed,
      QazCancelToken cancelToken) async {
    calls++;
    await _run(cancelToken);
    return synth(piece, speaker, speed);
  }

  @override
  Stream<TtsPart> synthStreamCancellable(String piece, int speaker,
      double speed, double nextRatio, QazCancelToken cancelToken) async* {
    calls++;
    final pcm = await synth(piece, speaker, speed);
    yield TtsPart(Int16List.sublistView(pcm, 0, pcm.length ~/ 4),
        isLast: false);
    try {
      await _run(cancelToken);
    } on QazCancelled {
      return;
    }
    yield TtsPart(Int16List.sublistView(pcm, pcm.length ~/ 4), isLast: true);
  }
}
