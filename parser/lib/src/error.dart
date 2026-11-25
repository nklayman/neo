import 'package:neo_parser/neo_parser.dart';
import 'package:source_span/source_span.dart';

sealed class ParseError {
  const ParseError._(this.title, this.message, this.location);

  final String title;
  final String message;
  final FileSpan location;

  String printable() {
    var sb = StringBuffer();
    sb.writeln("\u001b[31mERROR: $title\u001b[0m");
    sb.writeln(location.message("", color: "\u001b[31m"));
    sb.writeln(message);
    return sb.toString();
  }
}

class UnexpectedToken extends ParseError {
  UnexpectedToken(Token actual, Object expected)
      : super._('Unexpected token',
            'Unexpected token $actual, expected $expected.', actual.span);
}

class MissingTypeParameter extends ParseError {
  MissingTypeParameter(FileSpan span)
      : super._('Missing type parameter',
            'A function parameter is missing a type declaration.', span);
}

class MissingModuleBody extends ParseError {
  MissingModuleBody(FileSpan span)
      : super._('Missing module body', 'A module must have a body.', span);
}

class AmbiguousOperatorPrecedence extends ParseError {
  AmbiguousOperatorPrecedence(Operator operator, FileSpan span)
      : super._(
            'Ambiguous operator precedence',
            'The operator ${operatorSymbols[operator]} is ambiguous in this context.',
            span);
}

class InvalidUnaryOperator extends ParseError {
  InvalidUnaryOperator(Operator operator, FileSpan span)
      : super._(
            'Invalid unary operator',
            'The operator ${operatorSymbols[operator]} cannot be used as a unary operator.',
            span);
}

class UnknownAnnotation extends ParseError {
  UnknownAnnotation(String annotation, FileSpan span)
      : super._('Unknown annotation',
            'The annotation $annotation is not recognized.', span);
}

class PositionalArgAfterNamed extends ParseError {
  PositionalArgAfterNamed(FileSpan span)
      : super._('Positional argument after named argument',
            'Positional arguments must come before named arguments.', span);
}

class DuplicateName extends ParseError {
  DuplicateName(String name, FileSpan span)
      : super._('Duplicate name',
            'The name $name has already been declared in this file.', span);
}

class TrailingExpressionInModuleBody extends ParseError {
  TrailingExpressionInModuleBody(FileSpan span)
      : super._('Trailing expression in module body',
            'A module body cannot have a trailing (return) expression.', span);
}

class DuplicateModifier extends ParseError {
  DuplicateModifier(String modifier, FileSpan span)
      : super._('Duplicate modifier',
            'The modifier "$modifier" cannot be specified more than once.', span);
}

class EmptyImportGroup extends ParseError {
  EmptyImportGroup(FileSpan span)
      : super._('Empty import group',
            'An import group must contain at least one symbol.', span);
}
