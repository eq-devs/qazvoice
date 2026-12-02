// How soon speech starts on the device with the two-file voice (tts-kk v2):
// time to the first audio with and without `lowLatency`, the chunk sizes, and
// whether a player started on the first chunk would have run out of audio.
//
//   flutter test integration_test/tts_stream_test.dart \
//     [--dart-define=QAZVOICE_MIRROR=http://10.0.2.2:8765/{id}/{file}]

import 'package:flutter_test/flutter_test.dart';
import 'package:integration_test/integration_test.dart';
import 'package:qazvoice/qazvoice.dart';

void main() {
  IntegrationTestWidgetsFlutterBinding.ensureInitialized();
  const mirror = String.fromEnvironment('QAZVOICE_MIRROR');

  testWidgets('first audio with and without lowLatency', (t) async {
    await QazVoice.init(
        mirrors: [if (mirror.isNotEmpty) const QazMirror(mirror)],
        preferMirrors: mirror.isNotEmpty,
        fetchCatalog: mirror.isEmpty);
    final m = QazVoice.model('tts-kk');
    if (!m.isInstalled || m.updateAvailable) {
      await m.download().timeout(const Duration(minutes: 20));
    }
    expect(m.installedVersion, 2);

    final load = Stopwatch()..start();
    // No cache: every run synthesizes.
    final tts = await QazTts.open(preload: true, cacheBytes: 0);
    // ignore: avoid_print
    print('load + warm-up: ${load.elapsedMilliseconds} ms');

    const texts = [
      'Сәлеметсіз бе! Бүгін күн ашық.',
      'Бүгін Алматыда ауа райы өте жақсы болады. Ертең жаңбыр жаууы мүмкін, сондықтан қолшатыр алып шығыңыз.',
      'Қазақстан Республикасы Орталық Азияда орналасқан, елдің астанасы Астана қаласы.',
    ];
    for (final text in texts) {
      for (final speaker in [0, 3]) {
        // Whole pieces.
        var sw = Stopwatch()..start();
        int? wholeFirst;
        var wholeFrames = 0;
        await for (final c in tts.synthesize(text, speaker: speaker)) {
          wholeFirst ??= sw.elapsedMilliseconds;
          if (c.index == 0) wholeFrames = c.pcm.length - c.pauseSamples;
        }

        // The first piece in parts. `late` is how long a player that started
        // on the first chunk would have waited for a later one.
        sw = Stopwatch()..start();
        int? first;
        var heardUs = 0, lateMs = 0, firstPieceFrames = 0;
        final sizes = <int>[];
        String? firstText;
        await for (final c
            in tts.synthesize(text, speaker: speaker, lowLatency: true)) {
          final now = sw.elapsedMilliseconds;
          firstText ??= c.text;
          if (first == null) {
            first = now;
          } else {
            final due = first + heardUs ~/ 1000;
            if (now - due > lateMs) lateMs = now - due;
          }
          heardUs += c.duration.inMicroseconds;
          sizes.add(c.pcm.length ~/ 256);
          if (c.text == firstText) {
            firstPieceFrames += c.pcm.length - c.pauseSamples;
          }
        }
        // ignore: avoid_print
        print('speaker $speaker, ${text.length} chars: first audio '
            '$wholeFirst ms whole, $first ms lowLatency; chunks $sizes; '
            'late $lateMs ms');
        expect(lateMs, lessThan(60), reason: 'playback would have stalled');
        // Never later than whole pieces (plus timer noise).
        expect(first!, lessThan(wholeFirst! + 150));
        // Same speech: the voice's timing is random, lengths agree roughly.
        expect(firstPieceFrames, closeTo(wholeFrames, wholeFrames * 0.35));
      }
    }

    // Through the player: plays to the end, reports the sentence being heard.
    final seen = <String>{};
    void onCurrent() {
      final c = tts.current.value;
      if (c != null) seen.add(c.text);
    }

    tts.current.addListener(onCurrent);
    await tts.speak(texts[0]).timeout(const Duration(seconds: 30));
    tts.current.removeListener(onCurrent);
    expect(seen, hasLength(2));

    // Stopping in the middle of a streamed first piece leaves the engine usable.
    final speaking = tts.speak(texts[2]);
    await Future<void>.delayed(const Duration(milliseconds: 120));
    await tts.stop();
    await speaking.timeout(const Duration(seconds: 10));
    expect(await tts.synthesizeAll('Бір.'), isNotEmpty);
    await tts.close();
  }, timeout: const Timeout(Duration(minutes: 30)));
}
