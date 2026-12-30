// Runs the real native engine (host build of rust/) through the public API.
//
//   cargo build --release -p qazvoice-ffi   (in rust/; macOS needs the clang_rt
//   link arg, see tool/host_lib.sh)
//   QAZVOICE_LIB=rust/target/host/release/libqazvoice.dylib \
//   QAZVOICE_MODELS=/path/with/tts-kk,stt-kk,punct-kk flutter test test/native_test.dart
//
// Skipped when QAZVOICE_LIB is not set.
import 'dart:io';
import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:qazvoice/qazvoice.dart';
import 'package:qazvoice/src/audio.dart';
import 'package:qazvoice/src/backends.dart';
import 'package:qazvoice/src/native/ffi.dart';

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  final lib = Platform.environment['QAZVOICE_LIB'];
  final models = Platform.environment['QAZVOICE_MODELS'];
  final skipLib = lib == null ? 'QAZVOICE_LIB not set' : null;
  final skipModels =
      skipLib ?? (models == null ? 'QAZVOICE_MODELS not set' : null);

  setUpAll(() {
    if (lib != null) QvLib.overridePath = lib;
  });

  group('QazText (native)', () {
    test('transliteration both ways', () {
      // 2021 alphabet as implemented by the engine: И/Й → ı, І → i.
      final latin = QazText.toLatin('Қазақстан Республикасы біз');
      expect(latin, 'Qazaqstan Respublıkasy biz');
      expect(QazText.toCyrillic(latin), 'Қазақстан Республикасы біз');
    });
    test('numbers', () {
      expect(QazText.numbersToDigits('жиырма бес адам'), '25 адам');
      expect(QazText.spellNumbers('25 адам'), 'жиырма бес адам');
    });
    test('split with spans', () {
      const t = 'Сәлем! Қалың қалай? т.б. және';
      final s = QazText.split(t);
      expect(s.map((x) => x.text), ['Сәлем!', 'Қалың қалай? т.б. және']);
      expect(t.substring(s[1].start, s[1].end), s[1].text);
    });
    test('catalog signature: only the built-in key is trusted', () {
      final data =
          File('rust/qazvoice-ffi/tests/sig_fixture.json').readAsBytesSync();
      final sig = File('rust/qazvoice-ffi/tests/sig_fixture.json.sig')
          .readAsStringSync();
      expect(QvLib.instance.verifyCatalog(data, sig), isTrue);
      final bad = Uint8List.fromList(data)..[0] ^= 1;
      expect(QvLib.instance.verifyCatalog(bad, sig), isFalse);
      expect(QvLib.instance.verifyCatalog(data, 'ab' * 64), isFalse);
    });
    test('odd input does not crash', () {
      expect(QazText.toLatin(''), '');
      expect(QazText.toLatin('a\u0000b'), isA<String>());
      expect(QazText.split('😀😀. ' * 1000), hasLength(1000));
    });
  }, skip: skipLib);

  group('engines with real models', () {
    setUpAll(() async {
      QazVoice.useMock(
        platform: MockQazPlatform(modelsDir: models, installed: {
          'tts-kk': 1,
          'stt-kk': 1,
          'punct-kk': 1,
          'stt-kk-giga': 1,
          'stt-kk-tiny': 1
        }),
        tts: NativeTtsBackend.new,
        stt: NativeSttBackend.new,
        punct: NativePunctBackend.new,
      );
      await QazVoice.init(fetchCatalog: false);
    });

    test('TTS → WAV → STT round trip, punctuation', () async {
      final tts = await QazTts.open(preload: true);
      expect(tts.speakers, hasLength(6));
      expect(tts.sampleRate, 22050);
      final dir = await Directory.systemTemp.createTemp('qv');
      const text = 'Бүгін ауа райы жақсы. Біз саябаққа барамыз.';
      final chunks = await tts.synthesize(text, speaker: 2).toList();
      expect(chunks, hasLength(2));
      expect(text.substring(chunks[1].start, chunks[1].end),
          'Біз саябаққа барамыз.');
      final wav = await tts.saveAudio('${dir.path}/a.wav', text);
      // A two-file voice (tts-kk v2) gives the first piece in parts; the
      // parts together are as long as the piece synthesized whole, give or
      // take the voice's random timing.
      if (File('$models/tts-kk/voice.encoder.onnx').existsSync()) {
        final parts =
            await tts.synthesize(text, speaker: 4, lowLatency: true).toList();
        // ignore: avoid_print
        print('low latency: ${[for (final c in parts) c.pcm.length ~/ 256]}');
        expect(parts.length, greaterThan(2));
        expect(parts.last.text, 'Біз саябаққа барамыз.');
        final first = parts.where((c) => c.text == chunks[0].text);
        expect(first.map((c) => c.pauseSamples).toList()..removeLast(),
            everyElement(0));
        expect(first.last.pauseSamples, 22050 ~/ 4);
        final n = first.fold<int>(0, (a, c) => a + c.pcm.length);
        expect(n, closeTo(chunks[0].pcm.length, chunks[0].pcm.length * 0.3));
      }
      await tts.close();

      final stt = await QazStt.open(punctuation: true, numbersToDigits: true);
      final finals = <SttResult>[];
      final progress = <double>[];
      final r = await stt.transcribeFile(wav.path,
          onProgress: progress.add, onResult: finals.add);
      final all = r.map((x) => x.text).join(' ');
      // ignore: avoid_print
      print('transcript: $all');
      for (final w in ['бүгін', 'ауа', 'райы', 'саябаққа']) {
        expect(all.toLowerCase(), contains(w));
      }
      expect(all, contains('.'));
      expect(progress.last, 1.0);
      expect(finals, r);

      // The same audio fed as a live session in 100 ms chunks.
      final pcm = await File(wav.path).readAsBytes();
      final s = stt.session();
      final events = <SttEvent>[];
      s.events.listen(events.add);
      final samples = pcm.buffer.asInt16List(44);
      for (var i = 0; i < samples.length; i += 2205) {
        final end = i + 2205 > samples.length ? samples.length : i + 2205;
        await s.addPcm16(samples.sublist(i, end), sampleRate: 22050);
      }
      final live = await s.finish();
      expect(live.map((x) => x.text).join(' ').toLowerCase(),
          contains('саябаққа'));
      expect(events.first, SttEvent.speechStart);

      expect(await QazText.punctuate('сәлем қалың қалай'), startsWith('Сәлем'));

      // The optional high-accuracy recognizer on the same audio.
      if (Directory('$models/stt-kk-giga').existsSync()) {
        final giga = await QazStt.open(model: QazStt.highAccuracyModelId);
        final g = await giga.transcribeFile(wav.path);
        final gt = g.map((x) => x.text).join(' ');
        // ignore: avoid_print
        print('giga: $gt');
        expect(gt.toLowerCase(), contains('саябаққа'));
        await giga.close();
      }

      // The optional compact recognizer, which punctuates by itself.
      if (Directory('$models/stt-kk-tiny').existsSync()) {
        final tiny = await QazStt.open(model: QazStt.compactModelId);
        final t = await tiny.transcribeFile(wav.path);
        final tt = t.map((x) => x.text).join(' ');
        // ignore: avoid_print
        print('tiny: $tt');
        expect(tt.toLowerCase(), contains('саябаққа'));
        expect(tt, contains('.'));
        await tiny.close();
      }
      await stt.close();
      await QazText.releasePunctuation();
      await dir.delete(recursive: true);
    }, timeout: const Timeout(Duration(minutes: 2)));

    test('a file gives the same text whatever its channels, tail or size',
        () async {
      final tts = await QazTts.open(preload: true);
      final pcm = await tts.synthesizeAll(
          'Бүгін ауа райы жақсы. Біз саябаққа барамыз. Кешке қонақтар келеді.',
          speaker: 1);
      await tts.close();
      final dir = await Directory.systemTemp.createTemp('qv');
      final stt = await QazStt.open();
      var n = 0;
      Future<String> text(Uint8List wav) async {
        final f = File('${dir.path}/${n++}.wav')..writeAsBytesSync(wav);
        final progress = <double>[];
        final r = await stt.transcribeFile(f.path, onProgress: progress.add);
        expect(progress.last, 1.0);
        for (var i = 1; i < progress.length; i++) {
          expect(progress[i], greaterThanOrEqualTo(progress[i - 1]));
        }
        return r.map((x) => x.text).join(' ');
      }

      // The same sound on every channel mixes down to the same samples.
      Uint8List channels(int count, {int rate = 22050}) {
        final all = Int16List(pcm.length * count);
        for (var i = 0; i < pcm.length; i++) {
          all.fillRange(i * count, (i + 1) * count, pcm[i]);
        }
        return pcm16ToWav(all, rate, channels: count);
      }

      final mono = await text(channels(1));
      // ignore: avoid_print
      print('file: $mono');
      expect(mono.toLowerCase(), contains('саябаққа'));
      expect(await text(channels(2)), mono);
      expect(await text(channels(8)), mono);
      // Bytes of an incomplete last frame are not audio.
      final cut = channels(2);
      expect(await text(Uint8List.fromList([...cut, 1, 2, 3])), mono);
      // A header may say nothing about the length, or too much.
      final open = channels(1);
      ByteData.sublistView(open).setUint32(40, 0, Endian.little);
      expect(await text(open), mono);
      ByteData.sublistView(open).setUint32(40, 0xFFFFFFF0, Endian.little);
      expect(await text(open), mono);

      // What the header says about rate and channels sizes nothing before it
      // is checked.
      final audio =
          isA<QazEngineError>().having((e) => e.kind, 'kind', 'audio');
      for (final rate in [0, 3999, 384001, 0xFFFFFFFF]) {
        final bad = channels(1);
        ByteData.sublistView(bad).setUint32(24, rate, Endian.little);
        await expectLater(text(bad), throwsA(audio));
      }
      final wide = channels(1);
      ByteData.sublistView(wide).setUint16(22, 9, Endian.little);
      await expectLater(text(wide), throwsA(audio));
      // The recognizer works as before after each refusal.
      final s = stt.session();
      await s.addPcm16(pcm, sampleRate: 22050);
      expect((await s.finish()).map((x) => x.text).join(' '), mono);
      await stt.close();
      await dir.delete(recursive: true);
    }, timeout: const Timeout(Duration(minutes: 2)));

    // Stopping a long sentence: before 0.0.6 the engine finished the sentence
    // (seconds) before it took the next request.
    test('stop in the middle of a long sentence frees the engine at once',
        () async {
      final tts = await QazTts.open(preload: true);
      const long = 'Бүгін Алматыда ауа райы өте жақсы болады, күн ашық, жел '
          'әлсіз, сондықтан саябақта серуендеуге, балалармен ойнауға, '
          'достармен кездесуге және таудың етегіндегі көлге дейін жаяу '
          'баруға болады, ал кешке қарай салқындайды.';
      // Each run with its own speed, so the cache never answers.
      var speed = 1.0;
      double nextSpeed() => speed += 0.01;
      final sw = Stopwatch()..start();
      final full = await tts.synthesizeAll(long, speed: nextSpeed());
      final whole = sw.elapsedMilliseconds;
      sw.reset();
      await tts.synthesizeAll('Сәлем.', speed: nextSpeed());
      final short = sw.elapsedMilliseconds;
      // ignore: avoid_print
      print(
          'long sentence ${full.length / 22050} s in $whole ms; short $short ms');
      for (final lowLatency in [false, true]) {
        for (final at in [0.2, 0.5, 0.8]) {
          final s = nextSpeed();
          final sub = tts
              .synthesize(long, speed: s, lowLatency: lowLatency)
              .listen(null);
          await Future<void>.delayed(
              Duration(milliseconds: (whole * at).round()));
          sw.reset();
          await sub.cancel();
          // The next request runs as soon as the stop lands.
          final next = await tts.synthesizeAll('Сәлем.', speed: nextSpeed());
          final took = sw.elapsedMilliseconds;
          // ignore: avoid_print
          print('lowLatency=$lowLatency stop at ${(at * 100).round()}%: next '
              'request done after $took ms (would wait '
              '${(whole * (1 - at)).round()} ms + $short ms)');
          expect(next, isNotEmpty);
          expect(took, lessThan(short + 400));
          // The stopped sentence was not cached half-done.
          final again = await tts.synthesizeAll(long, speed: s);
          expect(again.length, closeTo(full.length, full.length * 0.3));
        }
      }
      await tts.close();
    }, timeout: const Timeout(Duration(minutes: 3)));

    test('stop / synthesize storm and close while synthesizing', () async {
      var tts = await QazTts.open(preload: true);
      const text = 'Бірінші сөйлем осында, ол біршама ұзын. Екінші сөйлем. '
          'Үшінші сөйлем де бар.';
      for (var i = 0; i < 20; i++) {
        final sub = tts
            .synthesize(text, speed: 1.0 + i * 0.01, lowLatency: i.isEven)
            .listen(null);
        await Future<void>.delayed(Duration(milliseconds: 37 * (i % 7)));
        await sub.cancel();
      }
      expect(await tts.synthesizeAll('Жұмыс істейді.', speed: 0.9), isNotEmpty);
      // Close while a long synthesis runs: returns quickly, nothing crashes.
      tts.synthesize(text * 4, speed: 0.7).listen(null, onError: (_) {});
      await Future<void>.delayed(const Duration(milliseconds: 300));
      final sw = Stopwatch()..start();
      await tts.close();
      // ignore: avoid_print
      print('close while synthesizing: ${sw.elapsedMilliseconds} ms');
      expect(sw.elapsedMilliseconds, lessThan(1500));
      tts = await QazTts.open(preload: true);
      expect(await tts.synthesizeAll('Тағы да.'), isNotEmpty);
      await tts.close();
    }, timeout: const Timeout(Duration(minutes: 3)));
  }, skip: skipModels);
}
