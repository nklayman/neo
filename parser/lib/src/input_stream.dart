const identStartChars = 'abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ_';
const numerals = '0123456789';
const _identChars = '$identStartChars$numerals';

class FlrInputStream {
  final String _input;
  int _index = 0;

  FlrInputStream(this._input);

  int get index => _index;
  int get previ {
    if (_index == 0) {
      throw StateError('Cannot get previous character at index 0');
    }

    return _index - 1;
  }

  String? get current {
    if (_index >= _input.length) {
      return null;
    }

    return _input[_index];
  }

  String? get next {
    if (_index + 1 >= _input.length) {
      return null;
    }

    return _input[_index + 1];
  }

  String? take() {
    if (_index >= _input.length) {
      return null;
    }

    return _input[_index++];
  }

  String? takeNonWhitespace() {
    clearWhitespace();

    return take();
  }

  String putBack() {
    if (_index == 0) {
      throw StateError('Cannot put back character at index 0');
    }

    return _input[--_index];
  }

  String takeAllIdent() {
    if (_index >= _input.length) {
      return "";
    }

    final start = _index;

    while (_index < _input.length) {
      final char = _input[_index];

      if (!_identChars.contains(char)) {
        break;
      }

      _index++;
    }

    return _input.substring(start, _index);
  }

  String takeAllNumerals({bool hex = false}) {
    if (_index >= _input.length) {
      return "";
    }

    final start = _index;

    while (_index < _input.length) {
      final char = _input[_index];

      if (!numerals.contains(char) &&
          (!hex || !'abcdefABCDEF'.contains(char))) {
        break;
      }

      _index++;
    }

    return _input.substring(start, _index);
  }

  int clearWhitespace() {
    final start = _index;

    final whitespace = " \t\r\n\f";

    while (_index < _input.length) {
      final char = _input[_index];

      if (!whitespace.contains(char)) {
        break;
      }

      _index++;
    }

    return _index - start;
  }

  String takeUntil(String char, {ignoreEscaped = true}) {
    final start = _index;

    while (_index < _input.length) {
      final current = _input[_index];

      if (current == char || current == "\n") {
        break;
      }

      if (ignoreEscaped && current == '\\') {
        _index++;
      }

      _index++;
    }

    return _input.substring(start, _index);
  }

  bool takeCharIf(String char) {
    if (current == char) {
      _index++;

      return true;
    }

    return false;
  }
}
