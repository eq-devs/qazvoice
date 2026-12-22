// Stopping speech on the device (0.0.6): stop() in the middle of a long
// sentence, the next speak right after, stop/speak storms, and close() while
// speaking. Prints how soon the engine is free after a stop and how long it
// would have stayed busy finishing the sentence.
//
//   flutter test integration_test/tts_stop_test.dart \
//     [--dart-define=QAZVOICE_MIRROR=http://10.0.2.2:8765/{id}/{file}]

import 'dart:async';
import 'dart:math';

import 'package:flutter_test/flutter_test.dart';
import 'package:integration_test/integration_test.dart';
import 'package:qazvoice/qazvoice.dart';

const long = 'Бүгін Алматыда ауа райы өте жақсы болады, күн ашық, жел әлсіз, '
    'сондықтан саябақта серуендеуге, балалармен ойнауға, достармен '
    'кездесуге және таудың етегіндегі көлге дейін жаяу баруға болады, ал '
    'кешке қарай салқындайды.';

void main() {
  IntegrationTestWidgetsFlutterBinding.ensureInitialized();
  const mirror = String.fromEnvironment('QAZVOICE_MIRROR');
  final rnd = Random(11);

  setUpAll(() async {
    await QazVoice.init(
        mirrors: [if (mirror.isNotEmpty) const QazMirror(mirror)],
        preferMirrors: mirror.isNotEmpty,
        fetchCatalog: mirror.isEmpty);
    final m = QazVoice.model('tts-kk');
    if (!m.isInstalled || m.updateAvailable) {
      await m.download().timeout(const Duration(minutes: 20));
    }
  });

  testWidgets('stop in the middle of a long sentence frees the engine at once',
      (t) async {
    final tts = await QazTts.open(preload: true, cacheBytes: 0);
    var sw = Stopwatch()..start();
    final full = await tts.synthesizeAll(long);
    final whole = sw.elapsedMilliseconds;
    sw = Stopwatch()..start();
    await tts.synthesizeAll('Сәлем.');
    final short = sw.elapsedMilliseconds;
    // ignore: avoid_print
    print('long sentence: ${full.length / tts.sampleRate} s of audio in '
        '$whole ms; short one $short ms');

    for (final at in [0.25, 0.5, 0.75]) {
      // speak() plays the first sentence while it is synthesized; stop when
      // the synthesis is part-way through.
      final speaking = tts.speak(long, speaker: rnd.nextInt(6));
      await Future<void>.delayed(Duration(milliseconds: (whole * at).round()));
      sw = Stopwatch()..start();
      await tts.stop();
      final stopMs = sw.elapsedMilliseconds;
      await speaking.timeout(const Duration(seconds: 5));
      final ended = sw.elapsedMilliseconds;
      // The engine takes the next request at once.
      final next = await tts.synthesizeAll('Сәлем.');
      final freeMs = sw.elapsedMilliseconds;
      // ignore: avoid_print
      print('stop at ${(at * 100).round()}%: stop() $stopMs ms, speak ended '
          '$ended ms, next request done $freeMs ms (short request alone '
          '$short ms)');
      expect(next, isNotEmpty);
      expect(tts.isSpeaking, isFalse);
      expect(freeMs, lessThan(short + 700));
    }

    // The next speak plays to the end.
    final seen = <String>{};
    void onCurrent() {
      final c = tts.current.value;
      if (c != null) seen.add(c.text);
    }

    tts.current.addListener(onCurrent);
    await tts.speak('Бір. Екі.').timeout(const Duration(seconds: 30));
    tts.current.removeListener(onCurrent);
    expect(seen, hasLength(2));
    await tts.close();
  }, timeout: const Timeout(Duration(minutes: 10)));

  testWidgets('stop / speak storm on long sentences, then close while speaking',
      (t) async {
    var tts = await QazTts.open(preload: true);
    for (var i = 0; i < 15; i++) {
      final f = tts.speak(long,
          speaker: rnd.nextInt(6), speed: 0.8 + rnd.nextDouble() * 0.6);
      await Future<void>.delayed(Duration(milliseconds: rnd.nextInt(900)));
      if (rnd.nextBool()) {
        await tts.stop();
      } else {
        // A new speak replaces the running one.
        unawaited(tts.speak('Жаңа мәтін.'));
      }
      await f.timeout(const Duration(seconds: 10));
    }
    await tts.stop();
    await Future<void>.delayed(const Duration(milliseconds: 300));
    expect(tts.isSpeaking, isFalse);
    expect(await tts.synthesizeAll('Жұмыс істейді.'), isNotEmpty);

    // close() while a long sentence is being synthesized and played.
    final speaking = tts.speak('$long $long');
    await Future<void>.delayed(const Duration(milliseconds: 700));
    final sw = Stopwatch()..start();
    await tts.close();
    // ignore: avoid_print
    print('close while speaking: ${sw.elapsedMilliseconds} ms');
    expect(sw.elapsedMilliseconds, lessThan(3000));
    await speaking.timeout(const Duration(seconds: 5));
    tts = await QazTts.open(preload: true);
    await tts.speak('Тағы да.').timeout(const Duration(seconds: 30));
    await tts.close();
  }, timeout: const Timeout(Duration(minutes: 10)));
}
