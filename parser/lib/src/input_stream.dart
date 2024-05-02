const identStartChars = 'abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ_';
const numerals = '0123456789';
const _identChars = '$identStartChars$numerals';

class FlrInputStream {
  final String _input;
  int index = 0;

  FlrInputStream(this._input);

  int get previ {
    if (index == 0) {
      throw StateError('Cannot get previous character at index 0');
    }

    return index - 1;
  }

  String? get current {
    if (index >= _input.length) {
      return null;
    }

    return _input[index];
  }

  String? get next {
    if (index + 1 >= _input.length) {
      return null;
    }

    return _input[index + 1];
  }

  String? take() {
    if (index >= _input.length) {
      return null;
    }

    return _input[index++];
  }

  String? takeNonWhitespace() {
    clearWhitespace();

    return take();
  }

  String putBack() {
    if (index == 0) {
      throw StateError('Cannot put back character at index 0');
    }

    return _input[--index];
  }

  String takeAllIdent() {
    if (index >= _input.length) {
      return "";
    }

    final start = index;

    while (index < _input.length) {
      final char = _input[index];

      if (!_identChars.contains(char)) {
        break;
      }

      index++;
    }

    return _input.substring(start, index);
  }

  String takeAllNumerals({bool hex = false}) {
    if (index >= _input.length) {
      return "";
    }

    final start = index;

    while (index < _input.length) {
      final char = _input[index];

      if (!numerals.contains(char) &&
          (!hex || !'abcdefABCDEF'.contains(char))) {
        break;
      }

      index++;
    }

    return _input.substring(start, index);
  }

  int clearWhitespace() {
    final start = index;

    final whitespace = " \t\r\n\f";

    while (index < _input.length) {
      final char = _input[index];

      if (!whitespace.contains(char)) {
        break;
      }

      index++;
    }

    return index - start;
  }

  String takeUntil(String char, {ignoreEscaped = true}) {
    final start = index;

    while (index < _input.length) {
      final current = _input[index];

      if (current == char || current == "\n") {
        break;
      }

      if (ignoreEscaped && current == '\\') {
        index++;
      }

      index++;
    }

    return _input.substring(start, index);
  }

  bool takeCharIf(String char) {
    if (current == char) {
      index++;

      return true;
    }

    return false;
  }
}
