import 'package:flr_parser/flr_parser.dart';

sealed class FlrError {
  const FlrError._(this.title, this.message, this.rootNode, this.severity);

  final String title;
  final String message;
  final SyntaxNode rootNode;
  final int severity;

  String printable() {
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

class UnsupportedOperator extends FlrError {
  UnsupportedOperator(
      Expression rootNode, String operator, String type1, String? type2)
      : super._(
            'Unsupported operator',
            type2 != null
                ? 'The operator "$operator" is not supported between $type1 and $type2'
                : 'The operator "$operator" is not supported for type $type1',
            rootNode,
            1);
}

class SelectNotSupported extends FlrError {
  const SelectNotSupported(SyntaxNode rootNode, String type)
      : super._(
            'Select used on unsupported type',
            'Select is not supported for type $type, only for int and bits',
            rootNode,
            1);
}

class UnassignedWireInBranch extends FlrError {
  const UnassignedWireInBranch(SyntaxNode rootNode)
      : super._(
            'Wire unnasigned in branch',
            'A wire is left unnasigned under a branch within an assign statement.',
            rootNode,
            1);
}

class UnknownType extends FlrError {
  UnknownType(IdentifierExpression typeExpression)
      : super._(
            'Unknown type',
            'Could not find the type "${typeExpression.value}".',
            typeExpression,
            1);
}

class UnknownIdentifier extends FlrError {
  UnknownIdentifier(IdentifierExpression rootNode)
      : super._('Unknown identifier',
            'Could not find the identifier "${rootNode.value}".', rootNode, 1);
}

class InputWithValue extends FlrError {
  InputWithValue(SyntaxNode rootNode)
      : super._('Input with value',
            'Inputs cannot have a value assigned to them.', rootNode, 1);
}

class IncompatibleAssignment extends FlrError {
  IncompatibleAssignment(
      SyntaxNode rootNode, String valueType, String targetType)
      : super._(
            'Incompatible assignment',
            'The assigned value of type "$valueType" is not compatible with the target of type $targetType.',
            rootNode,
            1);
}

class SequentialMissingClock extends FlrError {
  SequentialMissingClock(SyntaxNode rootNode)
      : super._('Sequential missing clock',
            'Sequential blocks must have a clock.', rootNode, 1);
}

class IncorrectType extends FlrError {
  IncorrectType(SyntaxNode rootNode, String expected, String actual)
      : super._('Incorrect type',
            'Expected type "$expected", but got "$actual".', rootNode, 1);
}

class MultiAssignment extends FlrError {
  MultiAssignment(SyntaxNode rootNode)
      : super._('Multi assignment',
            'Cannot assign to the same wire more than once.', rootNode, 1);
}

class SelectOutOfBounds extends FlrError {
  SelectOutOfBounds(SyntaxNode rootNode, int index, int width)
      : super._(
            'Select out of bounds',
            'Select index $index is out of bounds for width $width.',
            rootNode,
            1);
}

class DuplicateOutput extends FlrError {
  DuplicateOutput(LogicDeclarationStatement rootNode)
      : super._(
            'Duplicate output',
            'Output ${rootNode.name} is already defined in this module.',
            rootNode,
            1);
}

class DuplicateInput extends FlrError {
  DuplicateInput(LogicDeclarationStatement rootNode)
      : super._(
            'Duplicate input',
            'Input ${rootNode.name} is already defined in this module.',
            rootNode,
            1);
}

class DuplicateLogic extends FlrError {
  DuplicateLogic(LogicDeclarationStatement rootNode)
      : super._(
            'Duplicate logic',
            'Logic ${rootNode.name} is already defined in this context.',
            rootNode,
            1);
}

class IndexNotSupported extends FlrError {
  IndexNotSupported(SyntaxNode rootNode, String type)
      : super._('Index not supported',
            'Indexing is not supported for type $type.', rootNode, 1);
}

class IndexOutOfBounds extends FlrError {
  IndexOutOfBounds(SyntaxNode rootNode, int index)
      : super._('Index out of bounds', 'Index $index is out of bounds.',
            rootNode, 1);
}

class FieldAccessNotSupported extends FlrError {
  FieldAccessNotSupported(SyntaxNode rootNode)
      : super._('Field access not supported',
            'Field access is not supported for this value.', rootNode, 1);
}

class UnexpectedNonIdentifier extends FlrError {
  UnexpectedNonIdentifier(SyntaxNode rootNode)
      : super._(
            'Unexpected non-identifier',
            'Expected an identifier or element/field access, but got ${rootNode.runtimeType}.',
            rootNode,
            1);
}

class NonAssignmentExpression extends FlrError {
  NonAssignmentExpression(SyntaxNode rootNode)
      : super._(
            'Non-assignment expression following assign keyword',
            'Expected an assignment expression, but got ${rootNode.runtimeType}.',
            rootNode,
            1);
}

class InvalidCast extends FlrError {
  InvalidCast(SyntaxNode rootNode, String from, String to)
      : super._('Invalid cast', 'Cannot cast from type $from to type $to.',
            rootNode, 1);
}

class TruncatedConstant extends FlrError {
  TruncatedConstant(SyntaxNode rootNode, int width)
      : super._('Truncated constant',
            'Constant value is too large for width $width.', rootNode, 2);
}

class UnconnectedModuleInput extends FlrError {
  UnconnectedModuleInput(ModuleInstantiationStatement rootNode, String input)
      : super._(
            'Unconnected module input',
            'Input "$input" of module instance "${rootNode.name}" is not connected.',
            rootNode,
            1);
}

class UnexpectedNonLogic extends FlrError {
  UnexpectedNonLogic(SyntaxNode rootNode, String actual)
      : super._('Unexpected non-logic value',
            'Expected a logic value but instead got $actual.', rootNode, 1);
}

class NotAType extends FlrError {
  NotAType(SyntaxNode rootNode)
      : super._('Not a type', 'Expected a type here.', rootNode, 1);
}

class IncompatibleCase extends FlrError {
  IncompatibleCase(SyntaxNode rootNode, String caseType, String inputType)
      : super._(
            'Incompatible case',
            'This case type "$caseType" is not comparable with the case input type "$inputType".',
            rootNode,
            1);
}

class UnknownField extends FlrError {
  UnknownField(FieldAccessExpression rootNode, String baseType)
      : super._(
            'Unknown field',
            'The field "${rootNode.field}" does not exist on type $baseType.',
            rootNode,
            1);
  UnknownField.staticInstantiation(
      IdentifierExpression field, String structName)
      : super._(
            'Unknown field',
            'The field "${field.value}" does not exist on struct $structName.',
            field,
            1);
}

class UnknownImport extends FlrError {
  UnknownImport(IdentifierExpression rootNode, String file)
      : super._('Unknown import',
            'File "$file" does not export ${rootNode.value}.', rootNode, 1);
}

class ArgumentCountMistmatch extends FlrError {
  ArgumentCountMistmatch(SyntaxNode rootNode, int expected, int actual)
      : super._('Argument count mismatch',
            'Expected $expected arguments, but got $actual.', rootNode, 1);
}

class ArgumentInvariantError extends FlrError {
  ArgumentInvariantError(SyntaxNode rootNode, String message)
      : super._('Argument invariant error', message, rootNode, 1);
}

class TooManyGenericTypeArgs extends FlrError {
  TooManyGenericTypeArgs(SyntaxNode rootNode, int expected, int actual)
      : super._(
            'Too many generic type arguments',
            'Expected $expected generic type arguments, but got $actual.',
            rootNode,
            1);
}

class MissingGenericTypeArg extends FlrError {
  MissingGenericTypeArg(SyntaxNode rootNode, String arg)
      : super._('Missing generic type argument',
            'Missing generic type argument "$arg".', rootNode, 1);
}

class IoDeclaredInLogicBlock extends FlrError {
  IoDeclaredInLogicBlock(SyntaxNode rootNode)
      : super._(
            'I/O declared in logic block',
            'I/O cannot be declared in a logic block, only in the module scope.',
            rootNode,
            1);
}

class DuplicateInterfacePort extends FlrError {
  DuplicateInterfacePort(SyntaxNode rootNode, String name)
      : super._('Duplicate interface port',
            'Port $name is already defined in this interface.', rootNode, 1);
}

class ConnectInterfacesSameDirection extends FlrError {
  ConnectInterfacesSameDirection(SyntaxNode rootNode)
      : super._(
            'Connection of interfaces that are same direction',
            'A conusmer and provider must be connected, not two of the same.',
            rootNode,
            1);
}

class InvalidBitString extends FlrError {
  InvalidBitString(SyntaxNode rootNode)
      : super._('Invalid bit string', 'Bit string must only contain 0s and 1s.',
            rootNode, 1);
}

class MultipleDefaultCases extends FlrError {
  MultipleDefaultCases(SyntaxNode rootNode)
      : super._(
            'Multiple default cases',
            'Only one default case is allowed in a case statement.',
            rootNode,
            1);
}

class UnionVariantNoData extends FlrError {
  UnionVariantNoData(SyntaxNode rootNode, String variant)
      : super._(
            'Union variant "$variant" does not have associated data.',
            'Union variants without data should not have parenthesis in match cases.',
            rootNode,
            1);
}

class CannotInferEnum extends FlrError {
  CannotInferEnum(SyntaxNode rootNode)
      : super._(
            'Cannot infer enum/union type in construction',
            'Provide the enum/union type before the "." in this expression.',
            rootNode,
            1);
}

class CannotInferStruct extends FlrError {
  CannotInferStruct(SyntaxNode rootNode)
      : super._(
            'Cannot infer struct type for instantiation',
            'Provide the struct type before the "." in this expression.',
            rootNode,
            1);
}
