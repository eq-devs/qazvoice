import 'package:flutter/material.dart';
import 'package:qazvoice/qazvoice.dart';

import 'common.dart';

/// The recognizers a user can choose from, smallest download first.
const recognizers = [
  (
    id: QazStt.compactModelId,
    title: 'Шағын (TinyASR)',
    note: 'Тыныс белгілері бірге, дәлдігі сәл төмен'
  ),
  (id: QazStt.modelId, title: 'Стандартты', note: 'Ұсынылады'),
  (
    id: QazStt.highAccuracyModelId,
    title: 'Жоғары дәлдік (GigaAM)',
    note: 'Қатесі азырақ, сәл баяу'
  ),
];

/// Chooses a recognizer. One that is not installed shows its size and is
/// downloaded only when its button is pressed; [selected] stays usable
/// meanwhile, and [onSelected] switches to the new one when it is ready.
class RecognizerPicker extends StatelessWidget {
  const RecognizerPicker(
      {super.key, required this.selected, required this.onSelected});
  final String? selected;
  final ValueChanged<String> onSelected;

  Future<void> _download(BuildContext context, QazModel m) async {
    try {
      await m.download();
      if (context.mounted) onSelected(m.id);
    } on QazCancelled {
      // cancelled by the user
    } catch (e) {
      if (context.mounted) showError(context, e);
    }
  }

  @override
  Widget build(BuildContext context) => Card(
        child: RadioGroup<String>(
          groupValue: selected,
          onChanged: (id) {
            if (id != null && QazVoice.model(id).isInstalled) onSelected(id);
          },
          child: Column(children: [
            for (final r in recognizers)
              _row(context, QazVoice.model(r.id), r.title, r.note),
          ]),
        ),
      );

  Widget _row(BuildContext context, QazModel m, String title, String note) =>
      ListenableBuilder(
        listenable: m.changes,
        builder: (context, _) {
          final s = m.state.value;
          final progress = switch (s) {
            Downloading(:final progress) => progress,
            Waiting(:final progress) => progress,
            Paused(:final progress) => progress,
            _ => null,
          };
          return Column(children: [
            RadioListTile<String>(
              key: Key('recognizer-${m.id}'),
              value: m.id,
              enabled: m.isInstalled,
              title: Text(title),
              subtitle: Text(progress != null
                  ? '${s is Paused ? 'Кідіртілді · ' : ''}'
                      '${formatBytes(progress.received)} / ${formatBytes(progress.total)}'
                  : m.isInstalled
                      ? note
                      : '$note · ${formatBytes(m.downloadSize)}'),
              secondary: switch (s) {
                Downloading() || Waiting() => IconButton(
                    tooltip: 'Кідірту',
                    onPressed: m.pause,
                    icon: const Icon(Icons.pause)),
                Verifying() => const SizedBox.square(
                    dimension: 24,
                    child: CircularProgressIndicator(strokeWidth: 2)),
                Installed() => null,
                _ => IconButton.filledTonal(
                    key: Key('download-${m.id}'),
                    tooltip: 'Жүктеу',
                    onPressed: () => _download(context, m),
                    icon: const Icon(Icons.download)),
              },
            ),
            if (progress != null)
              Padding(
                padding: const EdgeInsets.symmetric(horizontal: 16),
                child: LinearProgressIndicator(value: progress.fraction),
              ),
          ]);
        },
      );
}
