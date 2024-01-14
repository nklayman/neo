import 'package:flr_parser/flr_parser.dart';

sealed class FlrError {
  const FlrError._(this.title, this.message, this.rootNode, this.severity);

  final String title;
  final String message;
  final SyntaxNode rootNode;
  final int severity;

  @override
  String toString() {
    var sb = StringBuffer();
    sb.writeln("\u001b[31mERROR: $title\u001b[0m");
    sb.writeln(rootNode.span.message("", color: "\u001b[31m"));
    sb.writeln(message);
    return sb.toString();
  }

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is FlrError &&
          runtimeType == other.runtimeType &&
          message == other.message;

  @override
  int get hashCode => message.hashCode;
}

class UnexpectedReturn extends FlrError {
  const UnexpectedReturn(SyntaxNode rootNode)
      : super._(
            'Unexpected return',
            'Expression returned a value, but it was not assigned to anything',
            rootNode,
            1);
}

class MissingReturn extends FlrError {
  const MissingReturn(SyntaxNode rootNode)
      : super._('Missing return',
            'Expression must return a value, but none was found', rootNode, 1);
}

class TopLevelExpression extends FlrError {
  const TopLevelExpression(SyntaxNode rootNode)
      : super._(
            'Top level expression',
            'Top level expressions are not allowed, they must be in an assign, comb, or sequential block',
            rootNode,
            1);
}

class NestedLogicBlock extends FlrError {
  const NestedLogicBlock(SyntaxNode rootNode)
      : super._(
            'Nested logic block',
            'Logic blocks cannot be nested, they must be at the top level of a module',
            rootNode,
            1);
}

class InvalidConditionalExpression extends FlrError {
  const InvalidConditionalExpression(SyntaxNode rootNode)
      : super._(
            'Invalid conditional expression',
            'Only assignment expressions and if statements supported in a logic block',
            rootNode,
            1);
}

class IllegalComplexExpression extends FlrError {
  const IllegalComplexExpression(SyntaxNode rootNode)
      : super._('Illegal complex expression',
            'Complex expressions are not allowed in this context', rootNode, 1);
}

class WidthMismatch extends FlrError {
  const WidthMismatch(SyntaxNode rootNode, int expected, int actual)
      : super._(
            'Width mismatch',
            'The width of the expression does not match the width of the target. Expected $expected, got $actual',
            rootNode,
            1);
}

class OperatorWidthMismatch extends FlrError {
  const OperatorWidthMismatch(
      SyntaxNode rootNode, int leftWidth, int rightWidth)
      : super._(
            'Operator width mismatch',
            'The width of the left and right operands of the operator do not match. Left: $leftWidth, Right: $rightWidth',
            rootNode,
            1);
}

class UnassignedWireInBranch extends FlrError {
  const UnassignedWireInBranch(SyntaxNode rootNode)
      : super._(
            'Wire unnasigned in branch',
            'A wire is left unnasigned under a branch within an assign statement.',
            rootNode,
            2);
}
