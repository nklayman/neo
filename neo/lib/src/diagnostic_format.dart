import 'package:source_span/source_span.dart';

const _reset = '\u001b[0m';

/// Formats a diagnostic for terminal output: a labelled title, the source
/// snippet around [span], then [message] (omitted when empty). The label and
/// colour follow the LSP [severity] (1 = error, 2 = warning, 3 = information,
/// 4 = hint).
String formatDiagnostic(
    String title, String message, SourceSpan span, int severity) {
  final (label, color) = switch (severity) {
    1 => ('ERROR', '\u001b[31m'),
    2 => ('WARNING', '\u001b[33m'),
    3 => ('INFO', '\u001b[36m'),
    _ => ('HINT', '\u001b[2m'),
  };
  final sb = StringBuffer()
    ..writeln('$color$label: $title$_reset')
    ..writeln(span.message('', color: color));
  if (message.isNotEmpty) {
    sb.writeln(message);
  }
  return sb.toString();
}
